use bili_core::batch::BatchRunReport;
use bili_core::config::AppConfig;
use bili_core::history::DownloadHistoryEntry;
use bili_core::model::{
    ClipInfo, CookieRefreshResult, DownloadMode, DownloadRequest, DownloadTaskSnapshot,
    QrLoginSession, QrPollStatus, TaskStatus, UserInfo, VideoInfo,
};
use bili_core::naming::format_clip_name;
use bili_core::BiliEngine;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
#[cfg(desktop)]
use std::path::Path;
use std::path::PathBuf;
#[cfg(desktop)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(desktop)]
use tauri::menu::{Menu, MenuItem};
#[cfg(desktop)]
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
#[cfg(desktop)]
use tauri::WindowEvent;
use tauri::{Emitter, Manager, State};

#[cfg(target_os = "android")]
mod android_auth;
#[cfg(target_os = "android")]
mod android_media;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationStatus {
    pub supported: bool,
    pub granted: bool,
    pub foreground_running: bool,
    pub requires_runtime_permission: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationPermissionResult {
    pub granted: bool,
    pub prompted: bool,
    pub opened_settings: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageSummary {
    pub work_cache_bytes: u64,
    pub work_cache_files: u64,
    pub active_or_paused_tasks: usize,
    pub repo_count: usize,
    pub history_count: usize,
    pub export_dir_label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheCleanResult {
    pub freed_bytes: u64,
    pub removed_files: u64,
}

struct AppState {
    #[cfg(target_os = "android")]
    auth: android_auth::AndroidAuth,
    #[cfg(target_os = "android")]
    media: std::sync::Arc<android_media::AndroidMediaPlatform>,
    #[cfg(desktop)]
    tray_available: AtomicBool,
    #[cfg(desktop)]
    close_to_tray: AtomicBool,
    #[cfg(desktop)]
    minimize_to_tray: AtomicBool,
    config_save_lock: tokio::sync::Mutex<()>,
    engine: BiliEngine,
}

fn err_str(err: impl std::fmt::Display) -> String {
    err.to_string()
}

#[tauri::command]
async fn parse_input(
    state: State<'_, AppState>,
    input: String,
    page: Option<u32>,
) -> Result<VideoInfo, String> {
    state
        .engine
        .parse(&input, page.unwrap_or(1))
        .await
        .map_err(err_str)
}

#[tauri::command]
async fn enqueue_download(
    state: State<'_, AppState>,
    request: DownloadRequest,
) -> Result<DownloadTaskSnapshot, String> {
    let snapshot = state.engine.enqueue_download(request).await;
    #[cfg(target_os = "android")]
    {
        let tasks = state.engine.list_tasks().await;
        state.media.sync_from_tasks(&tasks, true).await;
    }
    Ok(snapshot)
}

#[tauri::command]
async fn enqueue_batch(
    state: State<'_, AppState>,
    requests: Vec<DownloadRequest>,
) -> Result<Vec<DownloadTaskSnapshot>, String> {
    let mut out = Vec::with_capacity(requests.len());
    for req in requests {
        out.push(state.engine.enqueue_download(req).await);
    }
    #[cfg(target_os = "android")]
    if !out.is_empty() {
        let tasks = state.engine.list_tasks().await;
        state.media.sync_from_tasks(&tasks, true).await;
    }
    Ok(out)
}

#[tauri::command]
async fn list_tasks(state: State<'_, AppState>) -> Result<Vec<DownloadTaskSnapshot>, String> {
    Ok(state.engine.list_tasks().await)
}

#[tauri::command]
async fn pause_task(state: State<'_, AppState>, task_id: String) -> Result<bool, String> {
    Ok(state.engine.pause_task(&task_id).await)
}

#[tauri::command]
async fn resume_or_retry_task(state: State<'_, AppState>, task_id: String) -> Result<bool, String> {
    let resumed = state.engine.resume_or_retry_task(&task_id).await;
    #[cfg(target_os = "android")]
    if resumed {
        let tasks = state.engine.list_tasks().await;
        state.media.sync_from_tasks(&tasks, true).await;
    }
    Ok(resumed)
}

#[tauri::command]
async fn cancel_task(state: State<'_, AppState>, task_id: String) -> Result<bool, String> {
    Ok(state.engine.cancel_task(&task_id).await)
}

#[tauri::command]
async fn pause_all_tasks(state: State<'_, AppState>) -> Result<usize, String> {
    Ok(state.engine.pause_all_tasks().await)
}

#[tauri::command]
async fn resume_or_retry_all_tasks(state: State<'_, AppState>) -> Result<usize, String> {
    let count = state.engine.resume_or_retry_all_tasks().await;
    #[cfg(target_os = "android")]
    if count > 0 {
        let tasks = state.engine.list_tasks().await;
        state.media.sync_from_tasks(&tasks, true).await;
    }
    Ok(count)
}

#[tauri::command]
async fn cancel_all_tasks(state: State<'_, AppState>) -> Result<usize, String> {
    Ok(state.engine.cancel_all_tasks().await)
}

#[tauri::command]
async fn clear_finished_tasks(state: State<'_, AppState>) -> Result<(), String> {
    state.engine.clear_finished_tasks().await;
    Ok(())
}

#[tauri::command]
async fn get_config(state: State<'_, AppState>) -> Result<AppConfig, String> {
    Ok(state.engine.get_config().await)
}

fn normalize_lexically(path: &std::path::Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(
                    out.components().next_back(),
                    Some(Component::RootDir | Component::Prefix(_)) | None
                ) {
                    out.pop();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(any(target_os = "android", test))]
fn is_android_save_path_valid(current_save_path: &str, downloads_dir: &std::path::Path) -> bool {
    let trimmed = current_save_path.trim();
    if trimmed.is_empty() {
        return false;
    }
    let normalized_current = normalize_lexically(std::path::Path::new(trimmed));
    let normalized_downloads = normalize_lexically(downloads_dir);
    normalized_current.starts_with(&normalized_downloads)
}

#[cfg(any(desktop, test))]
fn is_filesystem_root_path(path: &std::path::Path) -> bool {
    use std::path::Component;
    let raw = path.to_string_lossy();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let normalized = normalize_lexically(std::path::Path::new(trimmed));
    let mut saw_root_or_prefix = false;
    let mut saw_normal = false;
    for component in normalized.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => saw_root_or_prefix = true,
            Component::Normal(_) => {
                saw_normal = true;
                break;
            }
            Component::CurDir | Component::ParentDir => {}
        }
    }
    if saw_root_or_prefix && !saw_normal {
        return true;
    }
    if let Ok(canonical) = std::fs::canonicalize(trimmed) {
        let stripped = canonical
            .to_string_lossy()
            .strip_prefix(r"\\?\")
            .map(PathBuf::from)
            .unwrap_or(canonical);
        let mut canon_root = false;
        let mut canon_normal = false;
        for component in stripped.components() {
            match component {
                Component::Prefix(_) | Component::RootDir => canon_root = true,
                Component::Normal(_) => {
                    canon_normal = true;
                    break;
                }
                Component::CurDir | Component::ParentDir => {}
            }
        }
        return canon_root && !canon_normal;
    }
    false
}

fn sanitize_config_for_save(
    mut config: AppConfig,
    current: &AppConfig,
) -> Result<AppConfig, String> {
    config.config_dir = current.config_dir.clone();
    #[cfg(target_os = "android")]
    {
        config.save_path = current.save_path.clone();
        config.ffmpeg_path = "ffmpeg".to_string();
        config.allow_insecure_tls = false;
    }
    #[cfg(desktop)]
    {
        let save_path = config.save_path.trim();
        if save_path.is_empty() {
            return Err("下载目录不能为空".to_string());
        }
        if is_filesystem_root_path(Path::new(save_path)) {
            return Err("不允许将下载目录设置为文件系统根目录".to_string());
        }
        config.save_path = save_path.to_string();
    }
    Ok(config)
}

#[tauri::command]
async fn save_config(state: State<'_, AppState>, config: AppConfig) -> Result<AppConfig, String> {
    let _guard = state.config_save_lock.lock().await;
    let current = state.engine.get_config().await;
    let config = sanitize_config_for_save(config, &current)?;
    let updated = state.engine.update_config(config).await.map_err(err_str)?;
    #[cfg(desktop)]
    {
        let latest = state.engine.get_config().await;
        state
            .close_to_tray
            .store(latest.close_to_tray, Ordering::Release);
        state
            .minimize_to_tray
            .store(latest.minimize_to_tray, Ordering::Release);
    }
    Ok(updated)
}

#[tauri::command]
async fn get_user_info(state: State<'_, AppState>) -> Result<Option<UserInfo>, String> {
    #[cfg(target_os = "android")]
    {
        state.auth.profile(&state.engine).await
    }
    #[cfg(not(target_os = "android"))]
    {
        state.engine.get_user_info().await.map_err(err_str)
    }
}

#[tauri::command]
async fn generate_qr_login(state: State<'_, AppState>) -> Result<QrLoginSession, String> {
    #[cfg(target_os = "android")]
    {
        state.auth.generate(&state.engine).await
    }
    #[cfg(not(target_os = "android"))]
    {
        state.engine.generate_qr_login().await.map_err(err_str)
    }
}

#[tauri::command]
async fn poll_qr_login(
    state: State<'_, AppState>,
    qrcode_key: String,
) -> Result<QrPollStatus, String> {
    #[cfg(target_os = "android")]
    {
        state.auth.poll(&state.engine, &qrcode_key).await
    }
    #[cfg(not(target_os = "android"))]
    {
        state
            .engine
            .poll_qr_login(&qrcode_key)
            .await
            .map_err(err_str)
    }
}

#[tauri::command]
async fn cancel_qr_login(state: State<'_, AppState>, qrcode_key: String) -> Result<(), String> {
    #[cfg(target_os = "android")]
    state.auth.cancel(&qrcode_key).await;
    #[cfg(not(target_os = "android"))]
    let _ = (state, qrcode_key);
    Ok(())
}

#[tauri::command]
async fn set_cookies(
    state: State<'_, AppState>,
    cookie_str: String,
) -> Result<Option<UserInfo>, String> {
    #[cfg(target_os = "android")]
    {
        state.auth.import(&state.engine, cookie_str.trim()).await
    }
    #[cfg(not(target_os = "android"))]
    {
        state.engine.set_cookies(&cookie_str).await.map_err(err_str)
    }
}

#[tauri::command]
async fn check_and_refresh_cookie(
    state: State<'_, AppState>,
    force: Option<bool>,
) -> Result<CookieRefreshResult, String> {
    #[cfg(target_os = "android")]
    {
        state
            .auth
            .refresh(&state.engine, force.unwrap_or(false))
            .await
    }
    #[cfg(not(target_os = "android"))]
    {
        state
            .engine
            .check_and_refresh_cookie(force.unwrap_or(false))
            .await
            .map_err(err_str)
    }
}

#[tauri::command]
async fn list_history(
    state: State<'_, AppState>,
    keyword: Option<String>,
) -> Result<Vec<DownloadHistoryEntry>, String> {
    Ok(state.engine.list_history(keyword.as_deref()).await)
}

#[tauri::command]
async fn delete_history_entry(
    state: State<'_, AppState>,
    id: String,
    also_remove_repo: Option<bool>,
) -> Result<bool, String> {
    state
        .engine
        .delete_history_entry(&id, also_remove_repo.unwrap_or(false))
        .await
        .map_err(err_str)
}

#[tauri::command]
async fn clear_history(
    state: State<'_, AppState>,
    also_clear_repo: Option<bool>,
) -> Result<(), String> {
    state
        .engine
        .clear_history(also_clear_repo.unwrap_or(false))
        .await
        .map_err(err_str)
}

#[tauri::command]
async fn logout(state: State<'_, AppState>) -> Result<(), String> {
    #[cfg(target_os = "android")]
    {
        state.auth.logout(&state.engine).await
    }
    #[cfg(not(target_os = "android"))]
    {
        state.engine.logout().await.map_err(err_str)
    }
}

#[tauri::command]
async fn check_ffmpeg(state: State<'_, AppState>) -> Result<String, String> {
    #[cfg(desktop)]
    {
        state.engine.check_ffmpeg().await.map_err(err_str)
    }
    #[cfg(mobile)]
    {
        let _ = &state;
        Err("安卓版暂不支持检测外部 FFmpeg".into())
    }
}

#[tauri::command]
async fn get_repo_count(state: State<'_, AppState>) -> Result<usize, String> {
    Ok(state.engine.repo_count().await)
}

fn is_active_or_paused_status(status: TaskStatus) -> bool {
    matches!(
        status,
        TaskStatus::Queued
            | TaskStatus::Resolving
            | TaskStatus::Downloading
            | TaskStatus::Muxing
            | TaskStatus::Paused
    )
}

fn is_orphan_staging_file_name(name: &str) -> bool {
    name.starts_with(".bili-") && name.contains(".tmp")
}

fn is_real_directory(path: &std::path::Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_dir())
        .unwrap_or(false)
}

fn scan_cache_dir(dir: &std::path::Path, bytes: &mut u64, files: &mut u64) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() {
            scan_cache_dir(&path, bytes, files);
        } else if file_type.is_file() {
            if let Ok(metadata) = entry.metadata() {
                *bytes = bytes.saturating_add(metadata.len());
                *files = files.saturating_add(1);
            }
        }
    }
}

