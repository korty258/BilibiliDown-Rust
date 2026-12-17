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
use std::future::Future;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::sync::{broadcast, Notify, RwLock};
use uuid::Uuid;

struct DynamicConcurrency {
    limit: AtomicUsize,
    active: AtomicUsize,
    notify: Notify,
}

struct ConcurrencyPermit {
    limiter: Arc<DynamicConcurrency>,
}

impl Drop for ConcurrencyPermit {
    fn drop(&mut self) {
        self.limiter.active.fetch_sub(1, Ordering::AcqRel);
        self.limiter.notify.notify_waiters();
    }
}

impl DynamicConcurrency {
    fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit: AtomicUsize::new(limit.max(1)),
            active: AtomicUsize::new(0),
            notify: Notify::new(),
        })
    }

    fn set_limit(&self, new_limit: usize) {
        self.limit.store(new_limit.max(1), Ordering::Release);
        self.notify.notify_waiters();
    }

    async fn acquire(self: &Arc<Self>) -> ConcurrencyPermit {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let limit = self.limit.load(Ordering::Acquire);
            let mut acquired = false;
            let mut cur = self.active.load(Ordering::Acquire);
            while cur < limit {
                match self.active.compare_exchange_weak(
                    cur,
                    cur + 1,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        acquired = true;
                        break;
                    }
                    Err(actual) => cur = actual,
                }
            }
            if acquired {
                return ConcurrencyPermit {
                    limiter: self.clone(),
                };
            }
            notified.await;
        }
    }
}

#[derive(Clone)]
pub struct TaskSignal {
    cancelled: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    wake: Arc<Notify>,
}

impl TaskSignal {
    pub fn new() -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
            paused: Arc::new(AtomicBool::new(false)),
            wake: Arc::new(Notify::new()),
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.wake.notify_waiters();
    }

    pub fn pause(&self) {
        self.paused.store(true, Ordering::SeqCst);
        self.wake.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    fn same_instance(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.cancelled, &other.cancelled)
    }

    fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(BiliError::Cancelled)
        } else if self.is_paused() {
            Err(BiliError::Paused)
        } else {
            Ok(())
        }
    }

    async fn race<T, F: Future<Output = T>>(&self, fut: F) -> Result<T> {
        tokio::pin!(fut);
        loop {
            self.check()?;
            let notified = self.wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            self.check()?;
            tokio::select! {
                biased;
                _ = notified => {
                    self.check()?;
                }
                val = &mut fut => return Ok(val),
            }
        }
    }
}

impl Default for TaskSignal {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone)]
struct WorkerStop {
    signal: TaskSignal,
    peer_failed: Arc<AtomicBool>,
    peer_wake: Arc<Notify>,
}

impl WorkerStop {
    fn new(signal: TaskSignal) -> Self {
        Self {
            signal,
            peer_failed: Arc::new(AtomicBool::new(false)),
            peer_wake: Arc::new(Notify::new()),
        }
    }

    fn abort_peers(&self) {
        self.peer_failed.store(true, Ordering::SeqCst);
        self.peer_wake.notify_waiters();
    }

    fn check(&self) -> Result<()> {
        self.signal.check()?;
        if self.peer_failed.load(Ordering::SeqCst) {
            return Err(BiliError::Other(
                "Aborted because another segment failed".into(),
            ));
        }
        Ok(())
    }

    async fn race<T, F: Future<Output = T>>(&self, fut: F) -> Result<T> {
        tokio::pin!(fut);
        loop {
            self.check()?;
            let sig_notified = self.signal.wake.notified();
            let peer_notified = self.peer_wake.notified();
            tokio::pin!(sig_notified);
            tokio::pin!(peer_notified);
            sig_notified.as_mut().enable();
            peer_notified.as_mut().enable();
            self.check()?;
            tokio::select! {
                biased;
                _ = sig_notified => {
                    self.check()?;
                }
                _ = peer_notified => {
                    self.check()?;
                }
                val = &mut fut => return Ok(val),
            }
        }
    }
}

