use crate::downloader::TaskSignal;
use crate::error::Result;
use crate::ffmpeg::{
    concat_segments_with_cancel, mux_video_audio_with_cancel, remux_single_with_cancel,
    FFMPEG_PROCESS_TIMEOUT,
};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The kind of media assembly operation requested from the platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MuxKind {
    VideoAudio,
    VideoOnly,
    AudioOnly,
    ConcatSegments,
}

/// Platform-specific stream selection policy.
///
/// Desktop keeps the historical behavior (uses `AppConfig` priorities and no
/// disallowed codecs/audio IDs). Android uses `MediaMuxer`-friendly streams.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamPolicy {
    pub preferred_video_codecs: Option<Vec<u32>>,
    pub disallowed_video_codecs: Vec<u32>,
    pub preferred_audio_ids: Option<Vec<i32>>,
    /// Audio IDs excluded only when muxing audio with video. Pure `AudioOnly`
    /// downloads may still keep them as a fallback.
    pub disallowed_mux_audio_ids: Vec<i32>,
}

impl StreamPolicy {
    pub fn desktop_default() -> Self {
        Self {
            preferred_video_codecs: None,
            disallowed_video_codecs: Vec::new(),
            preferred_audio_ids: None,
            disallowed_mux_audio_ids: Vec::new(),
        }
    }

    pub fn android_media_muxer() -> Self {
        Self {
            // AVC = 7, HEVC = 12
            preferred_video_codecs: Some(vec![7, 12]),
            // AV1 = 13
            disallowed_video_codecs: vec![13],
            // 320K / 132K / 64K AAC
            preferred_audio_ids: Some(vec![30280, 30232, 30216]),
            // FLAC = 30251, Dolby = 30250
            disallowed_mux_audio_ids: vec![30251, 30250],
        }
    }
}

/// Request describing how a completed private staging file should be published.
#[derive(Debug, Clone)]
pub struct PublishRequest {
    pub staging_path: PathBuf,
    pub target_base_dir: PathBuf,
    pub stem: String,
    pub extension: String,
    pub auto_number_when_exists: bool,
    pub is_sidecar: bool,
}

/// Result of publishing a staging file to the platform-visible destination.
#[derive(Debug, Clone)]
pub struct PublishedOutput {
    /// Desktop: absolute path string. Android: `Download/BilibiliDown/<displayName>`.
    pub output_path: String,
    pub file_size: u64,
    pub content_uri: Option<String>,
    pub display_name: Option<String>,
}

/// Abstraction over platform-specific media muxing and final file publishing.
pub trait DownloadPlatform: Send + Sync {
    fn stream_policy(&self) -> StreamPolicy {
        StreamPolicy::desktop_default()
    }

    fn mux_stage_label(&self, kind: MuxKind) -> &'static str {
        match kind {
            MuxKind::VideoAudio => "FFmpeg 合并音视频",
            MuxKind::VideoOnly => "FFmpeg 封装视频",
            MuxKind::AudioOnly => "FFmpeg 封装音频",
            MuxKind::ConcatSegments => "合并分段视频",
        }
    }

    fn publish_stage_label(&self) -> Option<&'static str> {
        None
    }

    fn mux_video_audio(
        &self,
        ffmpeg_path: String,
        video_path: PathBuf,
        audio_path: PathBuf,
        output_path: PathBuf,
        signal: TaskSignal,
        on_drop_guard: Box<dyn Send + 'static>,
    ) -> BoxFuture<'static, Result<()>>;

    fn remux_single(
        &self,
        ffmpeg_path: String,
        input_path: PathBuf,
        output_path: PathBuf,
        audio_only: bool,
        signal: TaskSignal,
        on_drop_guard: Box<dyn Send + 'static>,
    ) -> BoxFuture<'static, Result<()>>;

    fn concat_segments(
        &self,
        ffmpeg_path: String,
        segment_paths: Vec<PathBuf>,
        output_path: PathBuf,
        signal: TaskSignal,
        on_drop_guard: Box<dyn Send + 'static>,
    ) -> BoxFuture<'static, Result<()>>;

    fn publish_output(
        &self,
        req: PublishRequest,
        signal: TaskSignal,
    ) -> BoxFuture<'static, Result<PublishedOutput>>;

    fn prepare_publish_output(
        &self,
        _req: PublishRequest,
        _signal: TaskSignal,
    ) -> BoxFuture<'static, Result<Option<PublishedOutput>>> {
        Box::pin(async { Ok(None) })
    }

    fn finalize_prepared_output(
        &self,
        _output_path: String,
        _content_uri: Option<String>,
        _signal: TaskSignal,
    ) -> BoxFuture<'static, Result<Option<PublishedOutput>>> {
        Box::pin(async { Ok(None) })
    }

    fn discard_prepared_output(&self, _content_uri: String) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }

    fn output_exists(
        &self,
        output_path: String,
        content_uri: Option<String>,
    ) -> BoxFuture<'static, bool>;
}

