use crate::error::{BiliError, Result};
use crate::model::{DownloadFormat, DownloadMode, DownloadRequest};
use crate::naming::{try_candidate_output_path, validate_extension};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use uuid::Uuid;

pub(crate) const WORK_ROOT_DIR: &str = ".bili-work";
pub(crate) const WORK_SCHEMA_DIR: &str = "v1";
pub(crate) const LOCK_BUSY_MSG: &str = "资源正被其他任务使用";
pub(crate) const DUPLICATE_TASK_MSG: &str = "相同任务正在下载或已暂停";

/// Deterministic versioned length-prefixed SHA-256 digest (never uses randomized Hasher).
pub(crate) fn stable_digest(domain: &str, fields: &[&str]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"bili-v1\0");
    hasher.update((domain.len() as u64).to_be_bytes());
    hasher.update(domain.as_bytes());
    for field in fields {
        hasher.update((field.len() as u64).to_be_bytes());
        hasher.update(field.as_bytes());
    }
    hex::encode(hasher.finalize())
}

pub(crate) fn resource_kind_for(req: &DownloadRequest) -> String {
    if req.clip.av_id.starts_with("cv") || req.clip.av_id.starts_with("opus") {
        "cover".to_string()
    } else if req.clip.av_id.starts_with("season") {
        if req.qn == 800 {
            "subtitle".to_string()
        } else if req.qn == 801 {
            "danmaku".to_string()
        } else {
            "cheese".to_string()
        }
    } else if req.qn == 800 {
        "subtitle".to_string()
    } else if req.qn == 801 {
        "danmaku".to_string()
    } else if req.clip.av_id.starts_with("au") {
        "audio".to_string()
    } else {
        "video".to_string()
    }
}

/// Logical request digest independent of save-root string spelling (directory scope is enforced
/// by `<save_root>/.bili-work/v1/<request_digest>/owner.lock`).
pub(crate) fn compute_request_digest(
    av_id: &str,
    cid: u64,
    page: u32,
    resource_kind: &str,
    requested_qn: u32,
    effective_mode: DownloadMode,
    effective_format: DownloadFormat,
) -> String {
    let cid_s = cid.to_string();
    let page_s = page.to_string();
    let qn_s = requested_qn.to_string();
    let mode_s = match effective_mode {
        DownloadMode::All => "all",
        DownloadMode::VideoOnly => "video_only",
        DownloadMode::AudioOnly => "audio_only",
    };
    let fmt_s = match effective_format {
        DownloadFormat::Dash => "dash",
        DownloadFormat::Flv => "flv",
        DownloadFormat::Mp4 => "mp4",
    };
    stable_digest(
        "request",
        &[av_id, &cid_s, &page_s, resource_kind, &qn_s, mode_s, fmt_s],
    )
}

/// Direct URL helper request digest scoped by exact target filename + resource ID.
pub(crate) fn compute_direct_request_digest(av_id: &str, exact_file_name: &str) -> String {
    stable_digest("direct_request", &[av_id, exact_file_name])
}

/// Canonical identifier for an in-process save directory root so equivalent spellings
/// (`D:\dl`, `d:/dl/`, `./dl`) map to the same in-memory `owners` slot.
pub(crate) fn canonical_root_id(path: &Path) -> String {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(path))
                .unwrap_or_else(|_| path.to_path_buf())
        }
    });
    let raw = resolved.to_string_lossy();
    let stripped = crate::ffmpeg::strip_windows_verbatim_prefix(&raw);
    let s = stripped.replace('\\', "/");
    let trimmed = s.trim_end_matches('/');
    #[cfg(target_os = "windows")]
    {
        trimmed.to_ascii_lowercase()
    }
    #[cfg(not(target_os = "windows"))]
    {
        trimmed.to_string()
    }
}

/// Normalize path prefix for Windows extended paths when creating or locking files.
pub(crate) fn ensure_dir_exists(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    Ok(())
}

/// Cross-process exclusive lease over `<save_root>/.bili-work/v1/<request_digest>/`.
///
/// Holds an OS-level exclusive lock on `owner.lock` via `std::fs::File::try_lock`
/// (never unlinks or truncates the shared lock file!).
pub(crate) struct WorkspaceLease {
    pub request_digest: String,
    pub request_dir: PathBuf,
    /// Active owned `<workspace_uuid>` directory for this request.
    /// Replaced with a fresh UUID whenever prior checkpoints are invalid or incompatible.
    workspace_id: std::sync::Mutex<Option<String>>,
    /// Keep the OS file lock open for the full lifetime of the lease (including while Paused).
    _lock_file: File,
}

