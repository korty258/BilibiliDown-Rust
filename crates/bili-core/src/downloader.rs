use crate::client::BiliClient;
use crate::config::AppConfig;
use crate::danmuku::{subtitle_json_to_srt, write_danmaku_ass_file};
use crate::error::{BiliError, Result};
use crate::ffmpeg::{concat_segments, mux_video_audio, remux_single};
use crate::history::DownloadHistory;
use crate::model::{
    ClipInfo, DownloadFormat, DownloadMode, DownloadRequest, DownloadTaskSnapshot,
    QualityRequirement, ResolvedMedia, TaskStatus, VideoQuality,
};
use crate::naming::{format_clip_name, resolve_output_path};
use crate::notifier::send_webhook;
use crate::parsers::resolve_media;
use crate::repo::DownloadRepo;
use flate2::read::DeflateDecoder;
use futures_util::StreamExt;
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tokio::io::AsyncWriteExt;
use tokio::sync::{broadcast, Notify, RwLock, Semaphore};
use uuid::Uuid;

struct TaskControl {
    cancelled: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    wake: Arc<Notify>,
}

/// Async concurrent download queue with multi-thread Range acceleration, true resume,
/// pause/resume/retry, progress broadcast, FFmpeg muxing, repo dedup, and webhook push.
#[derive(Clone)]
pub struct DownloadManager {
    client: BiliClient,
    config: Arc<RwLock<AppConfig>>,
    repo: Arc<RwLock<DownloadRepo>>,
    history: Arc<RwLock<DownloadHistory>>,
    semaphore: Arc<Semaphore>,
    tasks: Arc<RwLock<HashMap<String, DownloadTaskSnapshot>>>,
    task_order: Arc<RwLock<Vec<String>>>,
    requests: Arc<RwLock<HashMap<String, DownloadRequest>>>,
    controls: Arc<RwLock<HashMap<String, TaskControl>>>,
    events_tx: broadcast::Sender<DownloadTaskSnapshot>,
}

