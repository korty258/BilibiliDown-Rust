use crate::error::{BiliError, Result};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use uuid::Uuid;

const FFMPEG_CHECK_TIMEOUT: Duration = Duration::from_secs(20);
pub(crate) const FFMPEG_PROCESS_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const MAX_STDERR_TAIL_BYTES: usize = 64 * 1024;

/// Strip Windows verbatim prefix safely, converting `\\?\UNC\server\share` to `\\server\share`
/// and `\\?\C:\path` to `C:\path`.
pub(crate) fn strip_windows_verbatim_prefix(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.to_string()
    }
}

/// Normalize a filesystem path before passing it to FFmpeg (`-i` inputs, concat list file,
/// and output paths).
///
/// On Windows:
/// - Resolves relative paths (e.g. portable `./download\.bili-work\...`) to clean absolute paths
///   with normalized `\` separators.
/// - When the resolved absolute path reaches 240+ UTF-16 code units (near Win32 `MAX_PATH` = 260),
///   prepends the Win32 verbatim prefix (`\\?\` or `\\?\UNC\`) so non-longPathAware FFmpeg builds
///   (such as the bundled MSVC x86 `ffmpeg.exe`) can open and write deep workspace paths like
///   `<save_root>\.bili-work\v1\<64-hex>\<36-uuid>\<64-hex>\seg-0000.part`.
#[cfg(target_os = "windows")]
pub(crate) fn normalize_ffmpeg_io_path(path: &Path) -> PathBuf {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    const EXTENDED_THRESHOLD_UTF16: usize = 240;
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
        return path.to_path_buf();
    }

    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut wide: Vec<u16> = abs.as_os_str().encode_wide().collect();
    for ch in &mut wide {
        if *ch == b'/' as u16 {
            *ch = b'\\' as u16;
        }
    }

    if wide.starts_with(EXTENDED_PREFIX) || wide.starts_with(DEVICE_PREFIX) {
        return PathBuf::from(OsString::from_wide(&wide));
    }

    if abs.is_absolute() && wide.len() >= EXTENDED_THRESHOLD_UTF16 {
        let mut out = if wide.starts_with(UNC_PREFIX) {
            let mut v = Vec::with_capacity(EXTENDED_UNC_PREFIX.len() + wide.len());
            v.extend_from_slice(EXTENDED_UNC_PREFIX);
            v.extend_from_slice(&wide[2..]);
            v
        } else {
            let mut v = Vec::with_capacity(EXTENDED_PREFIX.len() + wide.len());
            v.extend_from_slice(EXTENDED_PREFIX);
            v.extend_from_slice(&wide);
            v
        };
        // Avoid trailing NUL; OsString::from_wide expects raw UTF-16 slice.
        out.shrink_to_fit();
        return PathBuf::from(OsString::from_wide(&out));
    }

    PathBuf::from(OsString::from_wide(&wide))
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn normalize_ffmpeg_io_path(path: &Path) -> PathBuf {
    path.to_path_buf()
}