#[derive(Debug)]
pub(crate) enum LeaseAcquireError {
    Busy,
    Unavailable(BiliError),
}

impl LeaseAcquireError {
    pub(crate) fn into_bili_error(self) -> BiliError {
        match self {
            Self::Busy => BiliError::Other(LOCK_BUSY_MSG.into()),
            Self::Unavailable(e) => e,
        }
    }
}

impl WorkspaceLease {
    pub(crate) async fn acquire(
        save_root: PathBuf,
        request_digest: String,
        #[cfg(test)] inject_error: Option<String>,
    ) -> std::result::Result<Arc<Self>, LeaseAcquireError> {
        #[cfg(test)]
        if let Some(msg) = inject_error {
            return Err(LeaseAcquireError::Unavailable(BiliError::Other(format!(
                "文件锁不可用: {msg}"
            ))));
        }
        tokio::task::spawn_blocking(move || Self::acquire_blocking(save_root, request_digest))
            .await
            .map_err(|e| {
                LeaseAcquireError::Unavailable(BiliError::Other(format!(
                    "获取工作区锁任务异常: {e}"
                )))
            })?
    }

    fn acquire_blocking(
        save_root: PathBuf,
        request_digest: String,
    ) -> std::result::Result<Arc<Self>, LeaseAcquireError> {
        let request_dir = save_root
            .join(WORK_ROOT_DIR)
            .join(WORK_SCHEMA_DIR)
            .join(&request_digest);
        if let Err(e) = fs::create_dir_all(&request_dir) {
            return Err(LeaseAcquireError::Unavailable(BiliError::Io(e)));
        }

        let lock_path = request_dir.join("owner.lock");
        let file = match OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
        {
            Ok(f) => f,
            Err(e) => {
                return Err(LeaseAcquireError::Unavailable(BiliError::Other(format!(
                    "无法打开工作区锁文件 '{}': {e}",
                    lock_path.display()
                ))));
            }
        };

        match file.try_lock() {
            Ok(()) => Ok(Arc::new(Self {
                request_digest,
                request_dir,
                workspace_id: std::sync::Mutex::new(None),
                _lock_file: file,
            })),
            Err(TryLockError::WouldBlock) => Err(LeaseAcquireError::Busy),
            Err(TryLockError::Error(e)) => Err(LeaseAcquireError::Unavailable(BiliError::Other(
                format!("独占文件锁不可用 '{}': {e}", lock_path.display()),
            ))),
        }
    }

    pub(crate) fn current_workspace_id(&self) -> Option<String> {
        self.workspace_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn set_workspace_id(&self, ws_id: Option<String>) {
        *self.workspace_id.lock().unwrap_or_else(|e| e.into_inner()) = ws_id;
    }

    pub(crate) fn workspace_dir(&self, ws_id: &str) -> PathBuf {
        self.request_dir.join(ws_id)
    }

    /// Create a brand-new isolated `<workspace_uuid>` directory owned by this lease.
    pub(crate) fn create_fresh_workspace(&self) -> Result<(String, PathBuf)> {
        let ws_id = Uuid::new_v4().to_string();
        let dir = self.workspace_dir(&ws_id);
        fs::create_dir_all(&dir)?;
        self.set_workspace_id(Some(ws_id.clone()));
        Ok((ws_id, dir))
    }

    /// List existing valid UUID v4 workspace directories under this request directory
    /// (never touches non-UUID files or arbitrary user data).
    pub(crate) fn list_candidate_workspaces(&self) -> Vec<(String, PathBuf)> {
        let mut out = Vec::new();
        let Ok(read_dir) = fs::read_dir(&self.request_dir) else {
            return out;
        };
        for entry in read_dir.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if let Some(name) = entry.file_name().to_str() {
                if Uuid::parse_str(name).is_ok() {
                    out.push((name.to_string(), path));
                }
            }
        }
        // Sort newest-modified first so we inspect the latest checkpoint first
        out.sort_by_key(|(_, p)| {
            std::cmp::Reverse(fs::metadata(p).and_then(|m| m.modified()).ok())
        });
        out
    }

