//! Android only media bridge.
//!
//! Routes native media muxing, MediaStore export, existence checks and media
//! opening through the Kotlin `com.bilibilidown.rust.MediaPlugin` registered by
//! this module.
use crate::{NotificationPermissionResult, NotificationStatus};
use bili_core::downloader::TaskSignal;
use bili_core::error::{BiliError, Result};
use bili_core::model::{DownloadTaskSnapshot, TaskStatus};
use bili_core::platform::{
    BoxFuture, DownloadPlatform, MuxKind, PublishRequest, PublishedOutput, StreamPolicy,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{
    plugin::{Builder, PluginHandle, TauriPlugin},
    AppHandle, Emitter, Manager, Wry,
};
use tokio::sync::{watch, Mutex};

const CANCEL_ACK_TIMEOUT: Duration = Duration::from_secs(5);
const NATIVE_STOP_TIMEOUT: Duration = Duration::from_secs(15);
const NOTIFICATION_SYNC_INTERVAL: Duration = Duration::from_millis(600);

/// Newtype wrapper so our `PluginHandle<Wry>` never collides with the raw
/// `PluginHandle<Wry>` managed by `android_auth`.
pub struct MediaPluginHandle(pub PluginHandle<Wry>);

pub fn plugin() -> TauriPlugin<Wry> {
    Builder::new("android-media")
        .setup(|app, api| {
            let handle = api.register_android_plugin("com.bilibilidown.rust", "MediaPlugin")?;
            app.manage(MediaPluginHandle(handle));
            Ok(())
        })
        .build()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MuxVideoAudioArgs {
    job_id: String,
    video_path: String,
    audio_path: String,
    output_path: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RemuxSingleArgs {
    job_id: String,
    input_path: String,
    output_path: String,
    audio_only: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ConcatSegmentsArgs {
    job_id: String,
    segment_paths: Vec<String>,
    output_path: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ExportToDownloadsArgs {
    job_id: String,
    source_path: String,
    stem: String,
    extension: String,
    mime_type: String,
    auto_number: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FinalizePreparedExportArgs {
    content_uri: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DiscardPendingExportArgs {
    content_uri: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CancelJobArgs {
    job_id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MediaExistsArgs {
    content_uri: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OpenMediaArgs {
    content_uri: String,
    mime_type: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SyncDownloadNotificationArgs {
    active_count: u32,
    title: String,
    stage_label: String,
    progress_percent: u32,
    indeterminate: bool,
    speed_bytes_per_sec: u64,
    user_initiated: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WaitPendingShareArgs {
    since_seq: u64,
}

#[allow(dead_code)]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WaitPendingShareResponse {
    #[serde(default)]
    seq: u64,
    #[serde(default)]
    cancelled: bool,
}

#[allow(dead_code)]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SyncDownloadNotificationResponse {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    foreground_active: bool,
    #[serde(default)]
    notification_enabled: bool,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PostDownloadEventArgs {
    event_id: String,
    title: String,
    text: String,
    is_error: bool,
    content_uri: Option<String>,
}

#[allow(dead_code)]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PostDownloadEventResponse {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    posted: bool,
}

#[allow(dead_code)]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GetNotificationStatusResponse {
    #[serde(default)]
    granted: bool,
    #[serde(default)]
    foreground_running: bool,
    #[serde(default)]
    sdk_int: u32,
    #[serde(default)]
    requires_runtime_permission: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RequestNotificationPermissionArgs {
    open_settings_if_denied: bool,
}

#[allow(dead_code)]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RequestNotificationPermissionResponse {
    #[serde(default)]
    granted: bool,
    #[serde(default)]
    prompted: bool,
    #[serde(default)]
    opened_settings: bool,
}

#[allow(dead_code)]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MuxResponse {
    ok: bool,
    #[serde(default)]
    size_bytes: u64,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

#[allow(dead_code)]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExportResponse {
    ok: bool,
    #[serde(default)]
    content_uri: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    visible_path: Option<String>,
    #[serde(default)]
    size_bytes: u64,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

#[allow(dead_code)]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DiscardPendingExportResponse {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    deleted: bool,
}

#[allow(dead_code)]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CancelJobResponse {
    #[serde(default)]
    ok: bool,
}

#[allow(dead_code)]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MediaExistsResponse {
    #[serde(default)]
    exists: bool,
    #[serde(default)]
    size_bytes: u64,
}

#[allow(dead_code)]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OpenMediaResponse {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TakePendingShareResponse {
    #[serde(default)]
    text: String,
}

enum JobInvokeError {
    Cancelled,
    Plugin(String),
}

#[derive(Default)]
struct NotificationWorkerState {
    last_active_count: u32,
    last_stage_key: String,
    last_sync_at: Option<Instant>,
    fgs_timed_out: bool,
}

pub struct AndroidMediaPlatform {
    handle: PluginHandle<Wry>,
    notified_terminals: Mutex<HashMap<String, TaskStatus>>,
    sync_tx: watch::Sender<Vec<DownloadTaskSnapshot>>,
    force_sync_pending: Arc<AtomicBool>,
}

impl AndroidMediaPlatform {
    pub fn new(app: &tauri::App) -> tauri::Result<Self> {
        let state = app.state::<MediaPluginHandle>();
        let handle = state.inner().0.clone();
        let (sync_tx, mut sync_rx) = watch::channel(Vec::<DownloadTaskSnapshot>::new());
        let force_sync_pending = Arc::new(AtomicBool::new(false));
        let worker_handle = handle.clone();
        let worker_force = force_sync_pending.clone();

        tauri::async_runtime::spawn(async move {
            let mut worker_state = NotificationWorkerState::default();
            loop {
                if sync_rx.changed().await.is_err() {
                    break;
                }
                loop {
                    let tasks = sync_rx.borrow_and_update().clone();
                    let force = worker_force.swap(false, Ordering::AcqRel);
                    let Some((payload, delay)) =
                        compute_sync_payload(&mut worker_state, &tasks, force)
                    else {
                        break;
                    };
                    if let Some(wait_dur) = delay {
                        tokio::select! {
                            biased;
                            changed = sync_rx.changed() => {
                                if changed.is_err() {
                                    return;
                                }
                                continue;
                            }
                            _ = tokio::time::sleep(wait_dur) => {
                                if sync_rx.has_changed().unwrap_or(false) {
                                    continue;
                                }
                            }
                        }
                    }
                    worker_state.last_active_count = payload.active_count;
                    worker_state.last_sync_at = Some(Instant::now());
                    if payload.active_count == 0 {
                        worker_state.last_stage_key.clear();
                    } else {
                        worker_state.last_stage_key =
                            format!("{}|{}", payload.title, payload.stage_label);
                    }
                    if let Some(code) = push_sync_notification(&worker_handle, payload).await {
                        if code == "FGS_TIMED_OUT" {
                            worker_state.fgs_timed_out = true;
                        } else if force {
                            worker_state.fgs_timed_out = false;
                        }
                    } else if force {
                        worker_state.fgs_timed_out = false;
                    }
                    if !sync_rx.has_changed().unwrap_or(false) {
                        break;
                    }
                }
            }
        });

        Ok(Self {
            handle,
            notified_terminals: Mutex::new(HashMap::new()),
            sync_tx,
            force_sync_pending,
        })
    }

    pub fn start_pending_share_listener(&self, app_handle: AppHandle<Wry>) {
        let handle = self.handle.clone();
        tauri::async_runtime::spawn(async move {
            let mut since_seq = 0u64;
            loop {
                match handle
                    .run_mobile_plugin_async::<WaitPendingShareResponse>(
                        "waitPendingShare",
                        WaitPendingShareArgs { since_seq },
                    )
                    .await
                {
                    Ok(resp) if resp.cancelled => {
                        if resp.seq > since_seq {
                            since_seq = resp.seq;
                        }
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                    Ok(resp) => {
                        if resp.seq > since_seq {
                            since_seq = resp.seq;
                            let _ = app_handle.emit("pending-share-updated", ());
                        }
                    }
                    Err(err) => {
                        eprintln!("[android-media] waitPendingShare failed: {err}");
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                }
            }
        });
    }

    pub async fn open_media(
        &self,
        content_uri: String,
        mime_type: Option<String>,
    ) -> std::result::Result<(), String> {
        let content_uri = content_uri.trim().to_string();
        if !crate::is_allowed_mediastore_uri(&content_uri) {
            return Err("无效的媒体 URI".to_string());
        }
        let mime_type = mime_type.and_then(|raw| {
            let trimmed = raw.trim();
            if trimmed.is_empty() || !is_allowed_open_mime_type(trimmed) {
                None
            } else {
                Some(trimmed.to_string())
            }
        });
        let payload = OpenMediaArgs {
            content_uri,
            mime_type,
        };
        let response = self
            .handle
            .run_mobile_plugin_async::<OpenMediaResponse>("openMedia", payload)
            .await
            .map_err(|err| format!("打开媒体文件失败: {err}"))?;
        if response.ok {
            Ok(())
        } else {
            let code = response_code(response.code);
            let message = response_message(response.message, "打开媒体文件失败");
            Err(format!("{message} [{code}]"))
        }
    }

    pub async fn take_pending_share(&self) -> std::result::Result<Option<String>, String> {
        let response = self
            .handle
            .run_mobile_plugin_async::<TakePendingShareResponse>("takePendingShare", ())
            .await
            .map_err(|err| format!("获取待处理分享失败: {err}"))?;
        let text = response.text.trim();
        if text.is_empty() {
            Ok(None)
        } else {
            Ok(Some(text.to_string()))
        }
    }

    /// React to a single task snapshot: fire terminal notifications once and
    /// enqueue an async debounced sync for the Kotlin foreground service.
    pub async fn handle_task_snapshot(
        &self,
        snapshot: &DownloadTaskSnapshot,
        all_tasks: &[DownloadTaskSnapshot],
    ) {
        let events = {
            let mut notified = self.notified_terminals.lock().await;
            collect_terminal_events(&mut notified, &[snapshot], all_tasks)
        };
        self.post_terminal_events(events).await;
        self.sync_from_tasks(all_tasks, false).await;
    }

    /// Idempotent resync after broadcast `RecvError::Lagged`: replays any missed
    /// `Completed`/`Failed` terminal notifications that were not yet recorded in
    /// `notified_terminals`, then synchronizes the foreground service.
    pub async fn sync_after_lag(&self, all_tasks: &[DownloadTaskSnapshot]) {
        let events = {
            let mut notified = self.notified_terminals.lock().await;
            let refs: Vec<&DownloadTaskSnapshot> = all_tasks.iter().collect();
            collect_terminal_events(&mut notified, &refs, all_tasks)
        };
        self.post_terminal_events(events).await;
        self.sync_from_tasks(all_tasks, false).await;
    }

    async fn post_terminal_events(&self, events: Vec<PostDownloadEventArgs>) {
        for payload in events {
            let is_error = payload.is_error;
            if let Err(err) = self.post_download_event(payload).await {
                let kind = if is_error { "failed" } else { "completed" };
                eprintln!("[android-media] postDownloadEvent({kind}) failed: {err}");
            }
        }
    }

    /// Synchronize the foreground service and progress notification with the
    /// current task list via the decoupled debounced worker.
    pub async fn sync_from_tasks(&self, all_tasks: &[DownloadTaskSnapshot], force: bool) {
        if force {
            self.force_sync_pending.store(true, Ordering::Release);
        }
        let _ = self.sync_tx.send(all_tasks.to_vec());
    }

    async fn post_download_event(
        &self,
        payload: PostDownloadEventArgs,
    ) -> std::result::Result<PostDownloadEventResponse, String> {
        self.handle
            .run_mobile_plugin_async::<PostDownloadEventResponse>("postDownloadEvent", payload)
            .await
            .map_err(|err| err.to_string())
    }

    pub async fn get_notification_status(&self) -> std::result::Result<NotificationStatus, String> {
        let response = self
            .handle
            .run_mobile_plugin_async::<GetNotificationStatusResponse>("getNotificationStatus", ())
            .await
            .map_err(|err| format!("获取通知状态失败: {err}"))?;
        Ok(NotificationStatus {
            supported: true,
            granted: response.granted,
            foreground_running: response.foreground_running,
            requires_runtime_permission: response.requires_runtime_permission,
        })
    }

    pub async fn request_notification_permission(
        &self,
        open_settings_if_denied: bool,
    ) -> std::result::Result<NotificationPermissionResult, String> {
        let payload = RequestNotificationPermissionArgs {
            open_settings_if_denied,
        };
        let response = self
            .handle
            .run_mobile_plugin_async::<RequestNotificationPermissionResponse>(
                "requestNotificationPermission",
                payload,
            )
            .await
            .map_err(|err| format!("请求通知权限失败: {err}"))?;
        Ok(NotificationPermissionResult {
            granted: response.granted,
            prompted: response.prompted,
            opened_settings: response.opened_settings,
        })
    }
}

fn is_allowed_open_mime_type(raw: &str) -> bool {
    let base = raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if base.is_empty() || base.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    if matches!(
        base.as_str(),
        "text/plain" | "text/vtt" | "text/x-ssa" | "text/x-ass" | "application/x-subrip"
    ) {
        return true;
    }
    let Some((top, sub)) = base.split_once('/') else {
        return false;
    };
    let valid_sub = !sub.is_empty()
        && sub
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-'));
    valid_sub && matches!(top, "video" | "audio" | "image")
}

fn compute_sync_payload(
    state: &mut NotificationWorkerState,
    all_tasks: &[DownloadTaskSnapshot],
    force: bool,
) -> Option<(SyncDownloadNotificationArgs, Option<Duration>)> {
    let active: Vec<&DownloadTaskSnapshot> = all_tasks
        .iter()
        .filter(|task| is_active_status(task.status))
        .collect();
    let active_count = active.len() as u32;

    if active_count == 0 {
        if force || state.last_active_count > 0 {
            return Some((
                SyncDownloadNotificationArgs {
                    active_count: 0,
                    title: String::new(),
                    stage_label: String::new(),
                    progress_percent: 0,
                    indeterminate: false,
                    speed_bytes_per_sec: 0,
                    user_initiated: force,
                },
                None,
            ));
        }
        return None;
    }

    if !force && state.fgs_timed_out {
        return None;
    }

    let primary = active
        .iter()
        .copied()
        .find(|task| task.status == TaskStatus::Muxing)
        .or_else(|| {
            active
                .iter()
                .copied()
                .find(|task| task.status == TaskStatus::Downloading)
        })
        .or_else(|| {
            active
                .iter()
                .copied()
                .find(|task| task.status == TaskStatus::Resolving)
        })
        .or_else(|| {
            active
                .iter()
                .copied()
                .find(|task| task.status == TaskStatus::Queued)
        })
        .unwrap_or(active[0]);

    let speed_bytes_per_sec: u64 = active.iter().map(|task| task.speed_bytes_per_sec).sum();
    let progress_percent = if active_count == 1 {
        (primary.progress * 100.0).round().clamp(0.0, 100.0) as u32
    } else {
        let average = active
            .iter()
            .map(|task| task.progress.clamp(0.0, 1.0))
            .sum::<f64>()
            / active_count as f64;
        (average * 100.0).round().clamp(0.0, 100.0) as u32
    };
    let indeterminate = active_count == 1
        && primary.total_bytes == 0
        && progress_percent == 0
        && matches!(
            primary.status,
            TaskStatus::Queued | TaskStatus::Resolving | TaskStatus::Downloading
        );
    let stage_key = format!("{}|{}", primary.title, primary.stage_label);
    let immediate = force
        || state.last_active_count == 0
        || state.last_active_count != active_count
        || stage_key != state.last_stage_key;
    let delay = if immediate {
        None
    } else {
        let elapsed = state
            .last_sync_at
            .map(|at| at.elapsed())
            .unwrap_or(NOTIFICATION_SYNC_INTERVAL);
        if elapsed >= NOTIFICATION_SYNC_INTERVAL {
            None
        } else {
            Some(NOTIFICATION_SYNC_INTERVAL - elapsed)
        }
    };

    Some((
        SyncDownloadNotificationArgs {
            active_count,
            title: primary.title.clone(),
            stage_label: primary.stage_label.clone(),
            progress_percent,
            indeterminate,
            speed_bytes_per_sec,
            user_initiated: force,
        },
        delay,
    ))
}

async fn push_sync_notification(
    handle: &PluginHandle<Wry>,
    payload: SyncDownloadNotificationArgs,
) -> Option<String> {
    match handle
        .run_mobile_plugin_async::<SyncDownloadNotificationResponse>(
            "syncDownloadNotification",
            payload,
        )
        .await
    {
        Ok(response) => {
            if !response.ok {
                let code = response_code(response.code);
                eprintln!(
                    "[android-media] syncDownloadNotification rejected: code={} message={}",
                    code,
                    response_message(response.message, "unknown")
                );
                Some(code)
            } else {
                response
                    .code
                    .map(|c| c.trim().to_string())
                    .filter(|c| !c.is_empty())
            }
        }
        Err(err) => {
            eprintln!("[android-media] syncDownloadNotification failed: {err}");
            None
        }
    }
}

fn collect_terminal_events(
    notified: &mut HashMap<String, TaskStatus>,
    snapshots: &[&DownloadTaskSnapshot],
    all_tasks: &[DownloadTaskSnapshot],
) -> Vec<PostDownloadEventArgs> {
    let current_ids: HashSet<&str> = all_tasks.iter().map(|t| t.id.as_str()).collect();
    notified.retain(|id, _| current_ids.contains(id.as_str()));

    let mut events = Vec::new();
    for snapshot in snapshots {
        if is_active_status(snapshot.status) {
            notified.remove(&snapshot.id);
        } else if snapshot.status == TaskStatus::Completed
            && notified.get(&snapshot.id) != Some(&TaskStatus::Completed)
        {
            notified.insert(snapshot.id.clone(), TaskStatus::Completed);
            events.push(PostDownloadEventArgs {
                event_id: snapshot.id.clone(),
                title: "下载完成".to_string(),
                text: format!(
                    "{} · 已保存到 {}",
                    snapshot.title,
                    snapshot
                        .output_path
                        .as_deref()
                        .unwrap_or("Download/BilibiliDown")
                ),
                is_error: false,
                content_uri: snapshot.content_uri.clone(),
            });
        } else if snapshot.status == TaskStatus::Failed
            && notified.get(&snapshot.id) != Some(&TaskStatus::Failed)
        {
            notified.insert(snapshot.id.clone(), TaskStatus::Failed);
            events.push(PostDownloadEventArgs {
                event_id: snapshot.id.clone(),
                title: "下载失败".to_string(),
                text: format!(
                    "{} · {}",
                    snapshot.title,
                    snapshot.error.as_deref().unwrap_or("请打开应用查看详情")
                ),
                is_error: true,
                content_uri: None,
            });
        }
    }
    events
}

fn is_active_status(status: TaskStatus) -> bool {
    matches!(
        status,
        TaskStatus::Queued | TaskStatus::Resolving | TaskStatus::Downloading | TaskStatus::Muxing
    )
}

impl DownloadPlatform for AndroidMediaPlatform {
    fn stream_policy(&self) -> StreamPolicy {
        StreamPolicy::android_media_muxer()
    }

    fn mux_stage_label(&self, kind: MuxKind) -> &'static str {
        match kind {
            MuxKind::VideoAudio => "正在合并音视频",
            MuxKind::VideoOnly => "正在封装视频",
            MuxKind::AudioOnly => "正在封装音频",
            MuxKind::ConcatSegments => "正在合并分段",
        }
    }

    fn publish_stage_label(&self) -> Option<&'static str> {
        Some("正在导出到 Download/BilibiliDown")
    }

    fn mux_video_audio(
        &self,
        _ffmpeg_path: String,
        video_path: std::path::PathBuf,
        audio_path: std::path::PathBuf,
        output_path: std::path::PathBuf,
        signal: TaskSignal,
        on_drop_guard: Box<dyn Send + 'static>,
    ) -> BoxFuture<'static, Result<()>> {
        let handle = self.handle.clone();
        Box::pin(async move {
            let job_id = next_job_id();
            let payload = MuxVideoAudioArgs {
                job_id: job_id.clone(),
                video_path: path_to_string(video_path),
                audio_path: path_to_string(audio_path),
                output_path: path_to_string(output_path),
            };
            match invoke_cancellable::<MuxResponse, _>(
                &handle,
                "muxVideoAudio",
                &job_id,
                payload,
                &signal,
                Some(on_drop_guard),
            )
            .await
            {
                Ok(response) => map_mux_response(response),
                Err(JobInvokeError::Cancelled) => Err(BiliError::Cancelled),
                Err(JobInvokeError::Plugin(detail)) => {
                    Err(BiliError::Ffmpeg(format!("[NATIVE_ERROR] {detail}")))
                }
            }
        })
    }

    fn remux_single(
        &self,
        _ffmpeg_path: String,
        input_path: std::path::PathBuf,
        output_path: std::path::PathBuf,
        audio_only: bool,
        signal: TaskSignal,
        on_drop_guard: Box<dyn Send + 'static>,
    ) -> BoxFuture<'static, Result<()>> {
        let handle = self.handle.clone();
        Box::pin(async move {
            let job_id = next_job_id();
            let payload = RemuxSingleArgs {
                job_id: job_id.clone(),
                input_path: path_to_string(input_path),
                output_path: path_to_string(output_path),
                audio_only,
            };
            match invoke_cancellable::<MuxResponse, _>(
                &handle,
                "remuxSingle",
                &job_id,
                payload,
                &signal,
                Some(on_drop_guard),
            )
            .await
            {
                Ok(response) => map_mux_response(response),
                Err(JobInvokeError::Cancelled) => Err(BiliError::Cancelled),
                Err(JobInvokeError::Plugin(detail)) => {
                    Err(BiliError::Ffmpeg(format!("[NATIVE_ERROR] {detail}")))
                }
            }
        })
    }

    fn concat_segments(
        &self,
        _ffmpeg_path: String,
        segment_paths: Vec<std::path::PathBuf>,
        output_path: std::path::PathBuf,
        signal: TaskSignal,
        on_drop_guard: Box<dyn Send + 'static>,
    ) -> BoxFuture<'static, Result<()>> {
        let handle = self.handle.clone();
        Box::pin(async move {
            let job_id = next_job_id();
            let payload = ConcatSegmentsArgs {
                job_id: job_id.clone(),
                segment_paths: segment_paths.into_iter().map(path_to_string).collect(),
                output_path: path_to_string(output_path),
            };
            match invoke_cancellable::<MuxResponse, _>(
                &handle,
                "concatSegments",
                &job_id,
                payload,
                &signal,
                Some(on_drop_guard),
            )
            .await
            {
                Ok(response) => map_mux_response(response),
                Err(JobInvokeError::Cancelled) => Err(BiliError::Cancelled),
                Err(JobInvokeError::Plugin(detail)) => {
                    Err(BiliError::Ffmpeg(format!("[NATIVE_ERROR] {detail}")))
                }
            }
        })
    }

    fn publish_output(
        &self,
        req: PublishRequest,
        signal: TaskSignal,
    ) -> BoxFuture<'static, Result<PublishedOutput>> {
        let handle = self.handle.clone();
        Box::pin(async move {
            let job_id = next_job_id();
            let mime_type = mime_type_for_extension(&req.extension).to_string();
            let auto_number = if req.is_sidecar {
                false
            } else {
                req.auto_number_when_exists
            };
            let fallback_name = format!("{}{}", req.stem, normalize_extension(&req.extension));
            let payload = ExportToDownloadsArgs {
                job_id: job_id.clone(),
                source_path: path_to_string(req.staging_path),
                stem: req.stem,
                extension: req.extension,
                mime_type,
                auto_number,
            };
            match invoke_cancellable::<ExportResponse, _>(
                &handle,
                "exportToDownloads",
                &job_id,
                payload,
                &signal,
                None,
            )
            .await
            {
                Ok(response) => map_export_response(response, &fallback_name),
                Err(JobInvokeError::Cancelled) => Err(BiliError::Cancelled),
                Err(JobInvokeError::Plugin(detail)) => Err(BiliError::Other(format!(
                    "导出失败 [NATIVE_ERROR]: {detail}"
                ))),
            }
        })
    }

    fn prepare_publish_output(
        &self,
        req: PublishRequest,
        signal: TaskSignal,
    ) -> BoxFuture<'static, Result<Option<PublishedOutput>>> {
        if req.is_sidecar {
            return Box::pin(async { Ok(None) });
        }
        let handle = self.handle.clone();
        Box::pin(async move {
            let job_id = next_job_id();
            let mime_type = mime_type_for_extension(&req.extension).to_string();
            let fallback_name = format!("{}{}", req.stem, normalize_extension(&req.extension));
            let payload = ExportToDownloadsArgs {
                job_id: job_id.clone(),
                source_path: path_to_string(req.staging_path),
                stem: req.stem,
                extension: req.extension,
                mime_type,
                auto_number: req.auto_number_when_exists,
            };
            match invoke_cancellable::<ExportResponse, _>(
                &handle,
                "prepareExportToDownloads",
                &job_id,
                payload,
                &signal,
                None,
            )
            .await
            {
                Ok(response) => map_export_response(response, &fallback_name).map(Some),
                Err(JobInvokeError::Cancelled) => Err(BiliError::Cancelled),
                Err(JobInvokeError::Plugin(detail)) => Err(BiliError::Other(format!(
                    "导出失败 [NATIVE_ERROR]: {detail}"
                ))),
            }
        })
    }

    fn finalize_prepared_output(
        &self,
        output_path: String,
        content_uri: Option<String>,
        _signal: TaskSignal,
    ) -> BoxFuture<'static, Result<Option<PublishedOutput>>> {
        let handle = self.handle.clone();
        Box::pin(async move {
            let trimmed = match content_uri.as_deref() {
                Some(uri) => uri.trim(),
                None => return Ok(None),
            };
            if trimmed.is_empty() || !trimmed.starts_with("content://") {
                return Ok(None);
            }
            let fallback_name = Path::new(&output_path)
                .file_name()
                .and_then(|name| name.to_str())
                .map(ToString::to_string)
                .unwrap_or_else(|| output_path.clone());
            let payload = FinalizePreparedExportArgs {
                content_uri: trimmed.to_string(),
            };
            let response = handle
                .run_mobile_plugin_async::<ExportResponse>("finalizePreparedExport", payload)
                .await
                .map_err(|err| BiliError::Other(format!("导出失败 [NATIVE_ERROR]: {err}")))?;
            if !response.ok && response.code.as_deref().map(str::trim) == Some("NOT_FOUND") {
                return Ok(None);
            }
            map_export_response(response, &fallback_name).map(Some)
        })
    }

    fn discard_prepared_output(&self, content_uri: String) -> BoxFuture<'static, ()> {
        let handle = self.handle.clone();
        Box::pin(async move {
            let trimmed = content_uri.trim();
            if !trimmed.starts_with("content://") {
                return;
            }
            let payload = DiscardPendingExportArgs {
                content_uri: trimmed.to_string(),
            };
            let _ = handle
                .run_mobile_plugin_async::<DiscardPendingExportResponse>(
                    "discardPendingExport",
                    payload,
                )
                .await;
        })
    }

    fn output_exists(
        &self,
        output_path: String,
        content_uri: Option<String>,
    ) -> BoxFuture<'static, bool> {
        let handle = self.handle.clone();
        Box::pin(async move {
            if let Some(uri) = content_uri.as_deref() {
                let trimmed = uri.trim();
                if !trimmed.is_empty() && trimmed.starts_with("content://") {
                    let payload = MediaExistsArgs {
                        content_uri: trimmed.to_string(),
                    };
                    return match handle
                        .run_mobile_plugin_async::<MediaExistsResponse>("mediaExists", payload)
                        .await
                    {
                        Ok(response) => response.exists,
                        Err(_) => false,
                    };
                }
            }
            Path::new(&output_path).is_file()
        })
    }
}