fn scan_orphan_staging_files(
    dir: &std::path::Path,
    skip_work_dir: bool,
    bytes: &mut u64,
    files: &mut u64,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() {
            if skip_work_dir && entry.file_name() == ".bili-work" {
                continue;
            }
            scan_orphan_staging_files(&path, false, bytes, files);
        } else if file_type.is_file() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if is_orphan_staging_file_name(&name) {
                if let Ok(metadata) = entry.metadata() {
                    *bytes = bytes.saturating_add(metadata.len());
                    *files = files.saturating_add(1);
                }
            }
        }
    }
}

fn scan_download_cache(save_root: &std::path::Path) -> (u64, u64) {
    if !save_root.exists() {
        return (0, 0);
    }
    let mut bytes = 0u64;
    let mut files = 0u64;
    let work_dir = save_root.join(".bili-work");
    if is_real_directory(&work_dir) {
        scan_cache_dir(&work_dir, &mut bytes, &mut files);
    }
    scan_orphan_staging_files(save_root, true, &mut bytes, &mut files);
    (bytes, files)
}

fn clean_cache_dir(dir: &std::path::Path, result: &mut CacheCleanResult) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if file_type.is_symlink() {
            #[cfg(target_os = "windows")]
            {
                if std::fs::remove_file(&path).is_err() {
                    let _ = std::fs::remove_dir(&path);
                }
            }
            #[cfg(not(target_os = "windows"))]
            {
                let _ = std::fs::remove_file(&path);
            }
            continue;
        }
        if file_type.is_dir() {
            clean_cache_dir(&path, result);
        } else if file_type.is_file() {
            let size = entry.metadata().map(|metadata| metadata.len()).unwrap_or(0);
            if std::fs::remove_file(&path).is_ok() {
                result.freed_bytes = result.freed_bytes.saturating_add(size);
                result.removed_files = result.removed_files.saturating_add(1);
            }
        }
    }
    let _ = std::fs::remove_dir(dir);
}