    /// Delete ONLY the active owned `<workspace_uuid>` directory (never touches `owner.lock`
    /// or other requests' directories or arbitrary save-dir files).
    /// A07 / NEON-R1-04 / R2-02: Invalidate all `manifest.json` checkpoints FIRST so a cancelled
    /// workspace whose `.part` file cannot be deleted on Windows can never be reused on retry,
    /// record the UUID in `<request_dir>/.pending_cleanup` if removal fails so the next lease
    /// holder for this exact request cleans it up, and retain `workspace_id` on error.
    pub(crate) fn cleanup_owned_workspace(&self) -> Result<()> {
        let ws_id = self
            .workspace_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(id) = ws_id {
            if Uuid::parse_str(&id).is_ok() {
                let dir = self.workspace_dir(&id);
                if dir.exists() {
                    // Best-effort remove manifest.json files first so even a partial deletion
                    // (e.g. locked seg-*.part) permanently prevents reusing cancelled checkpoints.
                    invalidate_manifests_in_dir(&dir);
                    if let Err(e) = fs::remove_dir_all(&dir) {
                        self.record_pending_cleanup(&id);
                        return Err(BiliError::Io(e));
                    }
                }
            }
            // Clear only AFTER deletion succeeds (or dir no longer exists).
            let mut guard = self.workspace_id.lock().unwrap_or_else(|e| e.into_inner());
            if guard.as_deref() == Some(id.as_str()) {
                *guard = None;
            }
        }
        Ok(())
    }

    /// Delete ALL candidate `<workspace_uuid>` directories under this exact request directory.
    /// Must only be called while holding this request's exclusive `owner.lock` lease.
    /// Invalidates `manifest.json` checkpoints first and records `.pending_cleanup` for any
    /// workspace directory that cannot be fully removed (e.g. locked `.part` files on Windows).
    pub(crate) fn cleanup_all_request_workspaces(&self) -> Result<()> {
        let candidates = self.list_candidate_workspaces();
        let mut first_err: Option<BiliError> = None;
        for (id, dir) in candidates {
            if !dir.exists() {
                continue;
            }
            invalidate_manifests_in_dir(&dir);
            if let Err(e) = fs::remove_dir_all(&dir) {
                self.record_pending_cleanup(&id);
                if first_err.is_none() {
                    first_err = Some(BiliError::Io(e));
                }
                continue;
            }
            let mut guard = self.workspace_id.lock().unwrap_or_else(|e| e.into_inner());
            if guard.as_deref() == Some(id.as_str()) {
                *guard = None;
            }
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(())
    }

    /// Async wrapper for `cleanup_all_request_workspaces` so Tokio workers are never blocked.
    pub(crate) async fn cleanup_all_request_workspaces_async(self: &Arc<Self>) -> Result<()> {
        let lease = self.clone();
        tokio::task::spawn_blocking(move || lease.cleanup_all_request_workspaces())
            .await
            .map_err(|e| BiliError::Other(format!("清理工作区异常: {e}")))?
    }

    /// Record a valid cancelled `<workspace_uuid>` that failed deletion so the next exclusive
    /// owner of the exact same `<request_digest>` retries deleting it.
    fn record_pending_cleanup(&self, ws_id: &str) {
        if Uuid::parse_str(ws_id).is_err() {
            return;
        }
        let marker = self.request_dir.join(".pending_cleanup");
        let mut ids: Vec<String> = fs::read_to_string(&marker)
            .unwrap_or_default()
            .lines()
            .map(str::trim)
            .filter(|s| Uuid::parse_str(s).is_ok())
            .map(ToString::to_string)
            .collect();
        if !ids.iter().any(|x| x == ws_id) {
            ids.push(ws_id.to_string());
        }
        let body = format!("{}\n", ids.join("\n"));
        let _ = crate::fs_util::write_atomic(&marker, body.as_bytes());
    }

    /// Retry deleting only previously recorded cancelled `<workspace_uuid>` directories owned
    /// by this exact `<request_digest>` (never touches unknown/legacy directories).
    pub(crate) fn drain_pending_cleanups(&self) {
        let marker = self.request_dir.join(".pending_cleanup");
        let Ok(raw) = fs::read_to_string(&marker) else {
            return;
        };
        let mut remaining = Vec::new();
        for line in raw.lines() {
            let id = line.trim();
            if Uuid::parse_str(id).is_err() {
                continue;
            }
            let dir = self.workspace_dir(id);
            if dir.exists() {
                invalidate_manifests_in_dir(&dir);
                if fs::remove_dir_all(&dir).is_err() {
                    remaining.push(id.to_string());
                }
            }
        }
        if remaining.is_empty() {
            let _ = fs::remove_file(&marker);
        } else {
            let body = format!("{}\n", remaining.join("\n"));
            let _ = crate::fs_util::write_atomic(&marker, body.as_bytes());
        }
    }

    /// Async wrapper for `drain_pending_cleanups` so Tokio workers are never blocked.
    pub(crate) async fn drain_pending_cleanups_async(self: &Arc<Self>) {
        let lease = self.clone();
        let _ = tokio::task::spawn_blocking(move || lease.drain_pending_cleanups()).await;
    }

    /// Async wrapper for `cleanup_owned_workspace` so Tokio workers are never blocked.
    pub(crate) async fn cleanup_owned_workspace_async(self: &Arc<Self>) -> Result<()> {
        let lease = self.clone();
        tokio::task::spawn_blocking(move || lease.cleanup_owned_workspace())
            .await
            .map_err(|e| BiliError::Other(format!("清理工作区异常: {e}")))?
    }
}

/// Remove only `manifest.json` files inside an owned `<workspace_uuid>` tree so that
/// cancelled bytes can never be resumed even if a locked `.part` file fails deletion.
fn invalidate_manifests_in_dir(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            invalidate_manifests_in_dir(&path);
        } else if entry.file_name() == "manifest.json" {
            let _ = fs::remove_file(&path);
        }
    }
}