/// Desktop implementation preserving the existing FFmpeg and local-FS behavior.
pub struct DesktopPlatform;

fn validate_sidecar_stem(stem: &str) -> Result<()> {
    if stem.is_empty()
        || stem == "."
        || stem == ".."
        || stem.contains('/')
        || stem.contains('\\')
        || stem.contains('\0')
        || stem.chars().any(char::is_control)
    {
        return Err(crate::error::BiliError::Config(format!(
            "非法的附属文件主名（包含路径穿越或控制字符）: {stem:?}"
        )));
    }
    Ok(())
}

impl DownloadPlatform for DesktopPlatform {
    fn mux_video_audio(
        &self,
        ffmpeg_path: String,
        video_path: PathBuf,
        audio_path: PathBuf,
        output_path: PathBuf,
        signal: TaskSignal,
        on_drop_guard: Box<dyn Send + 'static>,
    ) -> BoxFuture<'static, Result<()>> {
        Box::pin(async move {
            mux_video_audio_with_cancel(
                &ffmpeg_path,
                &video_path,
                &audio_path,
                &output_path,
                FFMPEG_PROCESS_TIMEOUT,
                signal.wait_cancelled(),
                Some(on_drop_guard),
            )
            .await
        })
    }

    fn remux_single(
        &self,
        ffmpeg_path: String,
        input_path: PathBuf,
        output_path: PathBuf,
        audio_only: bool,
        signal: TaskSignal,
        on_drop_guard: Box<dyn Send + 'static>,
    ) -> BoxFuture<'static, Result<()>> {
        Box::pin(async move {
            remux_single_with_cancel(
                &ffmpeg_path,
                &input_path,
                &output_path,
                audio_only,
                FFMPEG_PROCESS_TIMEOUT,
                signal.wait_cancelled(),
                Some(on_drop_guard),
            )
            .await
        })
    }

    fn concat_segments(
        &self,
        ffmpeg_path: String,
        segment_paths: Vec<PathBuf>,
        output_path: PathBuf,
        signal: TaskSignal,
        on_drop_guard: Box<dyn Send + 'static>,
    ) -> BoxFuture<'static, Result<()>> {
        Box::pin(async move {
            concat_segments_with_cancel(
                &ffmpeg_path,
                &segment_paths,
                &output_path,
                FFMPEG_PROCESS_TIMEOUT,
                signal.wait_cancelled(),
                Some(on_drop_guard),
            )
            .await
        })
    }

    fn publish_output(
        &self,
        req: PublishRequest,
        _signal: TaskSignal,
    ) -> BoxFuture<'static, Result<PublishedOutput>> {
        Box::pin(async move {
            let ext = crate::naming::validate_extension(&req.extension)?;
            if req.is_sidecar {
                validate_sidecar_stem(&req.stem)?;
            }
            tokio::task::spawn_blocking(move || {
                let final_path = if req.is_sidecar {
                    let dst = req.target_base_dir.join(format!("{}{}", req.stem, ext));
                    crate::downloader::output::commit_exact_no_overwrite_path(
                        &req.staging_path,
                        &dst,
                        #[cfg(test)]
                        None,
                    )?;
                    dst
                } else {
                    crate::downloader::output::commit_with_candidates_path(
                        &req.staging_path,
                        &req.target_base_dir,
                        &req.stem,
                        &ext,
                        req.auto_number_when_exists,
                        #[cfg(test)]
                        None,
                    )?
                };
                let file_size = std::fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);
                let display_name = final_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(ToString::to_string);
                Ok(PublishedOutput {
                    output_path: final_path.to_string_lossy().to_string(),
                    file_size,
                    content_uri: None,
                    display_name,
                })
            })
            .await
            .map_err(|e| crate::error::BiliError::Other(format!("发布文件任务异常: {e}")))?
        })
    }

    fn output_exists(
        &self,
        output_path: String,
        _content_uri: Option<String>,
    ) -> BoxFuture<'static, bool> {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || Path::new(&output_path).is_file())
                .await
                .unwrap_or(false)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tempfile::tempdir;

    fn block_on<F: Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f)
    }

    #[test]
    fn stream_policy_defaults_and_android_values() {
        let desktop = StreamPolicy::desktop_default();
        assert_eq!(desktop.preferred_video_codecs, None);
        assert!(desktop.disallowed_video_codecs.is_empty());
        assert_eq!(desktop.preferred_audio_ids, None);
        assert!(desktop.disallowed_mux_audio_ids.is_empty());

        let android = StreamPolicy::android_media_muxer();
        assert_eq!(android.preferred_video_codecs, Some(vec![7, 12]));
        assert_eq!(android.disallowed_video_codecs, vec![13]);
        assert_eq!(android.preferred_audio_ids, Some(vec![30280, 30232, 30216]));
        assert_eq!(android.disallowed_mux_audio_ids, vec![30251, 30250]);
    }

    #[test]
    fn desktop_platform_default_labels_and_publish() {
        let platform = DesktopPlatform;
        assert_eq!(
            platform.mux_stage_label(MuxKind::VideoAudio),
            "FFmpeg 合并音视频"
        );
        assert_eq!(
            platform.mux_stage_label(MuxKind::VideoOnly),
            "FFmpeg 封装视频"
        );
        assert_eq!(
            platform.mux_stage_label(MuxKind::AudioOnly),
            "FFmpeg 封装音频"
        );
        assert_eq!(
            platform.mux_stage_label(MuxKind::ConcatSegments),
            "合并分段视频"
        );
        assert_eq!(platform.publish_stage_label(), None);

        block_on(async {
            let dir = tempdir().unwrap();
            let base = dir.path().join("out");
            std::fs::create_dir_all(&base).unwrap();
            let staging = dir.path().join("staging.tmp.mp4");
            std::fs::write(&staging, b"MEDIA").unwrap();

            let first = platform
                .publish_output(
                    PublishRequest {
                        staging_path: staging.clone(),
                        target_base_dir: base.clone(),
                        stem: "clip".into(),
                        extension: ".mp4".into(),
                        auto_number_when_exists: true,
                        is_sidecar: false,
                    },
                    TaskSignal::new(),
                )
                .await
                .unwrap();
            assert_eq!(first.file_size, 5);
            assert_eq!(first.content_uri, None);
            assert_eq!(first.display_name.as_deref(), Some("clip.mp4"));
            assert_eq!(PathBuf::from(&first.output_path), base.join("clip.mp4"));
            assert!(!staging.exists());

            // Second commit with auto numbering must produce clip(01).mp4.
            let staging2 = dir.path().join("staging2.tmp.mp4");
            std::fs::write(&staging2, b"MEDIA2").unwrap();
            let second = platform
                .publish_output(
                    PublishRequest {
                        staging_path: staging2.clone(),
                        target_base_dir: base.clone(),
                        stem: "clip".into(),
                        extension: ".mp4".into(),
                        auto_number_when_exists: true,
                        is_sidecar: false,
                    },
                    TaskSignal::new(),
                )
                .await
                .unwrap();
            assert_eq!(second.display_name.as_deref(), Some("clip(01).mp4"));
            assert_eq!(second.file_size, 6);

            // Sidecar commits exact target and refuses overwrite.
            let existing_sidecar = base.join("clip.ass");
            std::fs::write(&existing_sidecar, b"KEEP").unwrap();
            let staging3 = dir.path().join("staging3.tmp.ass");
            std::fs::write(&staging3, b"NEW").unwrap();
            let err = platform
                .publish_output(
                    PublishRequest {
                        staging_path: staging3.clone(),
                        target_base_dir: base.clone(),
                        stem: "clip".into(),
                        extension: ".ass".into(),
                        auto_number_when_exists: true,
                        is_sidecar: true,
                    },
                    TaskSignal::new(),
                )
                .await
                .unwrap_err();
            assert!(err.to_string().contains("目标文件已存在"));
            assert_eq!(std::fs::read(&existing_sidecar).unwrap(), b"KEEP");
            assert!(staging3.exists());

            assert!(
                platform
                    .output_exists(base.join("clip.mp4").to_string_lossy().to_string(), None)
                    .await
            );
            assert!(
                !platform
                    .output_exists(base.join("missing.mp4").to_string_lossy().to_string(), None)
                    .await
            );
        });
    }

    #[test]
    fn box_future_is_send() {
        fn assert_send<T: Send>(_: &T) {}
        let fut: BoxFuture<'static, ()> = Box::pin(async {});
        assert_send(&fut);
        let _ = Arc::new(());
    }
}