fn format_concat_entry_path(raw: &str) -> String {
    #[cfg(target_os = "windows")]
    {
        let stripped = strip_windows_verbatim_prefix(raw);
        let normalized = normalize_ffmpeg_io_path(Path::new(&stripped));
        let rendered = normalized.to_string_lossy();
        // Win32 verbatim prefixes (`\\?\...`) require backslashes and are accepted directly
        // inside single-quoted FFmpeg concat list entries.
        if rendered.starts_with(r"\\?\") || rendered.starts_with(r"\\.\") {
            rendered.into_owned()
        } else {
            rendered.replace('\\', "/")
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        strip_windows_verbatim_prefix(raw).replace('\\', "/")
    }
}

struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Resolve a configured FFmpeg path by checking (in strict order):
/// 1. Explicit absolute path if it exists as a file on disk.
/// 2. Bundled binary alongside `current_exe()` (including `resources/` and `release/`).
/// 3. Falls back to the configured bare command name (e.g. `"ffmpeg"`) for `PATH` lookup.
///
/// Never scans arbitrary CWD parent directories to avoid untrusted binary hijacking.
pub fn resolve_ffmpeg_path(configured: &str) -> PathBuf {
    let trimmed = configured.trim();
    if !trimmed.is_empty() {
        let candidate = Path::new(trimmed);
        if candidate.is_absolute() && candidate.is_file() {
            return candidate.to_path_buf();
        }
    }

    let relative_names: &[&str] =
        if trimmed.is_empty() || trimmed == "ffmpeg" || trimmed == "ffmpeg.exe" {
            &[
                "ffmpeg.exe",
                "ffmpeg",
                "resources/ffmpeg.exe",
                "resources/ffmpeg",
                "release/ffmpeg.exe",
                "release/ffmpeg",
            ]
        } else {
            &[
                "resources/ffmpeg.exe",
                "resources/ffmpeg",
                "release/ffmpeg.exe",
                "release/ffmpeg",
                "ffmpeg.exe",
                "ffmpeg",
            ]
        };

    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            if !trimmed.is_empty() && !Path::new(trimmed).is_absolute() {
                let direct = exe_dir.join(trimmed);
                if direct.is_file() {
                    return direct;
                }
            }
            for rel in relative_names {
                let p = exe_dir.join(rel);
                if p.is_file() {
                    return p;
                }
            }
        }
    }

    PathBuf::from(if trimmed.is_empty() {
        "ffmpeg"
    } else {
        trimmed
    })
}

fn ffmpeg_command(resolved: &Path) -> Command {
    let mut cmd = Command::new(resolved);
    cmd.kill_on_drop(true);
    #[cfg(target_os = "windows")]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Ensures that if the FFmpeg future is dropped or unwound by a panic before normal exit,
/// the child process is killed AND waited to full OS exit BEFORE `on_drop_guard` (the task's
/// `ActiveWriterGuard`) drops — so `ExecutorDropGuard` never releases `WorkspaceLease` or emits
/// `TaskStatus::Failed` while FFmpeg is still alive (R2-10).
struct ChildReapGuard {
    child: Option<tokio::process::Child>,
    stderr_task: Option<tokio::task::JoinHandle<Vec<u8>>>,
    on_drop_guard: Option<Box<dyn Send + 'static>>,
}

impl Drop for ChildReapGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let stderr_task = self.stderr_task.take();
            let writer_guard = self.on_drop_guard.take();
            let _ = child.start_kill();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    if let Some(t) = stderr_task {
                        let _ = t.await;
                    }
                    drop(writer_guard);
                });
            } else {
                let _ = child.try_wait();
                drop(stderr_task);
                drop(writer_guard);
            }
        }
    }
}