/// Exclusive staging file created in the final destination directory with the true extension
/// (e.g. `.bili-<run_uuid>-<unique>.tmp.mp4` or `.tmp.m4a`).
///
/// Automatically deletes the staging file on Drop unless `disarm()`ed after successful commit.
pub(crate) struct StagingFile {
    pub path: PathBuf,
    armed: bool,
}

impl StagingFile {
    pub(crate) fn create_exclusive(final_parent: &Path, extension_with_dot: &str) -> Result<Self> {
        ensure_dir_exists(final_parent)?;
        let ext = validate_extension(extension_with_dot)?;

        for _ in 0..16 {
            let run_id = Uuid::new_v4().simple();
            let uniq = &Uuid::new_v4().simple().to_string()[..8];
            let name = format!(".bili-{run_id}-{uniq}.tmp{ext}");
            let path = final_parent.join(name);
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => {
                    drop(file);
                    return Ok(Self { path, armed: true });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(BiliError::Io(e)),
            }
        }
        Err(BiliError::Other("无法创建独占暂存文件".into()))
    }

    pub(crate) async fn create_exclusive_async(
        final_parent: PathBuf,
        extension_with_dot: String,
    ) -> Result<Self> {
        tokio::task::spawn_blocking(move || {
            Self::create_exclusive(&final_parent, &extension_with_dot)
        })
        .await
        .map_err(|e| BiliError::Other(format!("创建暂存文件任务异常: {e}")))?
    }

    /// Disarm automatic cleanup (called once hard-link commit succeeded).
    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }

    /// Explicitly remove the staging file and disarm Drop.
    pub(crate) fn remove_now(&mut self) {
        if self.armed {
            if let Err(e) = fs::remove_file(&self.path) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(
                        "Failed to remove staging file '{}': {e}",
                        self.path.display()
                    );
                }
            }
            self.armed = false;
        }
    }
}

impl Drop for StagingFile {
    fn drop(&mut self) {
        if self.armed {
            if let Err(e) = fs::remove_file(&self.path) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(
                        "Drop failed to remove staging file '{}': {e}",
                        self.path.display()
                    );
                }
            }
        }
    }
}

/// Ensure a staged main media/image file exists and is strictly non-empty before commit (A05).
pub(crate) fn verify_staging_non_empty(path: &Path) -> Result<u64> {
    let meta = fs::metadata(path).map_err(|e| {
        BiliError::Other(format!("待提交暂存文件不可读取 '{}': {e}", path.display()))
    })?;
    if !meta.is_file() || meta.len() == 0 {
        return Err(BiliError::Other(format!(
            "拒绝提交零字节主文件: {}",
            path.display()
        )));
    }
    Ok(meta.len())
}

#[derive(Debug, Clone)]
pub(crate) enum CommitError {
    TargetExists(PathBuf),
    UnsupportedOrIo(String),
}

impl CommitError {
    pub(crate) fn into_bili_error(self) -> BiliError {
        match self {
            Self::TargetExists(p) => {
                BiliError::Other(format!("目标文件已存在，已拒绝覆盖: {}", p.display()))
            }
            Self::UnsupportedOrIo(msg) => BiliError::Other(msg),
        }
    }
}