/// Async concurrent download queue with multi-thread Range acceleration, true resume,
/// pause/resume/retry, progress broadcast, FFmpeg muxing, repo dedup, and webhook push.
#[derive(Clone)]
pub struct DownloadManager {
    client: BiliClient,
    config: Arc<RwLock<AppConfig>>,
    repo: Arc<RwLock<DownloadRepo>>,
    history: Arc<RwLock<DownloadHistory>>,
    limiter: Arc<DynamicConcurrency>,
    tasks: Arc<RwLock<HashMap<String, DownloadTaskSnapshot>>>,
    task_order: Arc<RwLock<Vec<String>>>,
    requests: Arc<RwLock<HashMap<String, DownloadRequest>>>,
    controls: Arc<RwLock<HashMap<String, TaskSignal>>>,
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
            limiter: DynamicConcurrency::new(max_concurrent),
            tasks: Arc::new(RwLock::new(HashMap::new())),
            task_order: Arc::new(RwLock::new(Vec::new())),
            requests: Arc::new(RwLock::new(HashMap::new())),
            controls: Arc::new(RwLock::new(HashMap::new())),
            events_tx,
        }
    }

    pub fn set_max_concurrent(&self, max_concurrent: usize) {
        self.limiter.set_limit(max_concurrent);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<DownloadTaskSnapshot> {
        self.events_tx.subscribe()
    }

    pub async fn list_tasks(&self) -> Vec<DownloadTaskSnapshot> {
        let order = self.task_order.read().await;
        let tasks = self.tasks.read().await;
        order
            .iter()
            .filter_map(|id| tasks.get(id).cloned())
            .collect()
    }

    pub async fn pause_task(&self, task_id: &str) -> bool {
        let pausable = self
            .tasks
            .read()
            .await
            .get(task_id)
            .map(|t| {
                matches!(
                    t.status,
                    TaskStatus::Queued | TaskStatus::Resolving | TaskStatus::Downloading
                )
            })
            .unwrap_or(false);
        if !pausable {
            return false;
        }
        if let Some(signal) = self.controls.read().await.get(task_id).cloned() {
            signal.pause();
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
        let cancellable = self
            .tasks
            .read()
            .await
            .get(task_id)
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
        if !cancellable {
            return false;
        }
        if let Some(signal) = self.controls.read().await.get(task_id).cloned() {
            signal.cancel();
            self.update_task(task_id, |t| {
                if matches!(
                    t.status,
                    TaskStatus::Queued
                        | TaskStatus::Resolving
                        | TaskStatus::Downloading
                        | TaskStatus::Muxing
                        | TaskStatus::Paused
                ) {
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
        let prev_status = match self.tasks.read().await.get(task_id) {
            Some(t)
                if matches!(
                    t.status,
                    TaskStatus::Paused | TaskStatus::Failed | TaskStatus::Cancelled
                ) =>
            {
                t.status
            }
            _ => return false,
        };
        let Some(req) = self.requests.read().await.get(task_id).cloned() else {
            return false;
        };

        let signal = TaskSignal::new();
        self.controls
            .write()
            .await
            .insert(task_id.to_string(), signal.clone());

        let is_resume = prev_status == TaskStatus::Paused;
        self.update_task(task_id, |t| {
            t.status = TaskStatus::Queued;
            t.stage_label = if is_resume {
                "等待继续下载".into()
            } else {
                "等待重新开始".into()
            };
            t.error = None;
            t.speed_bytes_per_sec = 0;
            if !is_resume {
                t.downloaded_bytes = 0;
                t.total_bytes = 0;
                t.progress = 0.0;
            }
        })
        .await;

        let manager = self.clone();
        let id = task_id.to_string();
        tokio::spawn(async move {
            manager.run_task(id, req, signal).await;
        });
        true
    }

    /// Pause all currently queued/resolving/downloading tasks. Returns the number of paused tasks.
    pub async fn pause_all_tasks(&self) -> usize {
        let ids: Vec<String> = {
            let order = self.task_order.read().await;
            let tasks = self.tasks.read().await;
            order
                .iter()
                .filter(|id| {
                    tasks
                        .get(*id)
                        .map(|t| {
                            matches!(
                                t.status,
                                TaskStatus::Queued
                                    | TaskStatus::Resolving
                                    | TaskStatus::Downloading
                            )
                        })
                        .unwrap_or(false)
                })
                .cloned()
                .collect()
        };
        let mut count = 0;
        for id in ids {
            if self.pause_task(&id).await {
                count += 1;
            }
        }
        count
    }

    /// Cancel all currently active or paused tasks. Returns the number of cancelled tasks.
    pub async fn cancel_all_tasks(&self) -> usize {
        let ids: Vec<String> = {
            let order = self.task_order.read().await;
            let tasks = self.tasks.read().await;
            order
                .iter()
                .filter(|id| {
                    tasks
                        .get(*id)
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
                        .unwrap_or(false)
                })
                .cloned()
                .collect()
        };
        let mut count = 0;
        for id in ids {
            if self.cancel_task(&id).await {
                count += 1;
            }
        }
        count
    }

    /// Resume all paused tasks and restart all failed/cancelled tasks. Returns the number of affected tasks.
    pub async fn resume_or_retry_all_tasks(&self) -> usize {
        let ids: Vec<String> = {
            let order = self.task_order.read().await;
            let tasks = self.tasks.read().await;
            order
                .iter()
                .filter(|id| {
                    tasks
                        .get(*id)
                        .map(|t| {
                            matches!(
                                t.status,
                                TaskStatus::Paused | TaskStatus::Failed | TaskStatus::Cancelled
                            )
                        })
                        .unwrap_or(false)
                })
                .cloned()
                .collect()
        };
        let mut count = 0;
        for id in ids {
            if self.resume_or_retry_task(&id).await {
                count += 1;
            }
        }
        count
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

        let resolved_mode = match req.mode {
            Some(m) => m,
            None => self.config.read().await.download_mode,
        };
        let snapshot = DownloadTaskSnapshot {
            id: id.clone(),
            av_id: req.clip.av_id.clone(),
            cid: req.clip.cid,
            page: req.clip.page,
            title: display_title,
            requested_qn: req.qn,
            real_qn: req.qn,
            mode: resolved_mode,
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

        let signal = TaskSignal::new();
        self.tasks
            .write()
            .await
            .insert(id.clone(), snapshot.clone());
        self.task_order.write().await.push(id.clone());
        self.requests.write().await.insert(id.clone(), req.clone());
        self.controls
            .write()
            .await
            .insert(id.clone(), signal.clone());
        let _ = self.events_tx.send(snapshot.clone());

        let manager = self.clone();
        tokio::spawn(async move {
            manager.run_task(id, req, signal).await;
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

    /// Low-level direct URL download helper (writes to `<dst>.part` then atomically renames to `dst`).
    /// Primarily used internally and by integration tests to verify multi-thread Range, fallback, and cancellation.
    pub async fn download_direct_urls(
        &self,
        urls: &[String],
        av_id: &str,
        dst: &Path,
        signal: &TaskSignal,
    ) -> Result<u64> {
        let cfg = self.config.read().await.clone();
        let part_dst = part_path_for(dst);
        let n = self
            .download_file_with_fallback("", urls, av_id, &part_dst, "下载媒体", &cfg, signal)
            .await?;
        tokio::fs::rename(&part_dst, dst).await?;
        Ok(n)
    }

    async fn run_task(&self, task_id: String, req: DownloadRequest, signal: TaskSignal) {
        let _permit = match signal.race(self.limiter.acquire()).await {
            Ok(p) => p,
            Err(BiliError::Paused) => {
                self.update_task_if_active(&task_id, &signal, |t| {
                    t.status = TaskStatus::Paused;
                    t.stage_label = "已暂停（保留断点）".into();
                    t.speed_bytes_per_sec = 0;
                })
                .await;
                return;
            }
            Err(_) => {
                self.update_task_if_active(&task_id, &signal, |t| {
                    t.status = TaskStatus::Cancelled;
                    t.stage_label = "已取消".into();
                    t.speed_bytes_per_sec = 0;
                })
                .await;
                return;
            }
        };

        if signal.is_cancelled() || signal.is_paused() {
            return;
        }

        let cfg = self.config.read().await.clone();
        let mode = req.mode.unwrap_or(cfg.download_mode);
        let record_key = DownloadRepo::make_record(&req.clip.av_id, req.qn, req.clip.page);
        if cfg.use_repo && self.repo.read().await.contains(&record_key) {
            if let Some(existing_path) = self
                .find_existing_downloaded_file(&req.clip, req.qn, mode, &cfg)
                .await
            {
                self.update_task_if_active(&task_id, &signal, |t| {
                    t.status = TaskStatus::Skipped;
                    t.stage_label = "本地文件已存在，已跳过".into();
                    t.output_path = Some(existing_path);
                    t.progress = 1.0;
                })
                .await;
                return;
            }
            // Local file was deleted (or only a different stream mode exists): prune stale repo entry
            // if no matching recorded file still exists on disk, then proceed to re-download.
            let any_file_still_exists = self
                .history
                .read()
                .await
                .find_matching(
                    &req.clip.av_id,
                    req.clip.page,
                    req.qn,
                    cfg.repo_definition_strict_mode,
                )
                .iter()
                .any(|e| Path::new(&e.output_path).is_file());
            if !any_file_still_exists {
                let _ = self.repo.read().await.remove_record(&record_key);
            }
        }

        // Video-only / audio-only require separated DASH streams rather than progressive FLV/MP4
        let format = if mode != DownloadMode::All {
            DownloadFormat::Dash
        } else {
            req.format.unwrap_or(cfg.download_format)
        };
        let max_attempts = cfg.max_fail_retry + 1;

        let mut last_err = None;
        for attempt in 1..=max_attempts {
            if signal.is_cancelled() || signal.is_paused() {
                return;
            }
            let step_res = self
                .execute_once(&task_id, &req, &cfg, format, mode, &signal)
                .await;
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
                    self.update_task_if_active(&task_id, &signal, |t| {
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
                            let http = self.client.http();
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
                    self.update_task_if_active(&task_id, &signal, |t| {
                        t.status = TaskStatus::Paused;
                        t.stage_label = "已暂停（保留断点）".into();
                        t.speed_bytes_per_sec = 0;
                    })
                    .await;
                    return;
                }
                Err(BiliError::Cancelled) => {
                    self.update_task_if_active(&task_id, &signal, |t| {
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
                        self.update_task_if_active(&task_id, &signal, |t| {
                            t.stage_label = format!("重试中 ({attempt}/{})", cfg.max_fail_retry);
                            t.error = Some(err_msg);
                            t.speed_bytes_per_sec = 0;
                        })
                        .await;
                        if let Err(sig_err) = signal
                            .race(tokio::time::sleep(Duration::from_secs(1)))
                            .await
                        {
                            match sig_err {
                                BiliError::Paused => {
                                    self.update_task_if_active(&task_id, &signal, |t| {
                                        t.status = TaskStatus::Paused;
                                        t.stage_label = "已暂停（保留断点）".into();
                                        t.speed_bytes_per_sec = 0;
                                    })
                                    .await;
                                }
                                _ => {
                                    self.update_task_if_active(&task_id, &signal, |t| {
                                        t.status = TaskStatus::Cancelled;
                                        t.stage_label = "已取消".into();
                                        t.speed_bytes_per_sec = 0;
                                    })
                                    .await;
                                }
                            }
                            return;
                        }
                    } else {
                        break;
                    }
                }
            }
        }

        self.update_task_if_active(&task_id, &signal, |t| {
            t.status = TaskStatus::Failed;
            t.stage_label = "下载失败".into();
            t.speed_bytes_per_sec = 0;
            t.error = last_err;
        })
        .await;
    }

    async fn execute_once(
        &self,
        task_id: &str,
        req: &DownloadRequest,
        cfg: &AppConfig,
        format: DownloadFormat,
        mode: DownloadMode,
        signal: &TaskSignal,
    ) -> Result<(PathBuf, u32)> {
        self.update_task_if_active(task_id, signal, |t| {
            t.status = TaskStatus::Resolving;
            t.stage_label = "解析流地址".into();
        })
        .await;

        let media = signal
            .race(resolve_media(&self.client, &req.clip, req.qn, format, mode))
            .await??;
        let is_logged_in = self.client.has_login_cookie().await;
        let downgrade_notice = |real_qn: u32| -> Option<String> {
            if mode != DownloadMode::AudioOnly && req.qn != 800 && req.qn != 801 && real_qn < req.qn
            {
                let reason = match (VideoQuality::requirement(req.qn), is_logged_in) {
                    (QualityRequirement::Vip, false) => "该画质需登录大会员账号，当前未登录",
                    (QualityRequirement::Vip, true) => {
                        "该画质需大会员权限，当前账号无权限或源站无此画质"
                    }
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
                // Include cid so different pages/videos never collide on temp `.part` files
                let temp_prefix = format!(
                    "{}-{}-{}-p{}",
                    req.clip.av_id, req.clip.cid, real_qn, req.clip.page
                );
                let video_tmp = save_dir.join(format!("{temp_prefix}_video.m4s.part"));
                let audio_tmp = save_dir.join(format!("{temp_prefix}_audio.m4s.part"));

                let notice = downgrade_notice(real_qn);
                signal.check()?;
                self.update_task_if_active(task_id, signal, |t| {
                    t.status = TaskStatus::Downloading;
                    t.stage_label = "连接视频节点".into();
                    t.real_qn = real_qn;
                    t.notice = notice;
                    t.error = None;
                })
                .await;

                match (!video_urls.is_empty(), !audio_urls.is_empty()) {
                    (true, true) => {
                        if let Err(e) = self
                            .download_file_with_fallback(
                                task_id,
                                &video_urls,
                                &req.clip.av_id,
                                &video_tmp,
                                "下载视频流",
                                cfg,
                                signal,
                            )
                            .await
                        {
                            if matches!(e, BiliError::Cancelled) {
                                let _ = tokio::fs::remove_file(&video_tmp).await;
                                let _ = tokio::fs::remove_file(&audio_tmp).await;
                            }
                            return Err(e);
                        }
                        if let Err(e) = self
                            .download_file_with_fallback(
                                task_id,
                                &audio_urls,
                                &req.clip.av_id,
                                &audio_tmp,
                                "下载音频流",
                                cfg,
                                signal,
                            )
                            .await
                        {
                            if matches!(e, BiliError::Cancelled) {
                                let _ = tokio::fs::remove_file(&video_tmp).await;
                                let _ = tokio::fs::remove_file(&audio_tmp).await;
                            }
                            return Err(e);
                        }

                        signal.check()?;
                        self.update_task_if_active(task_id, signal, |t| {
                            t.status = TaskStatus::Muxing;
                            t.stage_label = "FFmpeg 合并音视频".into();
                            t.speed_bytes_per_sec = 0;
                        })
                        .await;

                        signal
                            .race(mux_video_audio(
                                &cfg.ffmpeg_path,
                                &video_tmp,
                                &audio_tmp,
                                &dst,
                            ))
                            .await??;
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
                            signal,
                        )
                        .await?;
                        signal.check()?;
                        self.update_task_if_active(task_id, signal, |t| {
                            t.status = TaskStatus::Muxing;
                            t.stage_label = "FFmpeg 封装视频".into();
                        })
                        .await;
                        signal
                            .race(remux_single(&cfg.ffmpeg_path, &video_tmp, &dst, false))
                            .await??;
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
                            signal,
                        )
                        .await?;
                        signal.check()?;
                        self.update_task_if_active(task_id, signal, |t| {
                            t.status = TaskStatus::Muxing;
                            t.stage_label = "FFmpeg 封装音频".into();
                        })
                        .await;
                        signal
                            .race(remux_single(&cfg.ffmpeg_path, &audio_tmp, &dst, true))
                            .await??;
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
                signal.check()?;
                self.update_task_if_active(task_id, signal, |t| {
                    t.status = TaskStatus::Downloading;
                    t.real_qn = real_qn;
                    t.notice = notice;
                })
                .await;

                if urls.len() == 1 {
                    let part_dst = part_path_for(&dst);
                    self.download_file_with_fallback(
                        task_id,
                        &urls,
                        &req.clip.av_id,
                        &part_dst,
                        "下载媒体文件",
                        cfg,
                        signal,
                    )
                    .await?;
                    tokio::fs::rename(&part_dst, &dst).await?;
                } else {
                    let mut segs = Vec::with_capacity(urls.len());
                    for (i, u) in urls.iter().enumerate() {
                        let seg_path = save_dir.join(format!(
                            "{}-{}-{}-p{}-part{}{}.part",
                            req.clip.av_id,
                            req.clip.cid,
                            real_qn,
                            req.clip.page,
                            i + 1,
                            extension
                        ));
                        if let Err(e) = self
                            .download_file_with_fallback(
                                task_id,
                                std::slice::from_ref(u),
                                &req.clip.av_id,
                                &seg_path,
                                &format!("下载分段 {}/{}", i + 1, urls.len()),
                                cfg,
                                signal,
                            )
                            .await
                        {
                            if matches!(e, BiliError::Cancelled) {
                                for s in &segs {
                                    let _ = tokio::fs::remove_file(s).await;
                                }
                                let _ = tokio::fs::remove_file(&seg_path).await;
                            }
                            return Err(e);
                        }
                        segs.push(seg_path);
                    }
                    signal.check()?;
                    self.update_task_if_active(task_id, signal, |t| {
                        t.status = TaskStatus::Muxing;
                        t.stage_label = "合并分段视频".into();
                    })
                    .await;
                    signal
                        .race(concat_segments(&cfg.ffmpeg_path, &segs, &dst))
                        .await??;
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
                signal.check()?;
                self.update_task_if_active(task_id, signal, |t| {
                    t.status = TaskStatus::Downloading;
                    t.real_qn = real_qn;
                    t.notice = notice;
                })
                .await;
                let part_dst = part_path_for(&dst);
                self.download_file_with_fallback(
                    task_id,
                    &[url],
                    &req.clip.av_id,
                    &part_dst,
                    "下载音频",
                    cfg,
                    signal,
                )
                .await?;
                tokio::fs::rename(&part_dst, &dst).await?;
                (dst, real_qn)
            }

            ResolvedMedia::Subtitle { url, lang } => {
                let rel = format_clip_name(&req.clip, 800, cfg);
                let ext = format!(".{lang}.srt");
                let dst = resolve_output_path(&save_dir, &rel, &ext, cfg.auto_number_when_exists);
                signal
                    .race(self.download_subtitle_to_srt(&url, &dst))
                    .await??;
                (dst, 800)
            }

            ResolvedMedia::Danmaku { url } => {
                let rel = format_clip_name(&req.clip, 801, cfg);
                let dst = resolve_output_path(&save_dir, &rel, ".ass", cfg.auto_number_when_exists);
                signal
                    .race(self.download_danmaku_to_ass(&url, &dst))
                    .await??;
                (dst, 801)
            }

            ResolvedMedia::Cover { url } => {
                let ext = guess_image_extension(&url);
                let rel = format_clip_name(&req.clip, req.qn, cfg);
                let dst = resolve_output_path(&save_dir, &rel, ext, cfg.auto_number_when_exists);
                signal.check()?;
                self.update_task_if_active(task_id, signal, |t| {
                    t.status = TaskStatus::Downloading;
                    t.stage_label = "下载图片".into();
                })
                .await;
                signal
                    .race(self.download_raw_bytes_to_file(&url, &req.clip.av_id, &dst))
                    .await??;
                (dst, req.qn)
            }
        };

        if req.qn != 800
            && req.qn != 801
            && !req.clip.av_id.starts_with("cv")
            && !req.clip.av_id.starts_with("opus")
        {
            self.download_sidecars(&req.clip, &final_path, req, signal)
                .await;
        }

        Ok((final_path, real_qn))
    }

    async fn download_sidecars(
        &self,
        clip: &ClipInfo,
        video_output: &Path,
        req: &DownloadRequest,
        signal: &TaskSignal,
    ) {
        if signal.is_cancelled() || signal.is_paused() {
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
        let json_str = self
            .client
            .get_text(url, "https://www.bilibili.com/")
            .await?;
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
        let resp = self
            .client
            .http()
            .get(url)
            .headers(headers)
            .send()
            .await?
            .error_for_status()?;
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
        signal: &TaskSignal,
    ) -> Result<u64> {
        let mut last_err = None;
        for (idx, url) in urls.iter().enumerate() {
            signal.check()?;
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
                    signal,
                )
                .await
            } else {
                self.download_file_single(task_id, url, av_id, dst, &label, signal)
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
        signal: &TaskSignal,
    ) -> Result<u64> {
        if let Some(parent) = dst.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        // Probe total size with a 1-byte bounded range (accepted by both bilivideo & Akamai)
        self.update_progress_if_running(task_id, signal, |t| {
            t.stage_label = format!("连接{stage_label}...");
        })
        .await;
        let mut probe_headers = self.client.build_media_headers(av_id).await;
        probe_headers.insert(
            reqwest::header::RANGE,
            reqwest::header::HeaderValue::from_static("bytes=0-0"),
        );
        let probe_resp = signal
            .race(self.client.http().get(url).headers(probe_headers).send())
            .await??
            .error_for_status()?;

        let supports_range = probe_resp.status() == reqwest::StatusCode::PARTIAL_CONTENT;
        let total_bytes = if supports_range {
            match parse_content_range_bounds(probe_resp.headers()) {
                Some((0, _, total)) => total,
                _ => 0,
            }
        } else {
            0
        };
        drop(probe_resp);

        // Already completely downloaded on disk?
        if total_bytes > 0 {
            if let Ok(meta) = tokio::fs::metadata(dst).await {
                if meta.len() == total_bytes {
                    self.update_progress_if_running(task_id, signal, |t| {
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

        if !supports_range || total_bytes == 0 || total_bytes < min_bytes_for_mt || threads <= 1 {
            return self
                .download_file_single(task_id, url, av_id, dst, stage_label, signal)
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
        self.update_progress_if_running(task_id, signal, |t| {
            t.stage_label = mt_label.clone();
            t.downloaded_bytes = shared_downloaded.load(Ordering::Relaxed);
            t.total_bytes = total_bytes;
            t.progress = (t.downloaded_bytes as f64 / total_bytes as f64).min(1.0);
        })
        .await;

        // Spawn periodic progress reporter while workers download concurrently
        let reporter_done = Arc::new(AtomicBool::new(false));
        let reporter_wake = Arc::new(Notify::new());
        let reporter_handle = {
            let mgr = self.clone();
            let tid = task_id.to_string();
            let counter = shared_downloaded.clone();
            let done_flag = reporter_done.clone();
            let wake_flag = reporter_wake.clone();
            let sig = signal.clone();
            tokio::spawn(async move {
                let mut prev = counter.load(Ordering::Relaxed);
                let mut tick = Instant::now();
                while !done_flag.load(Ordering::Relaxed) && !sig.is_paused() && !sig.is_cancelled()
                {
                    tokio::select! {
                        biased;
                        _ = wake_flag.notified() => break,
                        _ = sig.wake.notified() => break,
                        _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                    }
                    if done_flag.load(Ordering::Relaxed) || sig.is_paused() || sig.is_cancelled() {
                        break;
                    }
                    let cur = counter.load(Ordering::Relaxed);
                    let elapsed = tick.elapsed().as_secs_f64().max(0.05);
                    let speed = (cur.saturating_sub(prev) as f64 / elapsed) as u64;
                    prev = cur;
                    tick = Instant::now();
                    mgr.update_progress_if_running(&tid, &sig, |t| {
                        t.downloaded_bytes = cur;
                        t.total_bytes = total_bytes;
                        t.speed_bytes_per_sec = speed;
                        t.progress = (cur as f64 / total_bytes as f64).min(1.0);
                    })
                    .await;
                }
            })
        };

        let stop = WorkerStop::new(signal.clone());
        let mut handles = Vec::with_capacity(ranges.len());
        for (idx, (start, end)) in ranges.into_iter().enumerate() {
            let client = self.client.clone();
            let url = url.to_string();
            let av_id = av_id.to_string();
            let seg_path = seg_paths[idx].clone();
            let counter = shared_downloaded.clone();
            let worker_stop = stop.clone();
            handles.push(tokio::spawn(async move {
                let res = download_segment_worker(
                    &client,
                    &url,
                    &av_id,
                    &seg_path,
                    start,
                    end,
                    &counter,
                    &worker_stop,
                )
                .await;
                if res.is_err() {
                    worker_stop.abort_peers();
                }
                res
            }));
        }

        // Always await every worker handle before cleaning up temp files so no Windows file handles remain open.
        let mut worker_err: Option<BiliError> = None;
        for h in handles {
            match h.await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    if matches!(e, BiliError::Cancelled | BiliError::Paused) || worker_err.is_none()
                    {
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
        reporter_wake.notify_waiters();
        let _ = reporter_handle.await;

        if signal.is_cancelled() {
            for p in &seg_paths {
                let _ = tokio::fs::remove_file(p).await;
            }
            return Err(BiliError::Cancelled);
        }
        if signal.is_paused() {
            return Err(BiliError::Paused);
        }
        if let Some(err) = worker_err {
            return Err(err);
        }

        // Assemble segments sequentially into a temporary file, then atomically rename into `dst`.
        let assemble_tmp = PathBuf::from(format!("{}.assemble.part", dst.to_string_lossy()));
        let mut out = tokio::fs::File::create(&assemble_tmp).await?;
        for seg_path in &seg_paths {
            let mut seg_file = tokio::fs::File::open(seg_path).await?;
            tokio::io::copy(&mut seg_file, &mut out).await?;
        }
        out.flush().await?;
        drop(out);
        tokio::fs::rename(&assemble_tmp, dst).await?;
        for seg_path in &seg_paths {
            let _ = tokio::fs::remove_file(seg_path).await;
        }

        self.update_progress_if_running(task_id, signal, |t| {
            t.downloaded_bytes = total_bytes;
            t.total_bytes = total_bytes;
            t.progress = 1.0;
        })
        .await;
        Ok(total_bytes)
    }

    async fn download_file_single(
        &self,
        task_id: &str,
        url: &str,
        av_id: &str,
        dst: &Path,
        stage_label: &str,
        signal: &TaskSignal,
    ) -> Result<u64> {
        if let Some(parent) = dst.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        self.update_progress_if_running(task_id, signal, |t| {
            t.stage_label = format!("连接{stage_label}...");
        })
        .await;

        let existing_len = tokio::fs::metadata(dst).await.map(|m| m.len()).unwrap_or(0);
        let mut headers = self.client.build_media_headers(av_id).await;
        let range_hdr = format!("bytes={existing_len}-");
        if let Ok(v) = reqwest::header::HeaderValue::from_str(&range_hdr) {
            headers.insert(reqwest::header::RANGE, v);
        }

        let resp = signal
            .race(self.client.http().get(url).headers(headers).send())
            .await??;

        // 416 Range Not Satisfiable when file is already complete
        if resp.status() == reqwest::StatusCode::RANGE_NOT_SATISFIABLE && existing_len > 0 {
            return Ok(existing_len);
        }
        // Akamai/PCDN rejects open-ended Range with 403 -> fall back to bounded 4MB chunks
        if resp.status() == reqwest::StatusCode::FORBIDDEN {
            return self
                .download_file_chunked_range(task_id, url, av_id, dst, stage_label, signal)
                .await;
        }
        let resp = resp.error_for_status()?;

        let is_partial = resp.status() == reqwest::StatusCode::PARTIAL_CONTENT;
        let can_resume = if is_partial && existing_len > 0 {
            match parse_content_range_bounds(resp.headers()) {
                Some((start, _, _)) if start == existing_len => true,
                Some((0, _, _)) => false,
                Some((start, _, _)) => {
                    return Err(BiliError::Other(format!(
                        "Unexpected Content-Range start {start}, expected {existing_len}"
                    )));
                }
                None => false,
            }
        } else {
            false
        };

        let start_offset = if can_resume { existing_len } else { 0 };
        let total_bytes = parse_content_range_total(resp.headers())
            .or_else(|| resp.content_length().map(|len| len + start_offset))
            .unwrap_or(0);

        self.update_progress_if_running(task_id, signal, |t| {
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

        let mut file = if can_resume {
            tokio::fs::OpenOptions::new().append(true).open(dst).await?
        } else {
            tokio::fs::File::create(dst).await?
        };

        let mut stream = resp.bytes_stream();
        let mut downloaded = start_offset;
        let mut last_tick = Instant::now();
        let mut bytes_since_tick: u64 = 0;

        loop {
            let next_chunk = match signal.race(stream.next()).await {
                Ok(c) => c,
                Err(BiliError::Cancelled) => {
                    drop(file);
                    let _ = tokio::fs::remove_file(dst).await;
                    return Err(BiliError::Cancelled);
                }
                Err(BiliError::Paused) => {
                    file.flush().await?;
                    return Err(BiliError::Paused);
                }
                Err(e) => return Err(e),
            };
            let Some(chunk) = next_chunk else {
                break;
            };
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
                self.update_progress_if_running(task_id, signal, |t| {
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
        self.update_progress_if_running(task_id, signal, |t| {
            t.downloaded_bytes = downloaded;
            t.total_bytes = total_bytes.max(downloaded);
            t.progress = 1.0;
        })
        .await;
        Ok(downloaded)
    }

    async fn download_file_chunked_range(
        &self,
        task_id: &str,
        url: &str,
        av_id: &str,
        dst: &Path,
        stage_label: &str,
        signal: &TaskSignal,
    ) -> Result<u64> {
        const CHUNK_SIZE: u64 = 4 * 1024 * 1024;
        self.update_progress_if_running(task_id, signal, |t| {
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

        self.update_progress_if_running(task_id, signal, |t| {
            t.stage_label = stage_label.to_string();
            t.downloaded_bytes = offset;
            t.total_bytes = 0;
            t.progress = 0.0;
        })
        .await;

        loop {
            if signal.is_cancelled() {
                drop(file);
                let _ = tokio::fs::remove_file(dst).await;
                return Err(BiliError::Cancelled);
            }
            if signal.is_paused() {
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

            let resp = match signal
                .race(self.client.http().get(url).headers(headers).send())
                .await
            {
                Ok(r) => r?,
                Err(BiliError::Cancelled) => {
                    drop(file);
                    let _ = tokio::fs::remove_file(dst).await;
                    return Err(BiliError::Cancelled);
                }
                Err(BiliError::Paused) => {
                    file.flush().await?;
                    return Err(BiliError::Paused);
                }
                Err(e) => return Err(e),
            };
            if resp.status() == reqwest::StatusCode::RANGE_NOT_SATISFIABLE && offset > 0 {
                break;
            }
            let resp = resp.error_for_status()?;

            let is_partial = resp.status() == reqwest::StatusCode::PARTIAL_CONTENT;
            if is_partial {
                if let Some((start, _, total)) = parse_content_range_bounds(resp.headers()) {
                    if start != offset {
                        return Err(BiliError::Other(format!(
                            "Chunked Range mismatch: server returned start {start}, expected {offset}"
                        )));
                    }
                    if total_bytes == 0 {
                        total_bytes = total;
                    }
                }
            } else if offset > 0 {
                return Err(BiliError::Other(format!(
                    "Server returned HTTP {} instead of 206 Partial Content at offset {offset}",
                    resp.status()
                )));
            } else if total_bytes == 0 {
                total_bytes = resp.content_length().unwrap_or(0);
            }

            let mut stream = resp.bytes_stream();
            let mut chunk_written: u64 = 0;
            loop {
                let next_part = match signal.race(stream.next()).await {
                    Ok(p) => p,
                    Err(BiliError::Cancelled) => {
                        drop(file);
                        let _ = tokio::fs::remove_file(dst).await;
                        return Err(BiliError::Cancelled);
                    }
                    Err(BiliError::Paused) => {
                        file.flush().await?;
                        return Err(BiliError::Paused);
                    }
                    Err(e) => return Err(e),
                };
                let Some(part) = next_part else {
                    break;
                };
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
                    self.update_progress_if_running(task_id, signal, |t| {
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

            if !is_partial || chunk_written == 0 || (total_bytes > 0 && offset >= total_bytes) {
                break;
            }
        }

        file.flush().await?;
        if total_bytes > 0 && offset < total_bytes {
            return Err(BiliError::Other(format!(
                "Incomplete chunked download: got {offset} of {total_bytes} bytes"
            )));
        }
        self.update_progress_if_running(task_id, signal, |t| {
            t.downloaded_bytes = offset;
            t.total_bytes = total_bytes.max(offset);
            t.progress = 1.0;
        })
        .await;
        Ok(offset)
    }

    async fn find_existing_downloaded_file(
        &self,
        clip: &ClipInfo,
        qn: u32,
        mode: DownloadMode,
        cfg: &AppConfig,
    ) -> Option<String> {
        let matches = self.history.read().await.find_matching(
            &clip.av_id,
            clip.page,
            qn,
            cfg.repo_definition_strict_mode,
        );
        if !matches.is_empty() {
            for entry in &matches {
                let p = Path::new(&entry.output_path);
                if p.is_file()
                    && path_matches_download_mode(p, clip, mode, &cfg.suffix_for_audio_only)
                {
                    return Some(entry.output_path.clone());
                }
            }
            // History knew the exact output path(s) and none exist on disk for this mode -> allow re-download.
            return None;
        }

        // Fallback for legacy repo.config entries without history records: verify expected file in save_dir.
        let save_dir = PathBuf::from(&cfg.save_path);
        let rel = format_clip_name(clip, qn, cfg);
        let candidate_exts: Vec<&str> =
            if clip.av_id.starts_with("cv") || clip.av_id.starts_with("opus") {
                vec![".jpg", ".png", ".webp", ".gif"]
            } else if mode == DownloadMode::AudioOnly || clip.av_id.starts_with("au") {
                vec![cfg.suffix_for_audio_only.as_str(), ".m4a", ".mp3", ".flac"]
            } else {
                vec![".mp4", ".flv"]
            };
        for ext in candidate_exts {
            let candidate = resolve_output_path(&save_dir, &rel, ext, false);
            if candidate.is_file() {
                return Some(candidate.to_string_lossy().to_string());
            }
        }
        None
    }

    async fn update_progress_if_running<F>(&self, task_id: &str, signal: &TaskSignal, f: F)
    where
        F: FnOnce(&mut DownloadTaskSnapshot),
    {
        if task_id.is_empty() || signal.is_paused() || signal.is_cancelled() {
            return;
        }
        let still_active = self
            .controls
            .read()
            .await
            .get(task_id)
            .map(|cur| cur.same_instance(signal))
            .unwrap_or(false);
        if still_active {
            self.update_task(task_id, |t| {
                if t.status == TaskStatus::Downloading {
                    f(t);
                }
            })
            .await;
        }
    }

    async fn update_task_if_active<F>(&self, task_id: &str, signal: &TaskSignal, f: F)
    where
        F: FnOnce(&mut DownloadTaskSnapshot),
    {
        if task_id.is_empty() {
            return;
        }
        let still_active = self
            .controls
            .read()
            .await
            .get(task_id)
            .map(|cur| cur.same_instance(signal))
            .unwrap_or(false);
        if still_active {
            self.update_task(task_id, f).await;
        }
    }

    async fn update_task<F>(&self, task_id: &str, f: F)
    where
        F: FnOnce(&mut DownloadTaskSnapshot),
    {
        if task_id.is_empty() {
            return;
        }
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
    stop: &WorkerStop,
) -> Result<()> {
    const SUB_CHUNK: u64 = 4 * 1024 * 1024; // 4 MiB sub-chunks for Akamai compatibility
    const MAX_SUB_CHUNK_ATTEMPTS: u32 = 3;

    let expected_len = seg_end - seg_start + 1;
    let existing = tokio::fs::metadata(seg_path)
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    if existing >= expected_len {
        return Ok(());
    }

    let mut file = if existing > 0 {
        tokio::fs::OpenOptions::new()
            .append(true)
            .open(seg_path)
            .await?
    } else {
        tokio::fs::File::create(seg_path).await?
    };

    let mut cursor = seg_start + existing;
    while cursor <= seg_end {
        if let Err(e) = stop.check() {
            if matches!(e, BiliError::Paused) {
                file.flush().await?;
            }
            return Err(e);
        }

        let sub_end = (cursor + SUB_CHUNK - 1).min(seg_end);
        let mut last_err: Option<BiliError> = None;

        for attempt in 0..MAX_SUB_CHUNK_ATTEMPTS {
            let mut headers = client.build_media_headers(av_id).await;
            let range_val = format!("bytes={cursor}-{sub_end}");
            if let Ok(v) = reqwest::header::HeaderValue::from_str(&range_val) {
                headers.insert(reqwest::header::RANGE, v);
            }

            let send_res = stop
                .race(client.http().get(url).headers(headers).send())
                .await;
            let resp = match send_res {
                Ok(Ok(r)) => match r.error_for_status() {
                    Ok(ok_r) => ok_r,
                    Err(e) => {
                        last_err = Some(BiliError::Http(e));
                        if attempt + 1 < MAX_SUB_CHUNK_ATTEMPTS {
                            let delay = Duration::from_millis(500 * (1u64 << attempt));
                            stop.race(tokio::time::sleep(delay)).await?;
                            continue;
                        }
                        break;
                    }
                },
                Ok(Err(e)) => {
                    last_err = Some(BiliError::Http(e));
                    if attempt + 1 < MAX_SUB_CHUNK_ATTEMPTS {
                        let delay = Duration::from_millis(500 * (1u64 << attempt));
                        stop.race(tokio::time::sleep(delay)).await?;
                        continue;
                    }
                    break;
                }
                Err(e) => {
                    if matches!(e, BiliError::Paused) {
                        file.flush().await?;
                    }
                    return Err(e);
                }
            };

            // Strictly validate 206 Partial Content and matching Content-Range start offset
            if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
                return Err(BiliError::Other(format!(
                    "Segment server returned HTTP {} instead of 206 Partial Content",
                    resp.status()
                )));
            }
            match parse_content_range_bounds(resp.headers()) {
                Some((start, _, _)) if start == cursor => {}
                Some((start, _, _)) => {
                    return Err(BiliError::Other(format!(
                        "Segment Content-Range start mismatch: got {start}, expected {cursor}"
                    )));
                }
                None => {
                    return Err(BiliError::Other(
                        "Segment 206 response missing valid Content-Range header".into(),
                    ));
                }
            }

            let mut stream = resp.bytes_stream();
            let mut sub_err: Option<BiliError> = None;
            let mut written_this_req: u64 = 0;

            loop {
                let next_part = match stop.race(stream.next()).await {
                    Ok(p) => p,
                    Err(e) => {
                        if matches!(e, BiliError::Paused) {
                            file.flush().await?;
                        }
                        return Err(e);
                    }
                };
                let Some(part) = next_part else {
                    break;
                };
                match part {
                    Ok(bytes) => {
                        let remaining = (sub_end - cursor + 1) as usize;
                        let slice = if bytes.len() > remaining {
                            &bytes[..remaining]
                        } else {
                            &bytes[..]
                        };
                        if !slice.is_empty() {
                            file.write_all(slice).await?;
                            let n = slice.len() as u64;
                            cursor += n;
                            written_this_req += n;
                            shared_downloaded.fetch_add(n, Ordering::Relaxed);
                        }
                        if cursor > sub_end {
                            break;
                        }
                    }
                    Err(e) => {
                        sub_err = Some(BiliError::Http(e));
                        break;
                    }
                }
            }

            if cursor > sub_end {
                last_err = None;
                break;
            }
            last_err = sub_err.or_else(|| {
                if written_this_req == 0 {
                    Some(BiliError::Other(format!(
                        "Empty segment response for range bytes={cursor}-{sub_end}"
                    )))
                } else {
                    Some(BiliError::Other(format!(
                        "Truncated segment response at {cursor}/{sub_end}"
                    )))
                }
            });
            if attempt + 1 < MAX_SUB_CHUNK_ATTEMPTS {
                let delay = Duration::from_millis(500 * (1u64 << attempt));
                stop.race(tokio::time::sleep(delay)).await?;
            }
        }

        if let Some(err) = last_err {
            return Err(err);
        }
    }

    file.flush().await?;
    Ok(())
}

fn path_matches_download_mode(
    path: &Path,
    clip: &ClipInfo,
    mode: DownloadMode,
    audio_suffix: &str,
) -> bool {
    if clip.av_id.starts_with("cv")
        || clip.av_id.starts_with("opus")
        || clip.av_id.starts_with("au")
    {
        return true;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_ascii_lowercase()))
        .unwrap_or_default();
    let is_audio_ext = ext.eq_ignore_ascii_case(audio_suffix)
        || matches!(ext.as_str(), ".m4a" | ".mp3" | ".flac" | ".aac");
    match mode {
        DownloadMode::AudioOnly => is_audio_ext,
        DownloadMode::All | DownloadMode::VideoOnly => !is_audio_ext,
    }
}

fn part_path_for(dst: &Path) -> PathBuf {
    PathBuf::from(format!("{}.part", dst.to_string_lossy()))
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

fn parse_content_range_bounds(headers: &reqwest::header::HeaderMap) -> Option<(u64, u64, u64)> {
    let val = headers.get(reqwest::header::CONTENT_RANGE)?.to_str().ok()?;
    let rest = val.trim().strip_prefix("bytes ")?;
    let (range_part, total_part) = rest.split_once('/')?;
    let (start_s, end_s) = range_part.split_once('-')?;
    Some((
        start_s.trim().parse::<u64>().ok()?,
        end_s.trim().parse::<u64>().ok()?,
        total_part.trim().parse::<u64>().ok()?,
    ))
}

fn parse_content_range_total(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    if let Some((_, _, total)) = parse_content_range_bounds(headers) {
        return Some(total);
    }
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