impl DownloadManager {
    pub fn new(
        client: BiliClient,
        config: Arc<RwLock<AppConfig>>,
        repo: Arc<RwLock<DownloadRepo>>,
        history: Arc<RwLock<DownloadHistory>>,
        max_concurrent: usize,
    ) -> Self {
        let (events_tx, _) = broadcast::channel(512);
        Self {
            client,
            config,
            repo,
            history,
            semaphore: Arc::new(Semaphore::new(max_concurrent.max(1))),
            tasks: Arc::new(RwLock::new(HashMap::new())),
            task_order: Arc::new(RwLock::new(Vec::new())),
            requests: Arc::new(RwLock::new(HashMap::new())),
            controls: Arc::new(RwLock::new(HashMap::new())),
            events_tx,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<DownloadTaskSnapshot> {
        self.events_tx.subscribe()
    }

    pub async fn list_tasks(&self) -> Vec<DownloadTaskSnapshot> {
        let order = self.task_order.read().await;
        let tasks = self.tasks.read().await;
        order.iter().filter_map(|id| tasks.get(id).cloned()).collect()
    }

    pub async fn pause_task(&self, task_id: &str) -> bool {
        if let Some(ctrl) = self.controls.read().await.get(task_id) {
            ctrl.paused.store(true, Ordering::SeqCst);
            ctrl.wake.notify_waiters();
            self.update_task(task_id, |t| {
                if matches!(
                    t.status,
                    TaskStatus::Queued | TaskStatus::Resolving | TaskStatus::Downloading
                ) {
                    t.status = TaskStatus::Paused;
                    t.stage_label = "已暂停（保留断点）".into();
                    t.speed_bytes_per_sec = 0;
                }
            })
            .await;
            return true;
        }
        false
    }

    pub async fn cancel_task(&self, task_id: &str) -> bool {
        if let Some(ctrl) = self.controls.read().await.get(task_id) {
            ctrl.cancelled.store(true, Ordering::SeqCst);
            ctrl.wake.notify_waiters();
            self.update_task(task_id, |t| {
                if !matches!(t.status, TaskStatus::Completed | TaskStatus::Failed) {
                    t.status = TaskStatus::Cancelled;
                    t.stage_label = "已取消".into();
                    t.speed_bytes_per_sec = 0;
                }
            })
            .await;
            return true;
        }
        false
    }

    /// Resume a paused task or retry a failed/cancelled task in-place (preserving `.part` files when paused).
    pub async fn resume_or_retry_task(&self, task_id: &str) -> bool {
        let Some(req) = self.requests.read().await.get(task_id).cloned() else {
            return false;
        };

        let cancelled = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let wake = Arc::new(Notify::new());
        self.controls.write().await.insert(
            task_id.to_string(),
            TaskControl {
                cancelled: cancelled.clone(),
                paused: paused.clone(),
                wake: wake.clone(),
            },
        );

        self.update_task(task_id, |t| {
            t.status = TaskStatus::Queued;
            t.stage_label = "等待继续下载".into();
            t.error = None;
            t.speed_bytes_per_sec = 0;
        })
        .await;

        let manager = self.clone();
        let id = task_id.to_string();
        tokio::spawn(async move {
            manager.run_task(id, req, cancelled, paused, wake).await;
        });
        true
    }

    pub async fn clear_finished(&self) {
        let mut tasks = self.tasks.write().await;
        let mut order = self.task_order.write().await;
        let mut controls = self.controls.write().await;
        let mut requests = self.requests.write().await;
        order.retain(|id| {
            let keep = tasks
                .get(id)
                .map(|t| {
                    matches!(
                        t.status,
                        TaskStatus::Queued
                            | TaskStatus::Resolving
                            | TaskStatus::Downloading
                            | TaskStatus::Muxing
                            | TaskStatus::Paused
                    )
                })
                .unwrap_or(false);
            if !keep {
                tasks.remove(id);
                controls.remove(id);
                requests.remove(id);
            }
            keep
        });
    }

    /// Enqueue a download request and return the newly created task snapshot immediately.
    pub async fn enqueue(&self, req: DownloadRequest) -> DownloadTaskSnapshot {
        let id = Uuid::new_v4().to_string();
        let display_title = if req.clip.title == req.clip.av_title || req.clip.title.is_empty() {
            req.clip.av_title.clone()
        } else {
            format!("{} - {}", req.clip.av_title, req.clip.title)
        };

        let snapshot = DownloadTaskSnapshot {
            id: id.clone(),
            av_id: req.clip.av_id.clone(),
            cid: req.clip.cid,
            page: req.clip.page,
            title: display_title,
            requested_qn: req.qn,
            real_qn: req.qn,
            status: TaskStatus::Queued,
            stage_label: "等待队列".into(),
            downloaded_bytes: 0,
            total_bytes: 0,
            speed_bytes_per_sec: 0,
            progress: 0.0,
            output_path: None,
            notice: None,
            error: None,
        };

        let cancelled = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let wake = Arc::new(Notify::new());
        self.tasks.write().await.insert(id.clone(), snapshot.clone());
        self.task_order.write().await.push(id.clone());
        self.requests.write().await.insert(id.clone(), req.clone());
        self.controls.write().await.insert(
            id.clone(),
            TaskControl {
                cancelled: cancelled.clone(),
                paused: paused.clone(),
                wake: wake.clone(),
            },
        );
        let _ = self.events_tx.send(snapshot.clone());

        let manager = self.clone();
        tokio::spawn(async move {
            manager.run_task(id, req, cancelled, paused, wake).await;
        });

        snapshot
    }

    /// Enqueue and wait until the task reaches a terminal state (handy for CLI).
    pub async fn download_and_wait(&self, req: DownloadRequest) -> Result<DownloadTaskSnapshot> {
        let mut rx = self.subscribe();
        let initial = self.enqueue(req).await;
        let id = initial.id.clone();

        loop {
            if let Some(snap) = self.tasks.read().await.get(&id).cloned() {
                if is_terminal(snap.status) {
                    return finish_result(snap);
                }
            }
            match rx.recv().await {
                Ok(snap) if snap.id == id && is_terminal(snap.status) => {
                    return finish_result(snap);
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => {
                    return Err(BiliError::Other("Download event stream closed".into()));
                }
            }
        }
    }

    async fn run_task(
        &self,
        task_id: String,
        req: DownloadRequest,
        cancelled: Arc<AtomicBool>,
        paused: Arc<AtomicBool>,
        wake: Arc<Notify>,
    ) {
        let _permit = match self.semaphore.clone().acquire_owned().await {
            Ok(p) => p,
            Err(_) => return,
        };

        if cancelled.load(Ordering::SeqCst) || paused.load(Ordering::SeqCst) {
            return;
        }

        let cfg = self.config.read().await.clone();
        let record_key = DownloadRepo::make_record(&req.clip.av_id, req.qn, req.clip.page);
        if cfg.use_repo && self.repo.read().await.contains(&record_key) {
            self.update_task(&task_id, |t| {
                t.status = TaskStatus::Skipped;
                t.stage_label = "已在仓库记录中，已跳过".into();
                t.progress = 1.0;
            })
            .await;
            return;
        }

        let format = req.format.unwrap_or(cfg.download_format);
        let mode = req.mode.unwrap_or(cfg.download_mode);
        let max_attempts = cfg.max_fail_retry + 1;

        let mut last_err = None;
        for attempt in 1..=max_attempts {
            if cancelled.load(Ordering::SeqCst) || paused.load(Ordering::SeqCst) {
                return;
            }
            let step_res = tokio::select! {
                res = self.execute_once(&task_id, &req, &cfg, format, mode, &cancelled, &paused) => res,
                _ = wake.notified() => {
                    if cancelled.load(Ordering::SeqCst) {
                        Err(BiliError::Cancelled)
                    } else if paused.load(Ordering::SeqCst) {
                        Err(BiliError::Paused)
                    } else {
                        Err(BiliError::Cancelled)
                    }
                }
            };
            match step_res {
                Ok((output_path, real_qn)) => {
                    if cfg.save_to_repo {
                        let done_record =
                            DownloadRepo::make_record(&req.clip.av_id, real_qn, req.clip.page);
                        let _ = self.repo.read().await.insert_and_save(&done_record);
                    }
                    if cfg.thumb_up_after_download && req.clip.av_id.starts_with("BV") {
                        let _ = self.client.like_video(&req.clip.av_id).await;
                    }
                    let out_str = output_path.to_string_lossy().to_string();
                    let file_size = tokio::fs::metadata(&output_path)
                        .await
                        .map(|m| m.len())
                        .unwrap_or(0);
                    let _ = self.history.read().await.record(
                        &req.clip.av_id,
                        req.clip.cid,
                        req.clip.page,
                        &req.clip.av_title,
                        &req.clip.title,
                        &req.clip.up_name,
                        real_qn,
                        &out_str,
                        file_size,
                    );
                    self.update_task(&task_id, |t| {
                        t.status = TaskStatus::Completed;
                        t.real_qn = real_qn;
                        t.stage_label = "已完成".into();
                        t.progress = 1.0;
                        t.speed_bytes_per_sec = 0;
                        t.output_path = Some(out_str.clone());
                        t.error = None;
                    })
                    .await;

                    if cfg.push_enabled {
                        if let Some(ref webhook) = cfg.push_webhook_url {
                            let http = self.client.http().clone();
                            let url = webhook.clone();
                            let title = format!("BilibiliDown 下载完成: {}", req.clip.av_title);
                            let msg = format!(
                                "分P: {}\n编号: {} (QN {})\n文件: {}",
                                req.clip.title, req.clip.av_id, real_qn, out_str
                            );
                            tokio::spawn(async move {
                                let _ = send_webhook(&http, &url, &title, &msg).await;
                            });
                        }
                    }
                    return;
                }
                Err(BiliError::Paused) => {
                    self.update_task(&task_id, |t| {
                        t.status = TaskStatus::Paused;
                        t.stage_label = "已暂停（保留断点）".into();
                        t.speed_bytes_per_sec = 0;
                    })
                    .await;
                    return;
                }
                Err(BiliError::Cancelled) => {
                    self.update_task(&task_id, |t| {
                        t.status = TaskStatus::Cancelled;
                        t.stage_label = "已取消".into();
                        t.speed_bytes_per_sec = 0;
                    })
                    .await;
                    return;
                }
                Err(e) => {
                    let retryable = !matches!(
                        e,
                        BiliError::Ffmpeg(_)
                            | BiliError::NoSubtitle(_)
                            | BiliError::Config(_)
                            | BiliError::UnsupportedInput(_)
                    );
                    let err_msg = e.to_string();
                    last_err = Some(err_msg.clone());
                    if retryable && attempt < max_attempts {
                        self.update_task(&task_id, |t| {
                            t.stage_label = format!("重试中 ({attempt}/{})", cfg.max_fail_retry);
                            t.error = Some(err_msg);
                            t.speed_bytes_per_sec = 0;
                        })
                        .await;
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    } else {
                        break;
                    }
                }
            }
        }

        self.update_task(&task_id, |t| {
            t.status = TaskStatus::Failed;
            t.stage_label = "下载失败".into();
            t.speed_bytes_per_sec = 0;
            t.error = last_err;
        })
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_once(
        &self,
        task_id: &str,
        req: &DownloadRequest,
        cfg: &AppConfig,
        format: DownloadFormat,
        mode: DownloadMode,
        cancelled: &Arc<AtomicBool>,
        paused: &Arc<AtomicBool>,
    ) -> Result<(PathBuf, u32)> {
        self.update_task(task_id, |t| {
            t.status = TaskStatus::Resolving;
            t.stage_label = "解析流地址".into();
        })
        .await;

        let media = resolve_media(&self.client, &req.clip, req.qn, format, mode).await?;
        let is_logged_in = self.client.has_login_cookie().await;
        let downgrade_notice = |real_qn: u32| -> Option<String> {
            if req.qn != 800 && req.qn != 801 && real_qn < req.qn {
                let reason = match (VideoQuality::requirement(req.qn), is_logged_in) {
                    (QualityRequirement::Vip, false) => "该画质需登录大会员账号，当前未登录",
                    (QualityRequirement::Vip, true) => "该画质需大会员权限，当前账号无权限或源站无此画质",
                    (QualityRequirement::Login, false) => "该画质需登录账号，当前未登录",
                    _ => "当前账号无该画质权限或该视频不支持此清晰度",
                };
                Some(format!(
                    "已自动降级：请求 {} ({}) → 实际 {} ({})（{}）",
                    VideoQuality::description(req.qn),
                    req.qn,
                    VideoQuality::description(real_qn),
                    real_qn,
                    reason
                ))
            } else {
                None
            }
        };
        let save_dir = PathBuf::from(&cfg.save_path);
        tokio::fs::create_dir_all(&save_dir).await?;

        let (final_path, real_qn) = match media {
            ResolvedMedia::Dash {
                video_urls,
                audio_urls,
                real_qn,
            } => {
                let rel = format_clip_name(&req.clip, real_qn, cfg);
                let ext = if video_urls.is_empty() {
                    cfg.suffix_for_audio_only.as_str()
                } else {
                    ".mp4"
                };
                let dst = resolve_output_path(&save_dir, &rel, ext, cfg.auto_number_when_exists);
                // Deterministic temp paths so pause/resume reuses downloaded bytes cleanly
                let temp_prefix = format!("{}-{}-p{}", req.clip.av_id, real_qn, req.clip.page);
                let video_tmp = save_dir.join(format!("{temp_prefix}_video.m4s.part"));
                let audio_tmp = save_dir.join(format!("{temp_prefix}_audio.m4s.part"));

                let notice = downgrade_notice(real_qn);
                self.update_task(task_id, |t| {
                    t.status = TaskStatus::Downloading;
                    t.stage_label = "连接视频节点".into();
                    t.real_qn = real_qn;
                    t.notice = notice;
                    t.error = None;
                })
                .await;

                match (!video_urls.is_empty(), !audio_urls.is_empty()) {
                    (true, true) => {
                        self.download_file_with_fallback(
                            task_id,
                            &video_urls,
                            &req.clip.av_id,
                            &video_tmp,
                            "下载视频流",
                            cfg,
                            cancelled,
                            paused,
                        )
                        .await?;
                        self.download_file_with_fallback(
                            task_id,
                            &audio_urls,
                            &req.clip.av_id,
                            &audio_tmp,
                            "下载音频流",
                            cfg,
                            cancelled,
                            paused,
                        )
                        .await?;

                        self.update_task(task_id, |t| {
                            t.status = TaskStatus::Muxing;
                            t.stage_label = "FFmpeg 合并音视频".into();
                            t.speed_bytes_per_sec = 0;
                        })
                        .await;

                        mux_video_audio(&cfg.ffmpeg_path, &video_tmp, &audio_tmp, &dst).await?;
                        let _ = tokio::fs::remove_file(&video_tmp).await;
                        let _ = tokio::fs::remove_file(&audio_tmp).await;
                    }
                    (true, false) => {
                        self.download_file_with_fallback(
                            task_id,
                            &video_urls,
                            &req.clip.av_id,
                            &video_tmp,
                            "下载视频流",
                            cfg,
                            cancelled,
                            paused,
                        )
                        .await?;
                        self.update_task(task_id, |t| {
                            t.status = TaskStatus::Muxing;
                            t.stage_label = "FFmpeg 封装视频".into();
                        })
                        .await;
                        remux_single(&cfg.ffmpeg_path, &video_tmp, &dst, false).await?;
                        let _ = tokio::fs::remove_file(&video_tmp).await;
                    }
                    (false, true) => {
                        self.download_file_with_fallback(
                            task_id,
                            &audio_urls,
                            &req.clip.av_id,
                            &audio_tmp,
                            "下载音频流",
                            cfg,
                            cancelled,
                            paused,
                        )
                        .await?;
                        self.update_task(task_id, |t| {
                            t.status = TaskStatus::Muxing;
                            t.stage_label = "FFmpeg 封装音频".into();
                        })
                        .await;
                        remux_single(&cfg.ffmpeg_path, &audio_tmp, &dst, true).await?;
                        let _ = tokio::fs::remove_file(&audio_tmp).await;
                    }
                    (false, false) => {
                        return Err(BiliError::Other("Empty DASH stream URLs".into()));
                    }
                }
                (dst, real_qn)
            }

            ResolvedMedia::Direct {
                urls,
                extension,
                real_qn,
            } => {
                let rel = format_clip_name(&req.clip, real_qn, cfg);
                let dst =
                    resolve_output_path(&save_dir, &rel, &extension, cfg.auto_number_when_exists);

                let notice = downgrade_notice(real_qn);
                self.update_task(task_id, |t| {
                    t.status = TaskStatus::Downloading;
                    t.real_qn = real_qn;
                    t.notice = notice;
                })
                .await;

                if urls.len() == 1 {
                    self.download_file_with_fallback(
                        task_id,
                        &urls,
                        &req.clip.av_id,
                        &dst,
                        "下载媒体文件",
                        cfg,
                        cancelled,
                        paused,
                    )
                    .await?;
                } else {
                    let mut segs = Vec::with_capacity(urls.len());
                    for (i, u) in urls.iter().enumerate() {
                        let seg_path = save_dir.join(format!(
                            "{}-{}-p{}-part{}{}",
                            req.clip.av_id,
                            real_qn,
                            req.clip.page,
                            i + 1,
                            extension
                        ));
                        self.download_file_with_fallback(
                            task_id,
                            &[u.clone()],
                            &req.clip.av_id,
                            &seg_path,
                            &format!("下载分段 {}/{}", i + 1, urls.len()),
                            cfg,
                            cancelled,
                            paused,
                        )
                        .await?;
                        segs.push(seg_path);
                    }
                    self.update_task(task_id, |t| {
                        t.status = TaskStatus::Muxing;
                        t.stage_label = "合并分段视频".into();
                    })
                    .await;
                    concat_segments(&cfg.ffmpeg_path, &segs, &dst).await?;
                    for seg in segs {
                        let _ = tokio::fs::remove_file(seg).await;
                    }
                }
                (dst, real_qn)
            }

            ResolvedMedia::Audio {
                url,
                extension,
                real_qn,
            } => {
                let rel = format_clip_name(&req.clip, real_qn, cfg);
                let dst =
                    resolve_output_path(&save_dir, &rel, &extension, cfg.auto_number_when_exists);
                let notice = downgrade_notice(real_qn);
                self.update_task(task_id, |t| {
                    t.status = TaskStatus::Downloading;
                    t.real_qn = real_qn;
                    t.notice = notice;
                })
                .await;
                self.download_file_with_fallback(
                    task_id,
                    &[url],
                    &req.clip.av_id,
                    &dst,
                    "下载音频",
                    cfg,
                    cancelled,
                    paused,
                )
                .await?;
                (dst, real_qn)
            }

            ResolvedMedia::Subtitle { url, lang } => {
                let rel = format_clip_name(&req.clip, 800, cfg);
                let ext = format!(".{lang}.srt");
                let dst = resolve_output_path(&save_dir, &rel, &ext, cfg.auto_number_when_exists);
                self.download_subtitle_to_srt(&url, &dst).await?;
                (dst, 800)
            }

            ResolvedMedia::Danmaku { url } => {
                let rel = format_clip_name(&req.clip, 801, cfg);
                let dst = resolve_output_path(&save_dir, &rel, ".ass", cfg.auto_number_when_exists);
                self.download_danmaku_to_ass(&url, &dst).await?;
                (dst, 801)
            }

            ResolvedMedia::Cover { url } => {
                let ext = guess_image_extension(&url);
                let rel = format_clip_name(&req.clip, req.qn, cfg);
                let dst = resolve_output_path(&save_dir, &rel, ext, cfg.auto_number_when_exists);
                self.update_task(task_id, |t| {
                    t.status = TaskStatus::Downloading;
                    t.stage_label = "下载图片".into();
                })
                .await;
                self.download_raw_bytes_to_file(&url, &req.clip.av_id, &dst)
                    .await?;
                (dst, req.qn)
            }
        };

        if req.qn != 800
            && req.qn != 801
            && !req.clip.av_id.starts_with("cv")
            && !req.clip.av_id.starts_with("opus")
        {
            self.download_sidecars(&req.clip, &final_path, req, cancelled)
                .await;
        }

        Ok((final_path, real_qn))
    }

    async fn download_sidecars(
        &self,
        clip: &ClipInfo,
        video_output: &Path,
        req: &DownloadRequest,
        cancelled: &Arc<AtomicBool>,
    ) {
        if cancelled.load(Ordering::SeqCst) {
            return;
        }
        if req.download_danmaku && clip.cid > 0 {
            let url = format!("https://api.bilibili.com/x/v1/dm/list.so?oid={}", clip.cid);
            let ass_path = video_output.with_extension("ass");
            let _ = self.download_danmaku_to_ass(&url, &ass_path).await;
        }
        if req.download_subtitle && clip.av_id.starts_with("BV") {
            if let Ok(ResolvedMedia::Subtitle { url, lang }) =
                crate::parsers::video::resolve_subtitle(&self.client, &clip.av_id, clip.cid).await
            {
                let stem = video_output.with_extension("");
                let srt_path = PathBuf::from(format!("{}.{lang}.srt", stem.to_string_lossy()));
                let _ = self.download_subtitle_to_srt(&url, &srt_path).await;
            }
        }
        if req.download_cover && !clip.pic_preview.is_empty() {
            let cover_path = video_output.with_extension("jpg");
            let _ = self
                .download_raw_bytes_to_file(&clip.pic_preview, &clip.av_id, &cover_path)
                .await;
        }
    }

    async fn download_subtitle_to_srt(&self, url: &str, dst: &Path) -> Result<()> {
        let json_str = self.client.get_text(url, "https://www.bilibili.com/").await?;
        let srt = subtitle_json_to_srt(&json_str)?;
        if let Some(parent) = dst.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::write(dst, srt.as_bytes()).await?;
        Ok(())
    }

    async fn download_danmaku_to_ass(&self, url: &str, dst: &Path) -> Result<()> {
        let headers = self
            .client
            .build_api_headers("https://www.bilibili.com/")
            .await;
        let resp = self.client.http().get(url).headers(headers).send().await?;
        let bytes = resp.bytes().await?;

        let xml = if bytes.starts_with(b"<?xml") || bytes.starts_with(b"<i") {
            String::from_utf8_lossy(&bytes).to_string()
        } else {
            let mut decoder = DeflateDecoder::new(&bytes[..]);
            let mut decoded = String::new();
            match decoder.read_to_string(&mut decoded) {
                Ok(_) => decoded,
                Err(_) => String::from_utf8_lossy(&bytes).to_string(),
            }
        };
        write_danmaku_ass_file(&xml, dst, 1920, 1080)?;
        Ok(())
    }

    async fn download_raw_bytes_to_file(&self, url: &str, av_id: &str, dst: &Path) -> Result<()> {
        let headers = self.client.build_media_headers(av_id).await;
        let resp = self
            .client
            .http()
            .get(url)
            .headers(headers)
            .send()
            .await?
            .error_for_status()?;
        let bytes = resp.bytes().await?;
        if let Some(parent) = dst.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::write(dst, bytes).await?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_file_with_fallback(
        &self,
        task_id: &str,
        urls: &[String],
        av_id: &str,
        dst: &Path,
        stage_label: &str,
        cfg: &AppConfig,
        cancelled: &Arc<AtomicBool>,
        paused: &Arc<AtomicBool>,
    ) -> Result<u64> {
        let mut last_err = None;
        for (idx, url) in urls.iter().enumerate() {
            let label = if idx == 0 {
                stage_label.to_string()
            } else {
                format!("{stage_label} (备用线路 {idx})")
            };

            let res = if cfg.multi_thread_count > 1 {
                self.download_file_smart(
                    task_id,
                    url,
                    av_id,
                    dst,
                    &label,
                    cfg.multi_thread_count,
                    cfg.multi_thread_min_file_size_mb * 1024 * 1024,
                    cancelled,
                    paused,
                )
                .await
            } else {
                self.download_file_single(task_id, url, av_id, dst, &label, cancelled, paused)
                    .await
            };

            match res {
                Ok(n) => return Ok(n),
                Err(BiliError::Paused) => return Err(BiliError::Paused),
                Err(BiliError::Cancelled) => return Err(BiliError::Cancelled),
                Err(e) => {
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| BiliError::Other("No stream URLs available".into())))
    }

    /// Probes total size via `Range: bytes=0-0`; uses multi-threaded segmented Range when eligible,
    /// otherwise falls back seamlessly to resumable single-stream download.
    #[allow(clippy::too_many_arguments)]
    async fn download_file_smart(
        &self,
        task_id: &str,
        url: &str,
        av_id: &str,
        dst: &Path,
        stage_label: &str,
        threads: usize,
        min_bytes_for_mt: u64,
        cancelled: &Arc<AtomicBool>,
        paused: &Arc<AtomicBool>,
    ) -> Result<u64> {
        if let Some(parent) = dst.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        // Probe total size with a 1-byte bounded range (accepted by both bilivideo & Akamai)
        self.update_task(task_id, |t| {
            t.stage_label = format!("连接{stage_label}...");
        })
        .await;
        let mut probe_headers = self.client.build_media_headers(av_id).await;
        probe_headers.insert(
            reqwest::header::RANGE,
            reqwest::header::HeaderValue::from_static("bytes=0-0"),
        );
        let probe_resp = self
            .client
            .http()
            .get(url)
            .headers(probe_headers)
            .send()
            .await?
            .error_for_status()?;

        let total_bytes = parse_content_range_total(probe_resp.headers()).unwrap_or(0);
        drop(probe_resp);

        // Already completely downloaded on disk?
        if total_bytes > 0 {
            if let Ok(meta) = tokio::fs::metadata(dst).await {
                if meta.len() == total_bytes {
                    self.update_task(task_id, |t| {
                        t.stage_label = format!("{stage_label} (复用本地缓存)");
                        t.downloaded_bytes = total_bytes;
                        t.total_bytes = total_bytes;
                        t.progress = 1.0;
                    })
                    .await;
                    return Ok(total_bytes);
                }
            }
        }

        if total_bytes == 0 || total_bytes < min_bytes_for_mt || threads <= 1 {
            return self
                .download_file_single(task_id, url, av_id, dst, stage_label, cancelled, paused)
                .await;
        }

        let threads = threads.clamp(2, 16);
        let seg_size = total_bytes.div_ceil(threads as u64);
        let shared_downloaded = Arc::new(AtomicU64::new(0));
        let mut seg_paths = Vec::with_capacity(threads);
        let mut ranges = Vec::with_capacity(threads);

        for i in 0..threads {
            let start = i as u64 * seg_size;
            if start >= total_bytes {
                break;
            }
            let end = ((i as u64 + 1) * seg_size - 1).min(total_bytes - 1);
            let seg_path = PathBuf::from(format!("{}.seg{i}.part", dst.to_string_lossy()));
            let existing = tokio::fs::metadata(&seg_path)
                .await
                .map(|m| m.len().min(end - start + 1))
                .unwrap_or(0);
            shared_downloaded.fetch_add(existing, Ordering::Relaxed);
            seg_paths.push(seg_path);
            ranges.push((start, end));
        }

        let mt_label = format!("{stage_label} ({}线程)", ranges.len());
        self.update_task(task_id, |t| {
            t.stage_label = mt_label.clone();
            t.downloaded_bytes = shared_downloaded.load(Ordering::Relaxed);
            t.total_bytes = total_bytes;
            t.progress = (t.downloaded_bytes as f64 / total_bytes as f64).min(1.0);
        })
        .await;

        // Spawn periodic progress reporter while workers download concurrently
        let reporter_done = Arc::new(AtomicBool::new(false));
        let reporter_handle = {
            let mgr = self.clone();
            let tid = task_id.to_string();
            let counter = shared_downloaded.clone();
            let done_flag = reporter_done.clone();
            tokio::spawn(async move {
                let mut prev = counter.load(Ordering::Relaxed);
                let mut tick = Instant::now();
                while !done_flag.load(Ordering::Relaxed) {
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                    let cur = counter.load(Ordering::Relaxed);
                    let elapsed = tick.elapsed().as_secs_f64().max(0.05);
                    let speed = (cur.saturating_sub(prev) as f64 / elapsed) as u64;
                    prev = cur;
                    tick = Instant::now();
                    mgr.update_task(&tid, |t| {
                        t.downloaded_bytes = cur;
                        t.total_bytes = total_bytes;
                        t.speed_bytes_per_sec = speed;
                        t.progress = (cur as f64 / total_bytes as f64).min(1.0);
                    })
                    .await;
                }
            })
        };

        let mut handles = Vec::with_capacity(ranges.len());
        for (idx, (start, end)) in ranges.into_iter().enumerate() {
            let client = self.client.clone();
            let url = url.to_string();
            let av_id = av_id.to_string();
            let seg_path = seg_paths[idx].clone();
            let counter = shared_downloaded.clone();
            let cancelled = cancelled.clone();
            let paused = paused.clone();
            handles.push(tokio::spawn(async move {
                download_segment_worker(
                    &client, &url, &av_id, &seg_path, start, end, &counter, &cancelled, &paused,
                )
                .await
            }));
        }

        let mut worker_err: Option<BiliError> = None;
        for h in handles {
            match h.await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    if worker_err.is_none() {
                        worker_err = Some(e);
                    }
                }
                Err(e) => {
                    if worker_err.is_none() {
                        worker_err = Some(BiliError::Other(format!("Segment worker panic: {e}")));
                    }
                }
            }
        }

        reporter_done.store(true, Ordering::Relaxed);
        let _ = reporter_handle.await;

        if let Some(err) = worker_err {
            if matches!(err, BiliError::Cancelled) {
                for p in &seg_paths {
                    let _ = tokio::fs::remove_file(p).await;
                }
            }
            return Err(err);
        }

        // Assemble segments sequentially into `dst` and clean up `.seg*.part`
        let mut out = tokio::fs::File::create(dst).await?;
        for seg_path in &seg_paths {
            let mut seg_file = tokio::fs::File::open(seg_path).await?;
            tokio::io::copy(&mut seg_file, &mut out).await?;
        }
        out.flush().await?;
        for seg_path in &seg_paths {
            let _ = tokio::fs::remove_file(seg_path).await;
        }

        self.update_task(task_id, |t| {
            t.downloaded_bytes = total_bytes;
            t.total_bytes = total_bytes;
            t.progress = 1.0;
        })
        .await;
        Ok(total_bytes)
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_file_single(
        &self,
        task_id: &str,
        url: &str,
        av_id: &str,
        dst: &Path,
        stage_label: &str,
        cancelled: &Arc<AtomicBool>,
        paused: &Arc<AtomicBool>,
    ) -> Result<u64> {
        if let Some(parent) = dst.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        self.update_task(task_id, |t| {
            t.stage_label = format!("连接{stage_label}...");
        })
        .await;

        let existing_len = tokio::fs::metadata(dst).await.map(|m| m.len()).unwrap_or(0);
        let mut headers = self.client.build_media_headers(av_id).await;
        let range_hdr = format!("bytes={existing_len}-");
        if let Ok(v) = reqwest::header::HeaderValue::from_str(&range_hdr) {
            headers.insert(reqwest::header::RANGE, v);
        }

        let resp = self.client.http().get(url).headers(headers).send().await?;

        // 416 Range Not Satisfiable when file is already complete
        if resp.status() == reqwest::StatusCode::RANGE_NOT_SATISFIABLE && existing_len > 0 {
            return Ok(existing_len);
        }
        // Akamai/PCDN rejects open-ended Range with 403 -> fall back to bounded 4MB chunks
        if resp.status() == reqwest::StatusCode::FORBIDDEN {
            return self
                .download_file_chunked_range(
                    task_id,
                    url,
                    av_id,
                    dst,
                    stage_label,
                    cancelled,
                    paused,
                )
                .await;
        }
        let resp = resp.error_for_status()?;

        let is_partial = resp.status() == reqwest::StatusCode::PARTIAL_CONTENT;
        let start_offset = if is_partial { existing_len } else { 0 };
        let total_bytes = parse_content_range_total(resp.headers())
            .or_else(|| resp.content_length().map(|len| len + start_offset))
            .unwrap_or(0);

        self.update_task(task_id, |t| {
            t.stage_label = stage_label.to_string();
            t.downloaded_bytes = start_offset;
            t.total_bytes = total_bytes;
            t.progress = if total_bytes > 0 {
                (start_offset as f64 / total_bytes as f64).min(1.0)
            } else {
                0.0
            };
        })
        .await;

        let mut file = if is_partial && existing_len > 0 {
            tokio::fs::OpenOptions::new().append(true).open(dst).await?
        } else {
            tokio::fs::File::create(dst).await?
        };

        let mut stream = resp.bytes_stream();
        let mut downloaded = start_offset;
        let mut last_tick = Instant::now();
        let mut bytes_since_tick: u64 = 0;

        while let Some(chunk) = stream.next().await {
            if cancelled.load(Ordering::SeqCst) {
                drop(file);
                let _ = tokio::fs::remove_file(dst).await;
                return Err(BiliError::Cancelled);
            }
            if paused.load(Ordering::SeqCst) {
                file.flush().await?;
                return Err(BiliError::Paused);
            }
            let bytes = chunk?;
            file.write_all(&bytes).await?;
            let n = bytes.len() as u64;
            downloaded += n;
            bytes_since_tick += n;

            let elapsed = last_tick.elapsed();
            if elapsed.as_millis() >= 250 {
                let speed = (bytes_since_tick as f64 / elapsed.as_secs_f64()) as u64;
                let progress = if total_bytes > 0 {
                    (downloaded as f64 / total_bytes as f64).min(1.0)
                } else {
                    0.0
                };
                self.update_task(task_id, |t| {
                    t.downloaded_bytes = downloaded;
                    t.total_bytes = total_bytes;
                    t.speed_bytes_per_sec = speed;
                    t.progress = progress;
                })
                .await;
                last_tick = Instant::now();
                bytes_since_tick = 0;
            }
        }

        file.flush().await?;
        if total_bytes > 0 && downloaded < total_bytes {
            return Err(BiliError::Other(format!(
                "Incomplete stream download: got {downloaded} of {total_bytes} bytes"
            )));
        }
        self.update_task(task_id, |t| {
            t.downloaded_bytes = downloaded;
            t.total_bytes = total_bytes.max(downloaded);
            t.progress = 1.0;
        })
        .await;
        Ok(downloaded)
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_file_chunked_range(
        &self,
        task_id: &str,
        url: &str,
        av_id: &str,
        dst: &Path,
        stage_label: &str,
        cancelled: &Arc<AtomicBool>,
        paused: &Arc<AtomicBool>,
    ) -> Result<u64> {
        const CHUNK_SIZE: u64 = 4 * 1024 * 1024;
        self.update_task(task_id, |t| {
            t.stage_label = format!("连接{stage_label}...");
        })
        .await;

        let existing_len = tokio::fs::metadata(dst).await.map(|m| m.len()).unwrap_or(0);
        let mut file = if existing_len > 0 {
            tokio::fs::OpenOptions::new().append(true).open(dst).await?
        } else {
            tokio::fs::File::create(dst).await?
        };
        let mut offset: u64 = existing_len;
        let mut total_bytes: u64 = 0;
        let mut last_tick = Instant::now();
        let mut bytes_since_tick: u64 = 0;

        self.update_task(task_id, |t| {
            t.stage_label = stage_label.to_string();
            t.downloaded_bytes = offset;
            t.total_bytes = 0;
            t.progress = 0.0;
        })
        .await;

        loop {
            if cancelled.load(Ordering::SeqCst) {
                drop(file);
                let _ = tokio::fs::remove_file(dst).await;
                return Err(BiliError::Cancelled);
            }
            if paused.load(Ordering::SeqCst) {
                file.flush().await?;
                return Err(BiliError::Paused);
            }

            let end = if total_bytes > 0 {
                (offset + CHUNK_SIZE - 1).min(total_bytes - 1)
            } else {
                offset + CHUNK_SIZE - 1
            };

            let mut headers = self.client.build_media_headers(av_id).await;
            let range_val = format!("bytes={offset}-{end}");
            if let Ok(v) = reqwest::header::HeaderValue::from_str(&range_val) {
                headers.insert(reqwest::header::RANGE, v);
            }

            let resp = self.client.http().get(url).headers(headers).send().await?;
            if resp.status() == reqwest::StatusCode::RANGE_NOT_SATISFIABLE && offset > 0 {
                break;
            }
            let resp = resp.error_for_status()?;

            if total_bytes == 0 {
                total_bytes = parse_content_range_total(resp.headers())
                    .or_else(|| resp.content_length().map(|l| l + offset))
                    .unwrap_or(0);
            }

            let mut stream = resp.bytes_stream();
            let mut chunk_written: u64 = 0;
            while let Some(part) = stream.next().await {
                if cancelled.load(Ordering::SeqCst) {
                    drop(file);
                    let _ = tokio::fs::remove_file(dst).await;
                    return Err(BiliError::Cancelled);
                }
                if paused.load(Ordering::SeqCst) {
                    file.flush().await?;
                    return Err(BiliError::Paused);
                }
                let bytes = part?;
                file.write_all(&bytes).await?;
                let n = bytes.len() as u64;
                offset += n;
                chunk_written += n;
                bytes_since_tick += n;

                let elapsed = last_tick.elapsed();
                if elapsed.as_millis() >= 250 {
                    let speed = (bytes_since_tick as f64 / elapsed.as_secs_f64()) as u64;
                    let progress = if total_bytes > 0 {
                        (offset as f64 / total_bytes as f64).min(1.0)
                    } else {
                        0.0
                    };
                    self.update_task(task_id, |t| {
                        t.downloaded_bytes = offset;
                        t.total_bytes = total_bytes;
                        t.speed_bytes_per_sec = speed;
                        t.progress = progress;
                    })
                    .await;
                    last_tick = Instant::now();
                    bytes_since_tick = 0;
                }
            }

            if chunk_written == 0 || (total_bytes > 0 && offset >= total_bytes) {
                break;
            }
        }

        file.flush().await?;
        if total_bytes > 0 && offset < total_bytes {
            return Err(BiliError::Other(format!(
                "Incomplete chunked download: got {offset} of {total_bytes} bytes"
            )));
        }
        self.update_task(task_id, |t| {
            t.downloaded_bytes = offset;
            t.total_bytes = total_bytes.max(offset);
            t.progress = 1.0;
        })
        .await;
        Ok(offset)
    }

    async fn update_task<F>(&self, task_id: &str, f: F)
    where
        F: FnOnce(&mut DownloadTaskSnapshot),
    {
        let updated = {
            let mut guard = self.tasks.write().await;
            if let Some(t) = guard.get_mut(task_id) {
                f(t);
                Some(t.clone())
            } else {
                None
            }
        };
        if let Some(snap) = updated {
            let _ = self.events_tx.send(snap);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn download_segment_worker(
    client: &BiliClient,
    url: &str,
    av_id: &str,
    seg_path: &Path,
    seg_start: u64,
    seg_end: u64,
    shared_downloaded: &Arc<AtomicU64>,
    cancelled: &Arc<AtomicBool>,
    paused: &Arc<AtomicBool>,
) -> Result<()> {
    const SUB_CHUNK: u64 = 4 * 1024 * 1024; // 4 MiB sub-chunks for Akamai compatibility
    let expected_len = seg_end - seg_start + 1;
    let existing = tokio::fs::metadata(seg_path).await.map(|m| m.len()).unwrap_or(0);
    if existing >= expected_len {
        return Ok(());
    }

    let mut file = if existing > 0 {
        tokio::fs::OpenOptions::new().append(true).open(seg_path).await?
    } else {
        tokio::fs::File::create(seg_path).await?
    };

    let mut cursor = seg_start + existing;
    while cursor <= seg_end {
        if cancelled.load(Ordering::SeqCst) {
            return Err(BiliError::Cancelled);
        }
        if paused.load(Ordering::SeqCst) {
            file.flush().await?;
            return Err(BiliError::Paused);
        }

        let sub_end = (cursor + SUB_CHUNK - 1).min(seg_end);
        let mut headers = client.build_media_headers(av_id).await;
        let range_val = format!("bytes={cursor}-{sub_end}");
        if let Ok(v) = reqwest::header::HeaderValue::from_str(&range_val) {
            headers.insert(reqwest::header::RANGE, v);
        }

        let resp = client
            .http()
            .get(url)
            .headers(headers)
            .send()
            .await?
            .error_for_status()?;
        let mut stream = resp.bytes_stream();
        while let Some(part) = stream.next().await {
            if cancelled.load(Ordering::SeqCst) {
                return Err(BiliError::Cancelled);
            }
            if paused.load(Ordering::SeqCst) {
                file.flush().await?;
                return Err(BiliError::Paused);
            }
            let bytes = part?;
            file.write_all(&bytes).await?;
            let n = bytes.len() as u64;
            cursor += n;
            shared_downloaded.fetch_add(n, Ordering::Relaxed);
        }
    }
    file.flush().await?;
    Ok(())
}

fn guess_image_extension(url: &str) -> &'static str {
    let lower = url.to_lowercase();
    if lower.contains(".png") {
        ".png"
    } else if lower.contains(".webp") {
        ".webp"
    } else if lower.contains(".gif") {
        ".gif"
    } else {
        ".jpg"
    }
}

fn parse_content_range_total(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    let val = headers.get(reqwest::header::CONTENT_RANGE)?.to_str().ok()?;
    let total_str = val.rsplit('/').next()?;
    total_str.trim().parse::<u64>().ok()
}

fn is_terminal(status: TaskStatus) -> bool {
    matches!(
        status,
        TaskStatus::Completed
            | TaskStatus::Skipped
            | TaskStatus::Cancelled
            | TaskStatus::Failed
            | TaskStatus::Paused
    )
}

fn finish_result(snap: DownloadTaskSnapshot) -> Result<DownloadTaskSnapshot> {
    match snap.status {
        TaskStatus::Completed | TaskStatus::Skipped => Ok(snap),
        TaskStatus::Paused => Err(BiliError::Paused),
        TaskStatus::Cancelled => Err(BiliError::Cancelled),
        TaskStatus::Failed => Err(BiliError::Other(
            snap.error.unwrap_or_else(|| "Download failed".into()),
        )),
        _ => Ok(snap),
    }
}