/// Atomically install `staging_path` at `candidate` WITHOUT overwriting an existing file.
///
/// Primary path uses `std::fs::hard_link` (atomic fail-if-exists on NTFS, ext4, APFS), then removes
/// the staging link. When the filesystem reports that hard links are unsupported (e.g. exFAT,
/// FAT32, some NAS mounts), falls back to platform-native atomic no-overwrite rename:
/// - Windows: `MoveFileExW` without `MOVEFILE_REPLACE_EXISTING`
/// - Linux: `renameat2(..., RENAME_NOREPLACE)`
/// - macOS: `renamex_np(..., RENAME_EXCL)`
///
/// NEVER falls back to an overwriting `rename` or delete-then-rename.
pub(crate) fn install_file_no_overwrite(
    staging_path: &Path,
    candidate: &Path,
    #[cfg(test)] inject_install_err: Option<&str>,
) -> std::result::Result<(), CommitError> {
    #[cfg(test)]
    if let Some(msg) = inject_install_err {
        return Err(CommitError::UnsupportedOrIo(format!(
            "无覆盖提交不可用: {msg}"
        )));
    }
    if let Some(parent) = candidate.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| {
                CommitError::UnsupportedOrIo(format!(
                    "无法创建目标目录 '{}': {e}",
                    parent.display()
                ))
            })?;
        }
    }
    match fs::hard_link(staging_path, candidate) {
        Ok(()) => {
            if let Err(e) = fs::remove_file(staging_path) {
                tracing::warn!(
                    "Final file committed at '{}', but failed to remove staging link '{}': {e}",
                    candidate.display(),
                    staging_path.display()
                );
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            Err(CommitError::TargetExists(candidate.to_path_buf()))
        }
        Err(e) if should_fallback_no_overwrite_rename(&e) => {
            rename_no_overwrite_platform(staging_path, candidate, &e)
        }
        Err(e) => Err(CommitError::UnsupportedOrIo(format!(
            "无覆盖原子提交失败（{} -> {}）: {e}。当前文件系统可能不支持硬链接提交，已保留原有文件。",
            staging_path.display(),
            candidate.display()
        ))),
    }
}

fn should_fallback_no_overwrite_rename(err: &std::io::Error) -> bool {
    if matches!(
        err.kind(),
        std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
    ) {
        return true;
    }
    if let Some(code) = err.raw_os_error() {
        #[cfg(target_os = "windows")]
        {
            // ERROR_INVALID_FUNCTION(1), ERROR_NOT_SUPPORTED(50), ERROR_INVALID_PARAMETER(87), ERROR_NOT_SAME_DEVICE(17)
            if matches!(code, 1 | 17 | 50 | 87) {
                return true;
            }
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            // EPERM(1), EXDEV(18), EINVAL(22), EMLINK(31), ENOTSUP/EOPNOTSUPP(95)
            // Intentionally excludes EL2NSYNC(45) and ENETRESET(102) on Linux/Android.
            if matches!(code, 1 | 18 | 22 | 31 | 95) {
                return true;
            }
        }
        #[cfg(target_os = "macos")]
        {
            // EPERM(1), EXDEV(18), EINVAL(22), EMLINK(31), ENOTSUP(45), EOPNOTSUPP(102)
            if matches!(code, 1 | 18 | 22 | 31 | 45 | 102) {
                return true;
            }
        }
        #[cfg(all(
            unix,
            not(any(target_os = "linux", target_os = "android", target_os = "macos"))
        ))]
        {
            if matches!(code, 1 | 18 | 22 | 31) {
                return true;
            }
        }
    }
    false
}

#[cfg(target_os = "windows")]
fn to_windows_extended_wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    const EXTENDED_PREFIX: &[u16] = &[b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    const DEVICE_PREFIX: &[u16] = &[b'\\' as u16, b'\\' as u16, b'.' as u16, b'\\' as u16];
    const UNC_PREFIX: &[u16] = &[b'\\' as u16, b'\\' as u16];
    const EXTENDED_UNC_PREFIX: &[u16] = &[
        b'\\' as u16,
        b'\\' as u16,
        b'?' as u16,
        b'\\' as u16,
        b'U' as u16,
        b'N' as u16,
        b'C' as u16,
        b'\\' as u16,
    ];

    let orig_wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if orig_wide.starts_with(EXTENDED_PREFIX) || orig_wide.starts_with(DEVICE_PREFIX) {
        let mut out = orig_wide;
        out.push(0);
        return out;
    }

    let Ok(abs) = std::path::absolute(path) else {
        let mut out = orig_wide;
        out.push(0);
        return out;
    };

    let mut abs_wide: Vec<u16> = abs.as_os_str().encode_wide().collect();
    for ch in &mut abs_wide {
        if *ch == b'/' as u16 {
            *ch = b'\\' as u16;
        }
    }

    if abs_wide.starts_with(EXTENDED_PREFIX) || abs_wide.starts_with(DEVICE_PREFIX) {
        abs_wide.push(0);
        abs_wide
    } else if abs_wide.starts_with(UNC_PREFIX) {
        let mut out = Vec::with_capacity(EXTENDED_UNC_PREFIX.len() + abs_wide.len());
        out.extend_from_slice(EXTENDED_UNC_PREFIX);
        out.extend_from_slice(&abs_wide[2..]);
        out.push(0);
        out
    } else {
        let mut out = Vec::with_capacity(EXTENDED_PREFIX.len() + abs_wide.len() + 1);
        out.extend_from_slice(EXTENDED_PREFIX);
        out.extend_from_slice(&abs_wide);
        out.push(0);
        out
    }
}