async fn invoke_cancellable<T, P>(
    handle: &PluginHandle<Wry>,
    command: &'static str,
    job_id: &str,
    payload: P,
    signal: &TaskSignal,
    on_drop_guard: Option<Box<dyn Send + 'static>>,
) -> std::result::Result<T, JobInvokeError>
where
    T: DeserializeOwned + Send,
    P: Serialize + Send,
{
    // Keep the workspace/writer guard alive for the entire native call, including
    // the cancellation drain below, so `WorkspaceLease` cannot be released while
    // Kotlin is still writing files.
    let guard = on_drop_guard;
    if signal.is_cancelled() {
        drop(guard);
        return Err(JobInvokeError::Cancelled);
    }

    let native = handle.run_mobile_plugin_async::<T>(command, payload);
    tokio::pin!(native);
    let cancel_wait = signal.wait_cancelled();
    tokio::pin!(cancel_wait);

    tokio::select! {
        biased;
        _ = &mut cancel_wait => {
            let cancel_payload = CancelJobArgs {
                job_id: job_id.to_string(),
            };
            let _ = tokio::time::timeout(
                CANCEL_ACK_TIMEOUT,
                handle.run_mobile_plugin_async::<CancelJobResponse>("cancelJob", cancel_payload),
            )
            .await;
            // Wait (bounded) for the native mux/export worker to stop writing
            // before releasing the guard.
            let _ = tokio::time::timeout(NATIVE_STOP_TIMEOUT, &mut native).await;
            drop(guard);
            Err(JobInvokeError::Cancelled)
        }
        result = &mut native => {
            drop(guard);
            match result {
                Ok(value) => Ok(value),
                Err(err) => Err(JobInvokeError::Plugin(err.to_string())),
            }
        }
    }
}