/// Spawn an FFmpeg child process, drain stdout/stderr concurrently, and explicitly
/// `kill().await` + `wait().await` on timeout, cancellation, or drop/panic unwind so OS
/// handles and child PIDs are fully reaped before returning or releasing `writer_guard`.
async fn run_ffmpeg_cancellable<F>(
    mut cmd: Command,
    resolved: &Path,
    timeout_dur: Duration,
    op_name: &str,
    cancel_fut: F,
    writer_guard: Option<Box<dyn Send + 'static>>,
) -> Result<()>
where
    F: Future<Output = BiliError>,
{
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| {
        BiliError::Ffmpeg(format!(
            "Failed to launch FFmpeg '{}': {e}",
            resolved.display()
        ))
    })?;

    let stderr_task = child.stderr.take().map(|mut err_pipe| {
        tokio::spawn(async move {
            // Drain stderr completely so FFmpeg never blocks on a full pipe,
            // while retaining only the trailing 64 KiB in memory.
            let mut tail: Vec<u8> = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                match err_pipe.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if n >= MAX_STDERR_TAIL_BYTES {
                            tail.clear();
                            tail.extend_from_slice(&chunk[n - MAX_STDERR_TAIL_BYTES..n]);
                        } else {
                            let overflow = (tail.len() + n).saturating_sub(MAX_STDERR_TAIL_BYTES);
                            if overflow > 0 {
                                tail.drain(..overflow);
                            }
                            tail.extend_from_slice(&chunk[..n]);
                        }
                    }
                }
            }
            tail
        })
    });

    let mut reap_guard = ChildReapGuard {
        child: Some(child),
        stderr_task,
        on_drop_guard: writer_guard,
    };

    tokio::pin!(cancel_fut);
    let sleep = tokio::time::sleep(timeout_dur);
    tokio::pin!(sleep);

    enum Outcome {
        Exited(std::io::Result<std::process::ExitStatus>),
        TimedOut,
        Cancelled(BiliError),
    }

    let outcome = {
        let child = reap_guard.child.as_mut().expect("child present");
        tokio::select! {
            biased;
            err = &mut cancel_fut => Outcome::Cancelled(err),
            _ = &mut sleep => Outcome::TimedOut,
            res = child.wait() => Outcome::Exited(res),
        }
    };

    // Keep `child` INSIDE `reap_guard` until BOTH `kill().await` and `wait().await` complete
    // so dropping/cancelling this future mid-reap still guarantees cleanup before releasing `on_drop_guard`.
    let result = match outcome {
        Outcome::Cancelled(err) => {
            if let Some(child) = reap_guard.child.as_mut() {
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
            reap_guard.child = None;
            if let Some(t) = reap_guard.stderr_task.take() {
                let _ = t.await;
            }
            Err(err)
        }
        Outcome::TimedOut => {
            if let Some(child) = reap_guard.child.as_mut() {
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
            reap_guard.child = None;
            if let Some(t) = reap_guard.stderr_task.take() {
                let _ = t.await;
            }
            Err(BiliError::Ffmpeg(format!(
                "FFmpeg {op_name} timed out after {}s",
                timeout_dur.as_secs()
            )))
        }
        Outcome::Exited(status_res) => {
            reap_guard.child = None;
            let status = status_res.map_err(|e| {
                BiliError::Ffmpeg(format!(
                    "Failed waiting for FFmpeg '{}': {e}",
                    resolved.display()
                ))
            })?;
            let stderr_bytes = match reap_guard.stderr_task.take() {
                Some(t) => t.await.unwrap_or_default(),
                None => Vec::new(),
            };
            if !status.success() {
                let stderr = String::from_utf8_lossy(&stderr_bytes);
                Err(BiliError::Ffmpeg(format!(
                    "FFmpeg {op_name} failed (status={status}): {}",
                    stderr.trim()
                )))
            } else {
                Ok(())
            }
        }
    };
    drop(reap_guard.on_drop_guard.take());
    result
}

async fn verify_output_nonempty(output_path: &Path, op_name: &str) -> Result<()> {
    let meta = tokio::fs::metadata(output_path).await.map_err(|e| {
        BiliError::Ffmpeg(format!(
            "FFmpeg {op_name} output missing at '{}': {e}",
            output_path.display()
        ))
    })?;
    if meta.len() == 0 {
        let _ = tokio::fs::remove_file(output_path).await;
        return Err(BiliError::Ffmpeg(format!(
            "FFmpeg {op_name} produced an empty output file"
        )));
    }
    Ok(())
}

/// Check whether the configured FFmpeg binary is callable and return its version banner.
pub async fn check_ffmpeg(ffmpeg_path: &str) -> Result<String> {
    let resolved = resolve_ffmpeg_path(ffmpeg_path);
    let mut cmd = ffmpeg_command(&resolved);
    cmd.arg("-version");

    let output = tokio::time::timeout(FFMPEG_CHECK_TIMEOUT, cmd.output())
        .await
        .map_err(|_| {
            BiliError::Ffmpeg(format!(
                "Cannot execute '{}' (resolved: '{}'): FFmpeg version check timed out after {}s",
                ffmpeg_path,
                resolved.display(),
                FFMPEG_CHECK_TIMEOUT.as_secs()
            ))
        })?
        .map_err(|e| {
            BiliError::Ffmpeg(format!(
                "Cannot execute '{}' (resolved: '{}'): Failed to launch FFmpeg: {e}",
                ffmpeg_path,
                resolved.display()
            ))
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(BiliError::Ffmpeg(format!(
            "Cannot execute '{}' (resolved: '{}'): status={}: {}",
            ffmpeg_path,
            resolved.display(),
            output.status,
            stderr.trim()
        )));
    }

    let first_line = String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .unwrap_or("ffmpeg")
        .to_string();
    Ok(format!("{first_line} [{}]", resolved.display()))
}

/// Mux separate DASH video and audio `.m4s` files into a single `.mp4` container without re-encoding.
pub async fn mux_video_audio(
    ffmpeg_path: &str,
    video_path: &Path,
    audio_path: &Path,
    output_path: &Path,
) -> Result<()> {
    mux_video_audio_with_cancel(
        ffmpeg_path,
        video_path,
        audio_path,
        output_path,
        FFMPEG_PROCESS_TIMEOUT,
        std::future::pending(),
        None,
    )
    .await
}

pub(crate) async fn mux_video_audio_with_cancel<F>(
    ffmpeg_path: &str,
    video_path: &Path,
    audio_path: &Path,
    output_path: &Path,
    timeout_dur: Duration,
    cancel_fut: F,
    writer_guard: Option<Box<dyn Send + 'static>>,
) -> Result<()>
where
    F: Future<Output = BiliError>,
{
    let video_norm = normalize_ffmpeg_io_path(video_path);
    let audio_norm = normalize_ffmpeg_io_path(audio_path);
    let output_norm = normalize_ffmpeg_io_path(output_path);

    if let Some(parent) = output_norm.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    let resolved = resolve_ffmpeg_path(ffmpeg_path);
    let mut cmd = ffmpeg_command(&resolved);
    cmd.args(["-y", "-loglevel", "error", "-i"])
        .arg(&video_norm)
        .arg("-i")
        .arg(&audio_norm)
        .args(["-c", "copy"])
        .arg(&output_norm);

    run_ffmpeg_cancellable(cmd, &resolved, timeout_dur, "mux", cancel_fut, writer_guard).await?;
    verify_output_nonempty(&output_norm, "mux").await
}

/// Remux a single video or audio stream into the target container (`-c copy`).
pub async fn remux_single(
    ffmpeg_path: &str,
    input_path: &Path,
    output_path: &Path,
    audio_only: bool,
) -> Result<()> {
    remux_single_with_cancel(
        ffmpeg_path,
        input_path,
        output_path,
        audio_only,
        FFMPEG_PROCESS_TIMEOUT,
        std::future::pending(),
        None,
    )
    .await
}

pub(crate) async fn remux_single_with_cancel<F>(
    ffmpeg_path: &str,
    input_path: &Path,
    output_path: &Path,
    audio_only: bool,
    timeout_dur: Duration,
    cancel_fut: F,
    writer_guard: Option<Box<dyn Send + 'static>>,
) -> Result<()>
where
    F: Future<Output = BiliError>,
{
    let input_norm = normalize_ffmpeg_io_path(input_path);
    let output_norm = normalize_ffmpeg_io_path(output_path);

    if let Some(parent) = output_norm.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    let resolved = resolve_ffmpeg_path(ffmpeg_path);
    let mut cmd = ffmpeg_command(&resolved);
    cmd.args(["-y", "-loglevel", "error", "-i"])
        .arg(&input_norm);
    if audio_only {
        cmd.args(["-vn", "-c:a", "copy"]);
    } else {
        cmd.args(["-c", "copy"]);
    }
    // Minimal Windows FFmpeg builds omit the `ipod` muxer normally inferred from `.m4a`;
    // explicitly select the ISO BMFF `mp4` muxer so `.m4a` / `.m4s` remuxes cleanly.
    if let Some(ext) = output_norm.extension().and_then(|e| e.to_str()) {
        if ext.eq_ignore_ascii_case("m4a") || ext.eq_ignore_ascii_case("m4s") {
            cmd.args(["-f", "mp4"]);
        }
    }
    cmd.arg(&output_norm);

    run_ffmpeg_cancellable(
        cmd,
        &resolved,
        timeout_dur,
        "remux",
        cancel_fut,
        writer_guard,
    )
    .await?;
    verify_output_nonempty(&output_norm, "remux").await
}

/// Concatenate multiple FLV/MP4 segments via FFmpeg concat demuxer with safe path escaping & RAII cleanup.
pub async fn concat_segments(
    ffmpeg_path: &str,
    segments: &[PathBuf],
    output_path: &Path,
) -> Result<()> {
    concat_segments_with_cancel(
        ffmpeg_path,
        segments,
        output_path,
        FFMPEG_PROCESS_TIMEOUT,
        std::future::pending(),
        None,
    )
    .await
}

pub(crate) async fn concat_segments_with_cancel<F>(
    ffmpeg_path: &str,
    segments: &[PathBuf],
    output_path: &Path,
    timeout_dur: Duration,
    cancel_fut: F,
    writer_guard: Option<Box<dyn Send + 'static>>,
) -> Result<()>
where
    F: Future<Output = BiliError>,
{
    let output_norm = normalize_ffmpeg_io_path(output_path);
    if let Some(parent) = output_norm.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    let parent_dir = output_norm.parent().unwrap_or_else(|| Path::new("."));
    let list_path = normalize_ffmpeg_io_path(
        &parent_dir.join(format!(".concat-{}.txt", Uuid::new_v4().simple())),
    );
    let _cleanup_guard = RemoveOnDrop(list_path.clone());

    let mut list_content = String::new();
    for seg in segments {
        let raw_seg = seg.to_string_lossy();
        if raw_seg.contains(['\n', '\r', '\0']) {
            return Err(BiliError::Config(
                "FFmpeg concat segment path contains invalid control character".into(),
            ));
        }
        let abs = std::fs::canonicalize(seg).unwrap_or_else(|_| seg.clone());
        let raw = abs.to_string_lossy();
        if raw.contains(['\n', '\r', '\0']) {
            return Err(BiliError::Config(
                "FFmpeg concat segment path contains invalid control character".into(),
            ));
        }
        let normalized = format_concat_entry_path(&raw).replace('\'', "'\\''");
        list_content.push_str(&format!("file '{normalized}'\n"));
    }
    tokio::fs::write(&list_path, list_content).await?;

    let resolved = resolve_ffmpeg_path(ffmpeg_path);
    let mut cmd = ffmpeg_command(&resolved);
    cmd.args([
        "-y",
        "-loglevel",
        "error",
        "-f",
        "concat",
        "-safe",
        "0",
        "-i",
    ])
    .arg(&list_path)
    .args(["-c", "copy"])
    .arg(&output_norm);

    run_ffmpeg_cancellable(
        cmd,
        &resolved,
        timeout_dur,
        "concat",
        cancel_fut,
        writer_guard,
    )
    .await?;
    verify_output_nonempty(&output_norm, "concat").await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concat_entry_and_io_path_normalization_cross_platform() {
        let p = Path::new("/tmp/bili/seg-0000.part");
        let norm = normalize_ffmpeg_io_path(p);
        assert!(
            norm.to_string_lossy().ends_with("seg-0000.part"),
            "normalized path must preserve filename: {}",
            norm.display()
        );
        let concat = format_concat_entry_path("/tmp/bili/seg-0000.part");
        assert!(
            concat.ends_with("/tmp/bili/seg-0000.part"),
            "concat entry must preserve forward-slash path: {concat}"
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_normalize_resolves_relative_and_extends_long_paths() {
        let rel = Path::new(r"./download\.bili-work\seg-0000.part");
        let norm_rel = normalize_ffmpeg_io_path(rel);
        let norm_rel_str = norm_rel.to_string_lossy();
        assert!(
            norm_rel.is_absolute(),
            "relative path must become absolute: {norm_rel_str}"
        );
        assert!(
            !norm_rel_str.contains('/'),
            "Windows FFmpeg path must not contain forward slashes: {norm_rel_str}"
        );
        assert!(
            !norm_rel_str.contains(r"\.\"),
            "Windows FFmpeg path must collapse dot segments: {norm_rel_str}"
        );

        let deep_drive = PathBuf::from(format!(
            r"C:\Users\tester\AppData\Local\Temp\portable\download\.bili-work\v1\{}\{}\{}\seg-0000.part",
            "a".repeat(64),
            "11111111-2222-3333-4444-555555555555",
            "b".repeat(64),
        ));
        let norm_deep = normalize_ffmpeg_io_path(&deep_drive);
        assert!(
            norm_deep.to_string_lossy().starts_with(r"\\?\C:\"),
            "long drive path must use Win32 verbatim prefix: {}",
            norm_deep.display()
        );

        let deep_unc = PathBuf::from(format!(
            r"\\nas-storage.local\media-library\Users\tester\Downloads\BilibiliDown\.bili-work\v1\{}\{}\{}\seg-0000.part",
            "c".repeat(64),
            "11111111-2222-3333-4444-555555555555",
            "d".repeat(64),
        ));
        let norm_unc = normalize_ffmpeg_io_path(&deep_unc);
        assert!(
            norm_unc
                .to_string_lossy()
                .starts_with(r"\\?\UNC\nas-storage.local\media-library\"),
            "long UNC path must use Win32 UNC verbatim prefix: {}",
            norm_unc.display()
        );

        let concat_short = format_concat_entry_path(r"\\?\C:\short\seg-0000.part");
        assert_eq!(concat_short, "C:/short/seg-0000.part");

        let concat_long = format_concat_entry_path(&deep_drive.to_string_lossy());
        assert!(
            concat_long.starts_with(r"\\?\C:\"),
            "long concat entry must preserve verbatim prefix with backslashes: {concat_long}"
        );
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn windows_ffmpeg_opens_deep_workspace_path_beyond_max_path() {
        let bundled = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../apps/desktop/src-tauri/resources/ffmpeg.exe");
        if !bundled.is_file() {
            return;
        }
        let root = std::env::temp_dir().join(format!(
            "bili-ff-longpath-test-{}-portable-directory-padding",
            Uuid::new_v4().simple()
        ));
        let deep_dir = root
            .join("download")
            .join(".bili-work")
            .join("v1")
            .join("a".repeat(64))
            .join("11111111-2222-3333-4444-555555555555")
            .join("b".repeat(64));
        std::fs::create_dir_all(&deep_dir).expect("create deep workspace dir");
        let v_seg = deep_dir.join("seg-0000.part");
        let a_seg = deep_dir.join("seg-0001.part");
        let out_mp4 = root.join("download").join("out.mp4");
        assert!(
            v_seg.to_string_lossy().len() > 260,
            "test input path must exceed Win32 MAX_PATH (260): len={}",
            v_seg.to_string_lossy().len()
        );
        std::fs::write(&v_seg, [0u8; 16]).expect("write dummy video seg");
        std::fs::write(&a_seg, [0u8; 16]).expect("write dummy audio seg");

        let err = mux_video_audio(&bundled.to_string_lossy(), &v_seg, &a_seg, &out_mp4)
            .await
            .expect_err("dummy zero bytes should fail media probing, not path opening")
            .to_string();
        assert!(
            !err.contains("No such file or directory"),
            "bundled ffmpeg.exe must open >260-char workspace path via extended prefix, got: {err}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