#[cfg(target_os = "windows")]
pub(crate) fn rename_no_overwrite_platform(
    staging_path: &Path,
    candidate: &Path,
    orig_err: &std::io::Error,
) -> std::result::Result<(), CommitError> {
    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(
            lp_existing_file_name: *const u16,
            lp_new_file_name: *const u16,
            dw_flags: u32,
        ) -> i32;
    }
    // Intentionally omit MOVEFILE_REPLACE_EXISTING (0x1) and MOVEFILE_COPY_ALLOWED (0x2).
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    const ERROR_FILE_EXISTS: i32 = 80;
    const ERROR_ALREADY_EXISTS: i32 = 183;

    let src = to_windows_extended_wide(staging_path);
    let dst = to_windows_extended_wide(candidate);
    let ok = unsafe { MoveFileExW(src.as_ptr(), dst.as_ptr(), MOVEFILE_WRITE_THROUGH) };
    if ok != 0 {
        Ok(())
    } else {
        let io_err = std::io::Error::last_os_error();
        if io_err.kind() == std::io::ErrorKind::AlreadyExists
            || matches!(
                io_err.raw_os_error(),
                Some(ERROR_FILE_EXISTS | ERROR_ALREADY_EXISTS)
            )
        {
            Err(CommitError::TargetExists(candidate.to_path_buf()))
        } else {
            Err(CommitError::UnsupportedOrIo(format!(
                "无覆盖原子提交失败（hard_link: {orig_err}; MoveFileExW: {io_err}），已保留原有文件。"
            )))
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn rename_no_overwrite_platform(
    staging_path: &Path,
    candidate: &Path,
    orig_err: &std::io::Error,
) -> std::result::Result<(), CommitError> {
    #[cfg(any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "x86",
        target_arch = "riscv64"
    ))]
    {
        use std::ffi::{c_char, c_long, CString};
        use std::os::unix::ffi::OsStrExt;
        extern "C" {
            fn syscall(num: c_long, ...) -> c_long;
        }
        #[cfg(target_arch = "x86_64")]
        const SYS_RENAMEAT2: c_long = 316;
        #[cfg(target_arch = "aarch64")]
        const SYS_RENAMEAT2: c_long = 276;
        #[cfg(target_arch = "arm")]
        const SYS_RENAMEAT2: c_long = 382;
        #[cfg(target_arch = "x86")]
        const SYS_RENAMEAT2: c_long = 353;
        #[cfg(target_arch = "riscv64")]
        const SYS_RENAMEAT2: c_long = 276;

        const AT_FDCWD: c_long = -100;
        const RENAME_NOREPLACE: c_long = 1;
        const EEXIST: i32 = 17;
        const ENOSYS: i32 = 38;

        let src = CString::new(staging_path.as_os_str().as_bytes())
            .map_err(|_| CommitError::UnsupportedOrIo("暂存路径包含非法 NUL 字节".into()))?;
        let dst = CString::new(candidate.as_os_str().as_bytes())
            .map_err(|_| CommitError::UnsupportedOrIo("目标路径包含非法 NUL 字节".into()))?;
        let rc = unsafe {
            syscall(
                SYS_RENAMEAT2,
                AT_FDCWD,
                src.as_ptr() as *const c_char,
                AT_FDCWD,
                dst.as_ptr() as *const c_char,
                RENAME_NOREPLACE,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            let io_err = std::io::Error::last_os_error();
            if io_err.kind() == std::io::ErrorKind::AlreadyExists
                || io_err.raw_os_error() == Some(EEXIST)
            {
                Err(CommitError::TargetExists(candidate.to_path_buf()))
            } else if io_err.raw_os_error() == Some(ENOSYS) {
                Err(CommitError::UnsupportedOrIo(format!(
                    "无覆盖原子提交失败（hard_link: {orig_err}; 内核不支持 renameat2: {io_err}），已保留原有文件。"
                )))
            } else {
                Err(CommitError::UnsupportedOrIo(format!(
                    "无覆盖原子提交失败（hard_link: {orig_err}; renameat2: {io_err}），已保留原有文件。"
                )))
            }
        }
    }
    #[cfg(not(any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "x86",
        target_arch = "riscv64"
    )))]
    {
        Err(CommitError::UnsupportedOrIo(format!(
            "无覆盖原子提交失败（{} -> {}）: {orig_err}。当前架构不支持 renameat2 回退，已保留原有文件。",
            staging_path.display(),
            candidate.display()
        )))
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn rename_no_overwrite_platform(
    staging_path: &Path,
    candidate: &Path,
    orig_err: &std::io::Error,
) -> std::result::Result<(), CommitError> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    extern "C" {
        fn renamex_np(
            from: *const std::ffi::c_char,
            to: *const std::ffi::c_char,
            flags: u32,
        ) -> i32;
    }
    const RENAME_EXCL: u32 = 0x0000_0004;

    let src = CString::new(staging_path.as_os_str().as_bytes())
        .map_err(|_| CommitError::UnsupportedOrIo("暂存路径包含非法 NUL 字节".into()))?;
    let dst = CString::new(candidate.as_os_str().as_bytes())
        .map_err(|_| CommitError::UnsupportedOrIo("目标路径包含非法 NUL 字节".into()))?;
    let rc = unsafe { renamex_np(src.as_ptr(), dst.as_ptr(), RENAME_EXCL) };
    if rc == 0 {
        Ok(())
    } else {
        let io_err = std::io::Error::last_os_error();
        if io_err.kind() == std::io::ErrorKind::AlreadyExists || io_err.raw_os_error() == Some(17) {
            Err(CommitError::TargetExists(candidate.to_path_buf()))
        } else {
            Err(CommitError::UnsupportedOrIo(format!(
                "无覆盖原子提交失败（hard_link: {orig_err}; renamex_np: {io_err}），已保留原有文件。"
            )))
        }
    }
}

