//! Android only media bridge.
//!
//! Routes native media muxing, MediaStore export, existence checks and media
//! opening through the Kotlin `com.bilibilidown.rust.MediaPlugin` registered by
//! this module.
use bili_core::downloader::TaskSignal;
use bili_core::error::{BiliError, Result};
use bili_core::platform::{
    BoxFuture, DownloadPlatform, MuxKind, PublishRequest, PublishedOutput, StreamPolicy,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{
    plugin::{Builder, PluginHandle, TauriPlugin},
    Manager, Wry,
};

const CANCEL_ACK_TIMEOUT: Duration = Duration::from_secs(5);
const NATIVE_STOP_TIMEOUT: Duration = Duration::from_secs(15);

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

enum JobInvokeError {
    Cancelled,
    Plugin(String),
}

pub struct AndroidMediaPlatform {
    handle: PluginHandle<Wry>,
}

impl AndroidMediaPlatform {
    pub fn new(app: &tauri::App) -> tauri::Result<Self> {
        let state = app.state::<MediaPluginHandle>();
        Ok(Self {
            handle: state.inner().0.clone(),
        })
    }

    pub async fn open_media(
        &self,
        content_uri: String,
        mime_type: Option<String>,
    ) -> std::result::Result<(), String> {
        let content_uri = content_uri.trim().to_string();
        if !content_uri.starts_with("content://") {
            return Err("无效的媒体 URI".to_string());
        }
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
                Err(JobInvokeError::Plugin(detail)) => {
                    Err(BiliError::Other(format!("导出失败 [NATIVE_ERROR]: {detail}")))
                }
            }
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
        "TARGET_EXISTS" => {
            Err(BiliError::Other("目标文件已存在，且已关闭自动编号（无覆盖）".into()))
        }
        _ => Err(BiliError::Ffmpeg(format!("[{code}] {message}"))),
    }
}

fn map_export_response(response: ExportResponse, fallback_name: &str) -> Result<PublishedOutput> {
    if !response.ok {
        let code = response_code(response.code);
        let message = response_message(response.message, "");
        return match code.as_str() {
            "CANCELLED" => Err(BiliError::Cancelled),
            "TARGET_EXISTS" => {
                Err(BiliError::Other("目标文件已存在，且已关闭自动编号（无覆盖）".into()))
            }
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
    let trimmed = extension.trim().trim_start_matches('.').to_ascii_lowercase();
    if trimmed.is_empty() {
        String::new()
    } else {
        format!(".{trimmed}")
    }
}

fn mime_type_for_extension(extension: &str) -> &'static str {
    match normalize_extension(extension).as_str() {
        ".mp4" => "video/mp4",
        ".m4a" => "audio/mp4",
        ".flac" => "audio/flac",
        ".mp3" => "audio/mpeg",
        ".jpg" | ".jpeg" => "image/jpeg",
        ".png" => "image/png",
        ".webp" => "image/webp",
        ".srt" | ".ass" => "text/plain",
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