fn clean_orphan_staging_files(
    dir: &std::path::Path,
    skip_work_dir: bool,
    result: &mut CacheCleanResult,
    cleaned_parents: &mut HashSet<PathBuf>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() {
            if skip_work_dir && entry.file_name() == ".bili-work" {
                continue;
            }
            clean_orphan_staging_files(&path, false, result, cleaned_parents);
        } else if file_type.is_file() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if is_orphan_staging_file_name(&name) {
                let size = entry.metadata().map(|metadata| metadata.len()).unwrap_or(0);
                if std::fs::remove_file(&path).is_ok() {
                    result.freed_bytes = result.freed_bytes.saturating_add(size);
                    result.removed_files = result.removed_files.saturating_add(1);
                    if let Some(parent) = path.parent() {
                        cleaned_parents.insert(parent.to_path_buf());
                    }
                }
            }
        }
    }
}

fn remove_empty_ancestors(start: &std::path::Path, stop_at: &std::path::Path) {
    let mut current = start;
    while current != stop_at && current.starts_with(stop_at) {
        if !is_real_directory(current) {
            break;
        }
        if std::fs::remove_dir(current).is_err() {
            break;
        }
        match current.parent() {
            Some(parent) => current = parent,
            None => break,
        }
    }
}

fn clean_download_cache(save_root: &std::path::Path) -> CacheCleanResult {
    let mut result = CacheCleanResult {
        freed_bytes: 0,
        removed_files: 0,
    };
    if !save_root.exists() {
        return result;
    }
    let work_dir = save_root.join(".bili-work");
    if is_real_directory(&work_dir) {
        clean_cache_dir(&work_dir, &mut result);
    }
    let mut cleaned_parents = HashSet::new();
    clean_orphan_staging_files(save_root, true, &mut result, &mut cleaned_parents);
    for parent in cleaned_parents {
        remove_empty_ancestors(&parent, save_root);
    }
    result
}

#[tauri::command]
async fn get_storage_summary(state: State<'_, AppState>) -> Result<StorageSummary, String> {
    let cfg = state.engine.get_config().await;
    let tasks = state.engine.list_tasks().await;
    let active_or_paused_tasks = tasks
        .iter()
        .filter(|task| is_active_or_paused_status(task.status))
        .count();
    let repo_count = state.engine.repo_count().await;
    let history_count = state.engine.list_history(None).await.len();
    let save_root = PathBuf::from(&cfg.save_path);
    let (work_cache_bytes, work_cache_files) =
        tokio::task::spawn_blocking(move || scan_download_cache(&save_root))
            .await
            .map_err(err_str)?;
    #[cfg(target_os = "android")]
    let export_dir_label = "Download/BilibiliDown".to_string();
    #[cfg(not(target_os = "android"))]
    let export_dir_label = cfg.save_path.clone();
    Ok(StorageSummary {
        work_cache_bytes,
        work_cache_files,
        active_or_paused_tasks,
        repo_count,
        history_count,
        export_dir_label,
    })
}

#[tauri::command]
async fn clear_download_cache(state: State<'_, AppState>) -> Result<CacheCleanResult, String> {
    let cfg = state.engine.get_config().await;
    let save_root = PathBuf::from(&cfg.save_path);
    state
        .engine
        .run_exclusive_save_root_cleanup(&save_root, clean_download_cache)
        .await
        .map_err(err_str)
}

#[tauri::command]
async fn load_batch_config(state: State<'_, AppState>) -> Result<String, String> {
    state.engine.load_batch_config_text().await.map_err(err_str)
}

#[tauri::command]
async fn save_batch_config(state: State<'_, AppState>, content: String) -> Result<(), String> {
    state
        .engine
        .save_batch_config_text(&content)
        .await
        .map_err(err_str)
}