#[cfg(not(any(
    target_os = "windows",
    target_os = "linux",
    target_os = "android",
    target_os = "macos"
)))]
pub(crate) fn rename_no_overwrite_platform(
    staging_path: &Path,
    candidate: &Path,
    orig_err: &std::io::Error,
) -> std::result::Result<(), CommitError> {
    Err(CommitError::UnsupportedOrIo(format!(
        "无覆盖原子提交失败（{} -> {}）: {orig_err}。当前平台不支持无覆盖重命名回退，已保留原有文件。",
        staging_path.display(),
        candidate.display()
    )))
}

/// Commit a completed staging file to an exact path with NO auto-numbering and NO overwrite.
pub(crate) fn commit_exact_no_overwrite_path(
    staging_path: &Path,
    dst: &Path,
    #[cfg(test)] inject_install_err: Option<&str>,
) -> Result<PathBuf> {
    install_file_no_overwrite(
        staging_path,
        dst,
        #[cfg(test)]
        inject_install_err,
    )
    .map(|()| dst.to_path_buf())
    .map_err(CommitError::into_bili_error)
}

/// Commit a completed staging file to an exact path with NO auto-numbering and NO overwrite.
#[allow(dead_code)]
pub(crate) fn commit_exact_no_overwrite(
    staging: &mut StagingFile,
    dst: &Path,
    #[cfg(test)] inject_install_err: Option<&str>,
) -> Result<PathBuf> {
    match commit_exact_no_overwrite_path(
        &staging.path,
        dst,
        #[cfg(test)]
        inject_install_err,
    ) {
        Ok(path) => {
            staging.disarm();
            Ok(path)
        }
        Err(e) => Err(e),
    }
}

/// Commit a completed staging file using candidate naming (base name, then `(01)`..`(99)`,
/// timestamp ms, UUID when `auto_number` is true). Only `TargetExists` triggers renumbering.
#[allow(dead_code)]
pub(crate) fn commit_with_candidates(
    staging: &mut StagingFile,
    base: &Path,
    stem: &str,
    extension_with_dot: &str,
    auto_number: bool,
    #[cfg(test)] inject_install_err: Option<&str>,
) -> Result<PathBuf> {
    match commit_with_candidates_path(
        &staging.path,
        base,
        stem,
        extension_with_dot,
        auto_number,
        #[cfg(test)]
        inject_install_err,
    ) {
        Ok(path) => {
            staging.disarm();
            Ok(path)
        }
        Err(e) => Err(e),
    }
}