fn map_mux_response(response: MuxResponse) -> Result<()> {
    if response.ok {
        return Ok(());
    }
    let code = response_code(response.code);
    let message = response_message(response.message, "");
    match code.as_str() {
        "CANCELLED" => Err(BiliError::Cancelled),
        "TARGET_EXISTS" => Err(BiliError::Other(
            "目标文件已存在，且已关闭自动编号（无覆盖）".into(),
        )),
        _ => Err(BiliError::Ffmpeg(format!("[{code}] {message}"))),
    }
}

fn map_export_response(response: ExportResponse, fallback_name: &str) -> Result<PublishedOutput> {
    if !response.ok {
        let code = response_code(response.code);
        let message = response_message(response.message, "");
        return match code.as_str() {
            "CANCELLED" => Err(BiliError::Cancelled),
            "TARGET_EXISTS" => Err(BiliError::Other(
                "目标文件已存在，且已关闭自动编号（无覆盖）".into(),
            )),
            _ => Err(BiliError::Other(format!("导出失败 [{code}]: {message}"))),
        };
    }
    let content_uri = response.content_uri.filter(|v| !v.trim().is_empty());
    let display_name = response.display_name.filter(|v| !v.trim().is_empty());
    let visible_path = response.visible_path.filter(|v| !v.trim().is_empty());
    let display_for_path = display_name
        .clone()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| fallback_name.to_string());
    let output_path =
        visible_path.unwrap_or_else(|| format!("Download/BilibiliDown/{display_for_path}"));
    Ok(PublishedOutput {
        output_path,
        file_size: response.size_bytes,
        content_uri,
        display_name,
    })
}

fn response_code(code: Option<String>) -> String {
    code.map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "UNKNOWN_ERROR".to_string())
}

fn response_message(message: Option<String>, fallback: &str) -> String {
    match message.map(|value| value.trim().to_string()) {
        Some(value) if !value.is_empty() => value,
        _ => fallback.to_string(),
    }
}

fn normalize_extension(extension: &str) -> String {
    let trimmed = extension
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase();
    if trimmed.is_empty() {
        String::new()
    } else {
        format!(".{trimmed}")
    }
}

fn mime_type_for_extension(extension: &str) -> &'static str {
    let last_segment = extension
        .trim()
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match last_segment.as_str() {
        "mp4" => "video/mp4",
        "m4a" => "audio/mp4",
        "flac" => "audio/flac",
        "mp3" => "audio/mpeg",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "srt" | "ass" => "application/octet-stream",
        _ => "application/octet-stream",
    }
}

fn path_to_string(path: std::path::PathBuf) -> String {
    path.to_string_lossy().into_owned()
}

static JOB_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_job_id() -> String {
    let seq = JOB_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("android-media-{}-{nanos:x}-{seq:x}", std::process::id())
}