#[tauri::command]
async fn run_batch_config(
    state: State<'_, AppState>,
    content: String,
    default_qn: Option<u32>,
    default_mode: Option<DownloadMode>,
) -> Result<BatchRunReport, String> {
    state
        .engine
        .run_batch_resumable(&content, default_qn, default_mode)
        .await
        .map_err(err_str)
}

#[tauri::command]
async fn test_webhook(state: State<'_, AppState>, webhook_url: String) -> Result<(), String> {
    state
        .engine
        .test_webhook(&webhook_url)
        .await
        .map_err(err_str)
}

#[tauri::command]
async fn pick_directory() -> Result<Option<String>, String> {
    #[cfg(desktop)]
    {
        let picked = tokio::task::spawn_blocking(|| rfd::FileDialog::new().pick_folder())
            .await
            .map_err(err_str)?;
        Ok(picked.map(|p| p.to_string_lossy().to_string()))
    }
    #[cfg(mobile)]
    {
        Err("安卓版当前使用应用私有下载目录".into())
    }
}

#[tauri::command]
async fn pick_ffmpeg_file() -> Result<Option<String>, String> {
    #[cfg(desktop)]
    {
        let picked = tokio::task::spawn_blocking(|| {
            rfd::FileDialog::new()
                .add_filter("FFmpeg", &["exe", "bin"])
                .pick_file()
        })
        .await
        .map_err(err_str)?;
        Ok(picked.map(|p| p.to_string_lossy().to_string()))
    }
    #[cfg(mobile)]
    {
        Err("安卓版暂不支持选择外部 FFmpeg".into())
    }
}

#[cfg_attr(not(any(desktop, test)), allow(dead_code))]
fn is_unc_or_device_path(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let normalized = trimmed.replace('/', r"\");
    let lower = normalized.to_ascii_lowercase();
    if lower.starts_with(r"\\.\") || lower.starts_with(r"\\?\unc\") {
        return true;
    }
    if let Some(rest) = normalized.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        let is_drive_prefix = bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'\\';
        return !is_drive_prefix;
    }
    normalized.starts_with(r"\\")
}

#[cfg_attr(not(any(target_os = "android", test)), allow(dead_code))]
fn is_allowed_mediastore_uri(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
        || trimmed.contains('\\')
    {
        return false;
    }
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("content") {
        return false;
    }
    let (authority, path) = match rest.split_once('/') {
        Some((auth, p)) => (auth, p),
        None => return false,
    };
    authority == "media" && !path.is_empty()
}

#[cfg(desktop)]
fn is_path_in_open_whitelist(
    canonical_target: &Path,
    save_root: &Path,
    allowed_exact_paths: &HashSet<String>,
) -> bool {
    let target_str = canonical_target.to_string_lossy();
    if is_unc_or_device_path(&target_str) {
        return false;
    }
    if let Ok(canonical_root) = std::fs::canonicalize(save_root) {
        if canonical_target.starts_with(&canonical_root) {
            return true;
        }
    }
    for candidate in allowed_exact_paths {
        if is_unc_or_device_path(candidate) {
            continue;
        }
        if let Ok(canonical_candidate) = std::fs::canonicalize(candidate) {
            if canonical_candidate == canonical_target {
                return true;
            }
        }
    }
    false
}

#[cfg(target_os = "windows")]
fn windows_open_in_folder(cleaned_path: &str, is_dir: bool) -> Result<(), String> {
    let path_owned = cleaned_path.to_string();
    std::thread::spawn(move || windows_open_in_folder_sta(&path_owned, is_dir))
        .join()
        .map_err(|_| "打开文件夹线程异常终止".to_string())?
}