pub(crate) fn commit_with_candidates_path(
    staging_path: &Path,
    base: &Path,
    stem: &str,
    extension_with_dot: &str,
    auto_number: bool,
    #[cfg(test)] inject_install_err: Option<&str>,
) -> Result<PathBuf> {
    let ext = validate_extension(extension_with_dot)?;
    let max_attempts = if auto_number { 105 } else { 1 };
    let mut last_conflict = None;
    for attempt in 0..max_attempts {
        let candidate = try_candidate_output_path(base, stem, &ext, attempt)?;
        match install_file_no_overwrite(
            staging_path,
            &candidate,
            #[cfg(test)]
            inject_install_err,
        ) {
            Ok(()) => return Ok(candidate),
            Err(CommitError::TargetExists(p)) => {
                if !auto_number {
                    return Err(CommitError::TargetExists(p).into_bili_error());
                }
                last_conflict = Some(p);
            }
            Err(other) => return Err(other.into_bili_error()),
        }
    }
    Err(BiliError::Other(format!(
        "目标文件多次重名冲突，已超过重试上限: {}",
        last_conflict
            .map(|p| p.display().to_string())
            .unwrap_or_default()
    )))
}

#[cfg(test)]
mod output_platform_tests {
    use super::*;

    #[test]
    fn unix_fallback_errno_matches_platform() {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            for code in [1, 18, 22, 31, 95] {
                let err = std::io::Error::from_raw_os_error(code);
                assert!(should_fallback_no_overwrite_rename(&err), "code={code}");
            }
            for code in [45, 102] {
                let err = std::io::Error::from_raw_os_error(code);
                assert!(
                    !should_fallback_no_overwrite_rename(&err),
                    "Linux/Android must not fallback on errno={code}"
                );
            }
        }
        #[cfg(target_os = "macos")]
        {
            for code in [1, 18, 22, 31, 45, 102] {
                let err = std::io::Error::from_raw_os_error(code);
                assert!(should_fallback_no_overwrite_rename(&err), "code={code}");
            }
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_rename_no_overwrite_supports_long_paths() {
        let root = tempfile::tempdir().unwrap();
        let mut long_dir = root.path().to_path_buf();
        while long_dir.as_os_str().to_string_lossy().len() < 265 {
            long_dir.push("subdir_segment_0123456789");
        }
        let ext_dir = PathBuf::from(format!(
            r"\\?\{}",
            long_dir.to_string_lossy().replace('/', r"\")
        ));
        fs::create_dir_all(&ext_dir).unwrap();
        let src = ext_dir.join("staging.tmp");
        let dst = ext_dir.join("final.mp4");
        fs::write(&src, b"payload").unwrap();

        let dummy = std::io::Error::from_raw_os_error(1);
        rename_no_overwrite_platform(&src, &dst, &dummy).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"payload");

        // Second attempt must refuse to overwrite the existing long-path target.
        fs::write(&src, b"other").unwrap();
        let err = rename_no_overwrite_platform(&src, &dst, &dummy).unwrap_err();
        assert!(matches!(err, CommitError::TargetExists(_)));
        assert_eq!(fs::read(&dst).unwrap(), b"payload");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_rename_no_overwrite_supports_dot_and_dotdot_paths() {
        let root = tempfile::tempdir().unwrap();
        let sub_a = root.path().join("a");
        let sub_b = root.path().join("b");
        fs::create_dir_all(&sub_a).unwrap();
        fs::create_dir_all(&sub_b).unwrap();

        let src_with_dot = sub_a.join(".").join("staging.tmp");
        let dst_with_dotdot = sub_a.join("..").join("b").join(".").join("final.mp4");
        fs::write(&src_with_dot, b"dot-payload").unwrap();

        let dummy = std::io::Error::from_raw_os_error(1);
        rename_no_overwrite_platform(&src_with_dot, &dst_with_dotdot, &dummy).unwrap();
        assert_eq!(fs::read(sub_b.join("final.mp4")).unwrap(), b"dot-payload");

        // Relative dot path (e.g. `./...` like default `./download`) must collapse `.` cleanly.
        let wide = to_windows_extended_wide(Path::new("./download/video.mp4"));
        let decoded = String::from_utf16_lossy(&wide[..wide.len() - 1]);
        assert!(decoded.starts_with(r"\\?\"), "got: {decoded}");
        assert!(!decoded.contains(r"\.\"), "uncollapsed dot in: {decoded}");
        assert!(
            !decoded.contains(r"\..\"),
            "uncollapsed dotdot in: {decoded}"
        );
    }
}