#[cfg(target_os = "windows")]
fn windows_open_in_folder_sta(cleaned_path: &str, is_dir: bool) -> Result<(), String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;

    #[link(name = "ole32")]
    extern "system" {
        fn CoInitializeEx(pv_reserved: *mut core::ffi::c_void, dw_co_init: u32) -> i32;
        fn CoUninitialize();
    }

    #[link(name = "shell32")]
    extern "system" {
        fn SHParseDisplayName(
            psz_name: *const u16,
            pbc: *mut core::ffi::c_void,
            ppidl: *mut *mut core::ffi::c_void,
            sfgao_in: u32,
            psfgao_out: *mut u32,
        ) -> i32;
        fn SHOpenFolderAndSelectItems(
            pidl_folder: *const core::ffi::c_void,
            cidl: u32,
            apidl: *const *const core::ffi::c_void,
            dw_flags: u32,
        ) -> i32;
        fn ILFree(pidl: *mut core::ffi::c_void);
        fn ShellExecuteW(
            hwnd: *mut core::ffi::c_void,
            lp_operation: *const u16,
            lp_file: *const u16,
            lp_parameters: *const u16,
            lp_directory: *const u16,
            n_show_cmd: i32,
        ) -> isize;
    }

    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }

    struct PidlGuard(*mut core::ffi::c_void);
    impl Drop for PidlGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { ILFree(self.0) };
            }
        }
    }

    const COINIT_APARTMENTTHREADED: u32 = 0x2;
    const COINIT_DISABLE_OLE1DDE: u32 = 0x4;
    const S_OK: i32 = 0;
    const S_FALSE: i32 = 1;
    const RPC_E_CHANGED_MODE: i32 = 0x8001_0106u32 as i32;
    const SW_SHOWNORMAL: i32 = 1;

    let init_hr = unsafe {
        CoInitializeEx(
            ptr::null_mut(),
            COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE,
        )
    };
    if init_hr < 0 && init_hr != RPC_E_CHANGED_MODE {
        return Err(format!(
            "初始化 COM 失败 (HRESULT=0x{:08X})",
            init_hr as u32
        ));
    }
    let _com = ComGuard(init_hr == S_OK || init_hr == S_FALSE);

    let wide_path: Vec<u16> = OsStr::new(cleaned_path)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    if is_dir {
        let verb: Vec<u16> = OsStr::new("explore")
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let ret = unsafe {
            ShellExecuteW(
                ptr::null_mut(),
                verb.as_ptr(),
                wide_path.as_ptr(),
                ptr::null(),
                ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if ret <= 32 {
            return Err(format!("打开目录失败 (ShellExecuteW code={ret})"));
        }
        return Ok(());
    }

    let mut pidl: *mut core::ffi::c_void = ptr::null_mut();
    let parse_hr = unsafe {
        SHParseDisplayName(
            wide_path.as_ptr(),
            ptr::null_mut(),
            &mut pidl,
            0,
            ptr::null_mut(),
        )
    };
    let _pidl_guard = PidlGuard(pidl);
    if parse_hr < 0 || _pidl_guard.0.is_null() {
        return Err(format!("解析路径失败 (HRESULT=0x{:08X})", parse_hr as u32));
    }
    let select_hr = unsafe { SHOpenFolderAndSelectItems(_pidl_guard.0, 0, ptr::null(), 0) };
    if select_hr < 0 {
        return Err(format!("定位文件失败 (HRESULT=0x{:08X})", select_hr as u32));
    }
    Ok(())
}

#[tauri::command]
async fn open_in_folder(state: State<'_, AppState>, path: String) -> Result<(), String> {
    #[cfg(desktop)]
    {
        if is_unc_or_device_path(&path) {
            return Err("拒绝打开网络路径或设备路径".into());
        }
        let cfg = state.engine.get_config().await;
        let save_root = PathBuf::from(&cfg.save_path);
        let mut allowed_exact_paths = HashSet::new();
        for task in state.engine.list_tasks().await {
            if let Some(out) = task.output_path {
                allowed_exact_paths.insert(out);
            }
        }
        for entry in state.engine.list_history(None).await {
            if !entry.output_path.is_empty() {
                allowed_exact_paths.insert(entry.output_path);
            }
        }

        tokio::task::spawn_blocking(move || {
            let target = Path::new(&path);
            if !target.exists() {
                return Err(format!("文件或目录不存在: {path}"));
            }
            let canonical = std::fs::canonicalize(target).map_err(err_str)?;
            if !is_path_in_open_whitelist(&canonical, &save_root, &allowed_exact_paths) {
                return Err("拒绝打开下载目录及记录之外的路径".into());
            }

            #[cfg(target_os = "windows")]
            {
                let cleaned = canonical
                    .to_string_lossy()
                    .strip_prefix(r"\\?\")
                    .map(ToString::to_string)
                    .unwrap_or_else(|| canonical.to_string_lossy().into_owned());
                windows_open_in_folder(&cleaned, canonical.is_dir())?;
            }

            #[cfg(target_os = "macos")]
            {
                let mut child = std::process::Command::new("open")
                    .args(["-R", &canonical.to_string_lossy()])
                    .spawn()
                    .map_err(err_str)?;
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
            }

            #[cfg(all(unix, not(target_os = "macos")))]
            {
                let dir = if canonical.is_dir() {
                    canonical.as_path()
                } else {
                    canonical.parent().unwrap_or(canonical.as_path())
                };
                let mut child = std::process::Command::new("xdg-open")
                    .arg(dir)
                    .spawn()
                    .map_err(err_str)?;
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
            }

            Ok(())
        })
        .await
        .map_err(err_str)?
    }
    #[cfg(mobile)]
    {
        let _ = (state, path);
        Err("移动端暂不支持在文件夹中打开文件".into())
    }
}

#[tauri::command]
async fn open_media_file(
    content_uri: String,
    mime_type: Option<String>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    #[cfg(target_os = "android")]
    {
        let trimmed = content_uri.trim();
        if !is_allowed_mediastore_uri(trimmed) {
            return Err("无效的媒体 URI".into());
        }
        let known_in_tasks = state
            .engine
            .list_tasks()
            .await
            .into_iter()
            .any(|task| task.content_uri.as_deref().map(str::trim) == Some(trimmed));
        let known_in_history = if known_in_tasks {
            true
        } else {
            state
                .engine
                .list_history(None)
                .await
                .into_iter()
                .any(|entry| entry.content_uri.as_deref().map(str::trim) == Some(trimmed))
        };
        if !known_in_history {
            return Err("拒绝打开未登记的媒体 URI".into());
        }
        state.media.open_media(trimmed.to_string(), mime_type).await
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (content_uri, mime_type, state);
        Err("仅安卓端支持通过媒体 URI 打开文件".into())
    }
}

#[tauri::command]
async fn get_notification_status(state: State<'_, AppState>) -> Result<NotificationStatus, String> {
    #[cfg(target_os = "android")]
    {
        state.media.get_notification_status().await
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = &state;
        Ok(NotificationStatus {
            supported: false,
            granted: true,
            foreground_running: false,
            requires_runtime_permission: false,
        })
    }
}

#[tauri::command]
async fn request_notification_permission(
    open_settings_if_denied: Option<bool>,
    state: State<'_, AppState>,
) -> Result<NotificationPermissionResult, String> {
    #[cfg(target_os = "android")]
    {
        state
            .media
            .request_notification_permission(open_settings_if_denied.unwrap_or(false))
            .await
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (open_settings_if_denied, &state);
        Ok(NotificationPermissionResult {
            granted: true,
            prompted: false,
            opened_settings: false,
        })
    }
}

#[tauri::command]
async fn sync_background_service(state: State<'_, AppState>) -> Result<(), String> {
    #[cfg(target_os = "android")]
    {
        let tasks = state.engine.list_tasks().await;
        state.media.sync_from_tasks(&tasks, true).await;
        Ok(())
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = &state;
        Ok(())
    }
}

#[tauri::command]
async fn take_pending_share(state: State<'_, AppState>) -> Result<Option<String>, String> {
    #[cfg(target_os = "android")]
    {
        state.media.take_pending_share().await
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = state;
        Ok(None)
    }
}

#[tauri::command]
async fn preview_name(state: State<'_, AppState>, name_format: String) -> Result<String, String> {
    let mut cfg = state.engine.get_config().await;
    cfg.name_format = name_format;
    let sample = ClipInfo {
        av_id: "BV1Yx411w777".into(),
        cid: 123456,
        av_title: "Rust 异步引擎实战".into(),
        title: "第1集 架构设计".into(),
        page: 1,
        remark: 1,
        pic_preview: String::new(),
        up_name: "UP示例".into(),
        up_id: "10086".into(),
        list_name: Some("技术收藏夹".into()),
        list_owner_name: Some("我".into()),
        list_owner_id: Some("1".into()),
        fav_time_ms: Some(1_730_000_000_000),
        ctime_ms: Some(1_729_000_000_000),
        duration_sec: Some(360),
        available_qualities: vec![],
        links: Default::default(),
    };
    Ok(format!("{}.mp4", format_clip_name(&sample, 80, &cfg)))
}

fn resolve_app_dirs(app: &tauri::App) -> (PathBuf, Option<PathBuf>) {
    #[cfg(desktop)]
    {
        // 1. Portable mode next to the executable (explicit `portable` marker or existing local config)
        if let Ok(exe_path) = std::env::current_exe() {
            if let Some(exe_dir) = exe_path.parent() {
                let local_cfg = exe_dir.join("config");
                if exe_dir.join("portable").exists()
                    || local_cfg.join("bili-rust.json").exists()
                    || local_cfg.join("app.config").exists()
                {
                    return (local_cfg, None);
                }
            }
        }

        // 2. Development workspace (Cargo.toml + existing config directory in ancestor)
        if let Ok(cwd) = std::env::current_dir() {
            for ancestor in cwd.ancestors().take(6) {
                let cfg_dir = ancestor.join("config");
                if ancestor.join("Cargo.toml").exists()
                    && (cfg_dir.join("bili-rust.json").exists()
                        || cfg_dir.join("app.config").exists())
                {
                    return (cfg_dir, None);
                }
            }
        }

        // 3. Packaged app: standard OS per-user config & Downloads/BilibiliDown directory
        let config_dir = app
            .path()
            .app_config_dir()
            .or_else(|_| app.path().app_data_dir())
            .unwrap_or_else(|_| PathBuf::from("./config"));
        let default_save_dir = app
            .path()
            .download_dir()
            .ok()
            .map(|d| d.join("BilibiliDown"));
        (config_dir, default_save_dir)
    }

    #[cfg(mobile)]
    {
        // Mobile: keep config and downloads inside the app's private data directory.
        let data_dir = app
            .path()
            .app_data_dir()
            .unwrap_or_else(|_| std::env::temp_dir().join("bilibilidown-rust-config"));
        let downloads_dir = data_dir.join("downloads");
        (data_dir, Some(downloads_dir))
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default()
        .setup(|app| {
            let (config_dir, default_save_dir) = resolve_app_dirs(app);
            #[cfg(target_os = "android")]
            let media = std::sync::Arc::new(android_media::AndroidMediaPlatform::new(app)?);

            #[cfg(target_os = "android")]
            let engine = match tauri::async_runtime::block_on(BiliEngine::init_with_platform(
                config_dir.clone(),
                default_save_dir.clone(),
                media.clone(),
            )) {
                Ok(e) => e,
                Err(primary_err) => {
                    eprintln!(
                        "Warning: failed to initialize BiliEngine in {}: {primary_err}; falling back to temp config dir",
                        config_dir.display()
                    );
                    let fallback_dir = std::env::temp_dir().join("bilibilidown-rust-config");
                    tauri::async_runtime::block_on(BiliEngine::init_with_platform(
                        fallback_dir,
                        default_save_dir.clone(),
                        media.clone(),
                    ))
                    .map_err(|fallback_err| {
                        format!(
                            "Failed to initialize BiliEngine (primary: {primary_err}; fallback: {fallback_err})"
                        )
                    })?
                }
            };

            #[cfg(not(target_os = "android"))]
            let engine = match tauri::async_runtime::block_on(BiliEngine::init_with_defaults(
                &config_dir,
                default_save_dir.as_deref(),
            )) {
                Ok(e) => e,
                Err(primary_err) => {
                    eprintln!(
                        "Warning: failed to initialize BiliEngine in {}: {primary_err}; falling back to temp config dir",
                        config_dir.display()
                    );
                    let fallback_dir = std::env::temp_dir().join("bilibilidown-rust-config");
                    tauri::async_runtime::block_on(BiliEngine::init_with_defaults(
                        &fallback_dir,
                        default_save_dir.as_deref(),
                    ))
                    .map_err(|fallback_err| {
                        format!(
                            "Failed to initialize BiliEngine (primary: {primary_err}; fallback: {fallback_err})"
                        )
                    })?
                }
            };

            // Android must never keep a stale desktop/relative save path: force the
            // private downloads directory and keep `ffmpeg_path` at a harmless value.
            #[cfg(target_os = "android")]
            if let Some(ref downloads_dir) = default_save_dir {
                let mut cfg = tauri::async_runtime::block_on(engine.get_config());
                let save_path_in_downloads =
                    is_android_save_path_valid(&cfg.save_path, downloads_dir);
                let ffmpeg_harmless = matches!(cfg.ffmpeg_path.trim(), "" | "ffmpeg");
                if !save_path_in_downloads || !ffmpeg_harmless {
                    cfg.save_path = downloads_dir.to_string_lossy().to_string();
                    if !ffmpeg_harmless {
                        cfg.ffmpeg_path = "ffmpeg".to_string();
                    }
                    if let Err(err) = tauri::async_runtime::block_on(engine.update_config(cfg)) {
                        eprintln!("Warning: failed to persist Android private save path: {err}");
                    }
                }
            }

            // Emit real-time download progress updates to the frontend
            let mut rx = engine.subscribe_downloads();
            let app_handle = app.handle().clone();
            let progress_engine = engine.clone();
            #[cfg(target_os = "android")]
            let progress_media = media.clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    match rx.recv().await {
                        Ok(snapshot) => {
                            let _ = app_handle.emit("download-progress", &snapshot);
                            #[cfg(target_os = "android")]
                            {
                                let all_tasks = progress_engine.list_tasks().await;
                                progress_media
                                    .handle_task_snapshot(&snapshot, &all_tasks)
                                    .await;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            let all_tasks = progress_engine.list_tasks().await;
                            for task in &all_tasks {
                                let _ = app_handle.emit("download-progress", task);
                            }
                            #[cfg(target_os = "android")]
                            {
                                progress_media.sync_after_lag(&all_tasks).await;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            });

            #[cfg(target_os = "android")]
            media.start_pending_share_listener(app.handle().clone());

            // Android restores and checks the encrypted session on the first profile call.
            #[cfg(not(target_os = "android"))]
            {
            let startup_engine = engine.clone();
            let startup_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let cfg = startup_engine.get_config().await;
                if cfg.auto_refresh_cookie_on_startup {
                    if let Ok(CookieRefreshResult::Refreshed { user }) =
                        startup_engine.check_and_refresh_cookie(false).await
                    {
                        let _ = startup_handle.emit("cookie-refreshed", &user);
                    }
                }
            });

            }

            // Build system tray icon & menu (desktop only)
            #[cfg(desktop)]
            let tray_available = {
                let show_item = MenuItem::with_id(app, "show", "显示主窗口", true, None::<&str>)?;
                let quit_item = MenuItem::with_id(app, "quit", "退出程序", true, None::<&str>)?;
                let tray_menu = Menu::with_items(app, &[&show_item, &quit_item])?;

                let mut tray_builder = TrayIconBuilder::new()
                    .menu(&tray_menu)
                    .tooltip("BilibiliDown Rust")
                    .on_menu_event(|app, event| match event.id.as_ref() {
                        "show" => {
                            if let Some(w) = app.get_webview_window("main") {
                                let _ = w.show();
                                let _ = w.unminimize();
                                let _ = w.set_focus();
                            }
                        }
                        "quit" => {
                            app.exit(0);
                        }
                        _ => {}
                    })
                    .on_tray_icon_event(|tray, event| {
                        if let TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            ..
                        } = event
                        {
                            let app = tray.app_handle();
                            if let Some(w) = app.get_webview_window("main") {
                                let _ = w.show();
                                let _ = w.unminimize();
                                let _ = w.set_focus();
                            }
                        }
                    });

                if let Some(icon) = app.default_window_icon().cloned() {
                    tray_builder = tray_builder.icon(icon);
                }
                match tray_builder.build(app) {
                    Ok(_) => true,
                    Err(err) => {
                        eprintln!("Warning: failed to initialize system tray icon: {err}");
                        false
                    }
                }
            };

            #[cfg(desktop)]
            let (initial_close_to_tray, initial_minimize_to_tray) = {
                let cfg = tauri::async_runtime::block_on(engine.get_config());
                (cfg.close_to_tray, cfg.minimize_to_tray)
            };

            app.manage(AppState {
                engine,
                #[cfg(target_os = "android")]
                auth: android_auth::AndroidAuth::new(app)?,
                #[cfg(target_os = "android")]
                media,
                #[cfg(desktop)]
                tray_available: AtomicBool::new(tray_available),
                #[cfg(desktop)]
                close_to_tray: AtomicBool::new(initial_close_to_tray),
                #[cfg(desktop)]
                minimize_to_tray: AtomicBool::new(initial_minimize_to_tray),
                config_save_lock: tokio::sync::Mutex::new(()),
            });
            Ok(())
        });

    #[cfg(target_os = "android")]
    let builder = builder
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(android_auth::plugin())
        .plugin(android_media::plugin());

    #[cfg(desktop)]
    let builder = builder.on_window_event(|window, event| match event {
        WindowEvent::CloseRequested { api, .. } => {
            if let Some(state) = window.try_state::<AppState>() {
                if state.tray_available.load(Ordering::Acquire)
                    && state.close_to_tray.load(Ordering::Acquire)
                {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        }
        WindowEvent::Resized(_) if window.is_minimized().unwrap_or(false) => {
            if let Some(state) = window.try_state::<AppState>() {
                if state.tray_available.load(Ordering::Acquire)
                    && state.minimize_to_tray.load(Ordering::Acquire)
                {
                    let _ = window.hide();
                }
            }
        }
        _ => {}
    });

    builder
        .invoke_handler(tauri::generate_handler![
            parse_input,
            enqueue_download,
            enqueue_batch,
            list_tasks,
            pause_task,
            resume_or_retry_task,
            cancel_task,
            pause_all_tasks,
            resume_or_retry_all_tasks,
            cancel_all_tasks,
            clear_finished_tasks,
            get_config,
            save_config,
            get_user_info,
            generate_qr_login,
            poll_qr_login,
            cancel_qr_login,
            set_cookies,
            check_and_refresh_cookie,
            list_history,
            delete_history_entry,
            clear_history,
            logout,
            check_ffmpeg,
            get_repo_count,
            load_batch_config,
            save_batch_config,
            run_batch_config,
            test_webhook,
            pick_directory,
            pick_ffmpeg_file,
            open_in_folder,
            open_media_file,
            get_notification_status,
            request_notification_permission,
            sync_background_service,
            take_pending_share,
            preview_name,
            get_storage_summary,
            clear_download_cache,
        ])
        .run(tauri::generate_context!())
        .expect("error while running BilibiliDown Rust Tauri application");
}

#[cfg(test)]
mod storage_cache_tests {
    use super::{clean_download_cache, scan_download_cache};
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempRoot {
        path: PathBuf,
    }

    impl TempRoot {
        fn new(name: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "bili-storage-cache-test-{name}-{}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn scan_and_clean_only_private_cache_files() {
        let root = TempRoot::new("scan-clean");
        let work_dir = root.path.join(".bili-work").join("v1").join("abc");
        fs::create_dir_all(&work_dir).unwrap();
        let part_path = work_dir.join("seg-0000.part");
        fs::write(&part_path, b"0123456789").unwrap();

        let subdir = root.path.join("subdir");
        fs::create_dir_all(&subdir).unwrap();
        let staging_path = subdir.join(".bili-123-1.tmp.mp4");
        fs::write(&staging_path, b"abcdef").unwrap();

        let user_empty_dir = root.path.join("user-empty-folder");
        fs::create_dir_all(&user_empty_dir).unwrap();

        let nested_staging_dir = root.path.join("series").join("ep1");
        fs::create_dir_all(&nested_staging_dir).unwrap();
        let nested_staging = nested_staging_dir.join(".bili-456-2.tmp");
        fs::write(&nested_staging, b"xy").unwrap();

        let keep_path = root.path.join("keep.mp4");
        fs::write(&keep_path, b"keep-video-content").unwrap();
        let config_path = root.path.join("bili-rust.json");
        fs::write(&config_path, b"{}").unwrap();

        let (bytes, files) = scan_download_cache(&root.path);
        assert_eq!(bytes, 18);
        assert_eq!(files, 3);

        let result = clean_download_cache(&root.path);
        assert_eq!(result.freed_bytes, 18);
        assert_eq!(result.removed_files, 3);
        assert!(!part_path.exists());
        assert!(!staging_path.exists());
        assert!(!subdir.exists());
        assert!(!nested_staging.exists());
        assert!(!nested_staging_dir.exists());
        assert!(!root.path.join("series").exists());
        assert!(!root.path.join(".bili-work").exists());
        assert!(
            user_empty_dir.exists(),
            "user-created empty dir must be preserved"
        );
        assert!(root.path.exists(), "save_root must never be deleted");
        assert_eq!(fs::read(&keep_path).unwrap(), b"keep-video-content");
        assert_eq!(fs::read(&config_path).unwrap(), b"{}");

        assert_eq!(scan_download_cache(&root.path), (0, 0));
    }

    #[test]
    fn sanitize_config_locks_config_dir_and_rejects_root_save_path() {
        use super::{is_filesystem_root_path, sanitize_config_for_save};
        use bili_core::config::AppConfig;
        use std::path::Path;

        assert!(is_filesystem_root_path(Path::new("/")));
        #[cfg(target_os = "windows")]
        {
            assert!(is_filesystem_root_path(Path::new(r"C:\")));
            assert!(is_filesystem_root_path(Path::new(r"C:/")));
            assert!(is_filesystem_root_path(Path::new(r"C:\foo\..")));
            assert!(!is_filesystem_root_path(Path::new(r"C:\Downloads\Bili")));
        }

        let current = AppConfig {
            config_dir: "/safe/config".into(),
            save_path: "/safe/downloads".into(),
            ..AppConfig::default()
        };
        let incoming = AppConfig {
            config_dir: "/evil/config".into(),
            save_path: if cfg!(target_os = "windows") {
                r"C:\Users\demo\Downloads".into()
            } else {
                "/tmp/downloads".into()
            },
            ..AppConfig::default()
        };
        let sanitized = sanitize_config_for_save(incoming, &current).unwrap();
        assert_eq!(sanitized.config_dir, "/safe/config");

        #[cfg(desktop)]
        {
            let padded = AppConfig {
                save_path: if cfg!(target_os = "windows") {
                    r"  C:\Users\demo\Downloads  ".into()
                } else {
                    "  /tmp/downloads  ".into()
                },
                ..AppConfig::default()
            };
            let trimmed = sanitize_config_for_save(padded, &current).unwrap();
            assert_eq!(trimmed.save_path, trimmed.save_path.trim());
            assert!(!trimmed.save_path.starts_with(' '));
            assert!(!trimmed.save_path.ends_with(' '));
        }

        let root_incoming = AppConfig {
            save_path: if cfg!(target_os = "windows") {
                r"C:\".into()
            } else {
                "/".into()
            },
            ..AppConfig::default()
        };
        #[cfg(desktop)]
        assert!(sanitize_config_for_save(root_incoming, &current).is_err());
    }

    #[test]
    fn unc_and_device_paths_are_rejected() {
        use super::is_unc_or_device_path;

        assert!(is_unc_or_device_path(r"\\server\share\video.mp4"));
        assert!(is_unc_or_device_path(r"//server/share/video.mp4"));
        assert!(is_unc_or_device_path(r"\\?\UNC\server\share\video.mp4"));
        assert!(is_unc_or_device_path(r"\\?\unc\server\share\video.mp4"));
        assert!(is_unc_or_device_path(r"\\.\pipe\something"));
        assert!(is_unc_or_device_path(r"\\.\C:\video.mp4"));
        assert!(is_unc_or_device_path(r"\\?\GLOBALROOT\Device\Harddisk0"));
        assert!(!is_unc_or_device_path(r"\\?\C:\Downloads\video.mp4"));
        assert!(!is_unc_or_device_path(r"C:\Downloads\a, b.mp4"));
        assert!(!is_unc_or_device_path("/home/user/Downloads/video.mp4"));
    }

    #[test]
    fn mediastore_uri_validation_enforces_scheme_and_authority() {
        use super::is_allowed_mediastore_uri;

        assert!(is_allowed_mediastore_uri(
            "content://media/external/downloads/12345"
        ));
        assert!(is_allowed_mediastore_uri(
            "content://media/external_primary/video/media/42"
        ));
        assert!(!is_allowed_mediastore_uri("file:///data/data/app/secret"));
        assert!(!is_allowed_mediastore_uri(
            "content://com.bilibilidown.rust.fileprovider/shared/a.mp4"
        ));
        assert!(!is_allowed_mediastore_uri(
            "content://media@evil.example/external/downloads/1"
        ));
        assert!(!is_allowed_mediastore_uri("content://media/"));
        assert!(!is_allowed_mediastore_uri("content://media/1\n2"));
    }

    #[cfg(desktop)]
    #[test]
    fn open_whitelist_allows_save_root_and_exact_record_only() {
        use super::is_path_in_open_whitelist;
        use std::collections::HashSet;

        let root = TempRoot::new("open-whitelist");
        let save_root = root.path.join("downloads");
        fs::create_dir_all(&save_root).unwrap();
        let inside_file = save_root.join("ok, video.mp4");
        fs::write(&inside_file, b"ok").unwrap();

        let outside_allowed = root.path.join("external-record.mp4");
        fs::write(&outside_allowed, b"ok").unwrap();
        let outside_denied = root.path.join("secret.txt");
        fs::write(&outside_denied, b"no").unwrap();

        let mut exact = HashSet::new();
        exact.insert(outside_allowed.to_string_lossy().into_owned());

        let canon_inside = fs::canonicalize(&inside_file).unwrap();
        let canon_allowed = fs::canonicalize(&outside_allowed).unwrap();
        let canon_denied = fs::canonicalize(&outside_denied).unwrap();

        assert!(is_path_in_open_whitelist(&canon_inside, &save_root, &exact));
        assert!(is_path_in_open_whitelist(
            &canon_allowed,
            &save_root,
            &exact
        ));
        assert!(!is_path_in_open_whitelist(
            &canon_denied,
            &save_root,
            &exact
        ));
    }

    #[test]
    fn android_save_path_validation_requires_downloads_dir() {
        use super::is_android_save_path_valid;
        use std::path::Path;

        let downloads = Path::new("/data/user/0/com.bilibilidown.rust/downloads");
        assert!(is_android_save_path_valid(
            "/data/user/0/com.bilibilidown.rust/downloads",
            downloads
        ));
        assert!(is_android_save_path_valid(
            "/data/user/0/com.bilibilidown.rust/downloads/sub",
            downloads
        ));
        assert!(!is_android_save_path_valid("", downloads));
        assert!(!is_android_save_path_valid("   ", downloads));
        assert!(!is_android_save_path_valid(
            "/data/user/0/com.bilibilidown.rust",
            downloads
        ));
        assert!(!is_android_save_path_valid(
            "/data/user/0/com.bilibilidown.rust/no_backup",
            downloads
        ));
        assert!(!is_android_save_path_valid(
            "/data/user/0/com.bilibilidown.rust/downloads2",
            downloads
        ));
        assert!(!is_android_save_path_valid(
            "/data/user/0/com.bilibilidown.rust/downloads/../no_backup",
            downloads
        ));
    }
}
