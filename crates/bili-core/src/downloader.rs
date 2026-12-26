pub(crate) mod output;
mod queue;
mod resume;

pub use queue::TaskSignal;

use self::output::{
    canonical_root_id, compute_direct_request_digest, verify_staging_non_empty, StagingFile,
    WorkspaceLease, DUPLICATE_TASK_MSG,
};
use self::queue::{
    load_persisted_queue, save_persisted_queue, ActiveControl, ConcurrencyPermit,
    DynamicConcurrency, FrozenRequestParams, Generation, PersistedQueueEntry,
    PublishedMainCheckpoint, QueueState, TaskEntry, TaskId, TaskPhase, WorkerStop,
};
use self::resume::{
    empty_sha256_hex, is_416_verified_complete, parse_content_length_strict, parse_strong_etag,
    plan_segment_ranges, reset_transfer_dir, seed_hasher_from_prefix, seg_file_path,
    sha256_file_blocking, source_id_digest, validate_206_response, validate_content_encoding,
    validate_media_http_status, verify_response_etag, verify_segment_prefix_blocking,
    ManifestState, MediaIdentity, SourceEvidence, TransferManifest,
};
use crate::client::BiliClient;
use crate::config::AppConfig;
use crate::danmuku::{subtitle_json_to_srt, write_danmaku_ass_file};
use crate::error::{BiliError, Result};
use crate::history::{DownloadHistory, DownloadHistoryEntry};
use crate::model::{
    ClipInfo, DownloadFormat, DownloadMode, DownloadRequest, DownloadTaskSnapshot,
    QualityRequirement, ResolvedMedia, TaskStatus, VideoQuality,
};
use crate::naming::{format_clip_name, resolve_base_and_stem, resolve_output_path};
use crate::notifier::{build_webhook_client, send_webhook};
use crate::parsers::video::sanitize_subtitle_lang;
use crate::parsers::{resolve_media_with_meta_and_policy, ResolvedMediaWithMeta};
use crate::platform::{
    DesktopPlatform, DownloadPlatform, MuxKind, PublishRequest, PublishedOutput,
};
use crate::repo::DownloadRepo;
use flate2::read::DeflateDecoder;
use futures_util::StreamExt;
use reqwest::header::{ACCEPT_ENCODING, IF_RANGE, RANGE};
use reqwest::StatusCode;
use sha2::{Digest, Sha256};
use std::io::{Read, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{broadcast, mpsc, watch, Notify, RwLock};
use uuid::Uuid;

const SUB_CHUNK_BYTES: u64 = 4 * 1024 * 1024; // 4 MiB bounded sub-chunks (Akamai compatible)
const MAX_SUB_CHUNK_ATTEMPTS: u32 = 3;
const ASSEMBLY_BUF_SIZE: usize = 64 * 1024;
const QUEUE_PROGRESS_FLUSH_INTERVAL_MS: u64 = 2000;
const MAX_DANMAKU_COMPRESSED_BYTES: usize = 16 * 1024 * 1024; // 16 MiB
const MAX_DANMAKU_BYTES: u64 = 64 * 1024 * 1024; // 64 MiB decompressed cap
const MAX_COVER_BYTES: usize = 32 * 1024 * 1024; // 32 MiB

fn subtract_atomic_saturating(counter: &AtomicU64, delta: u64) {
    if delta == 0 {
        return;
    }
    let mut cur = counter.load(Ordering::Relaxed);
    loop {
        let next = cur.saturating_sub(delta);
        match counter.compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(actual) => cur = actual,
        }
    }
}

async fn rollback_file(file: &mut tokio::fs::File, offset: u64) -> Result<()> {
    file.set_len(offset).await?;
    file.seek(SeekFrom::Start(offset)).await?;
    file.sync_all().await?;
    Ok(())
}

async fn read_response_bytes_limited(
    resp: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>> {
    if let Some(cl) = resp.content_length() {
        if cl > max_bytes as u64 {
            return Err(BiliError::Other(format!(
                "{label} 响应过大 ({cl} > {max_bytes} 字节)，已中止"
            )));
        }
    }
    let mut out = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk?;
        if out.len().saturating_add(bytes.len()) > max_bytes {
            return Err(BiliError::Other(format!(
                "{label} 响应体超过上限 ({max_bytes} 字节)，已中止"
            )));
        }
        out.extend_from_slice(&bytes);
    }
    Ok(out)
}

#[cfg(test)]
type BoxedUnitHook =
    Arc<dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync>;
#[cfg(test)]
type ResolveOverrideHook = Arc<
    dyn Fn(
            &ClipInfo,
            u32,
            DownloadFormat,
            DownloadMode,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<ResolvedMediaWithMeta>> + Send>,
        > + Send
        + Sync,
>;

/// Optional deterministic hooks used only by internal unit tests to control interleavings.
#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct TestHooks {
    pub resolve_override: Option<ResolveOverrideHook>,
    pub before_commit: Option<BoxedUnitHook>,
    pub after_commit: Option<BoxedUnitHook>,
    pub before_sidecars: Option<BoxedUnitHook>,
    pub during_assembly: Option<BoxedUnitHook>,
    pub inject_lock_error: Option<String>,
    pub inject_install_error: Option<String>,
    pub inject_manifest_write_error: Option<String>,
    pub manifest_fail_after_n: Option<Arc<std::sync::atomic::AtomicUsize>>,
    pub panic_after_workers_spawned: Option<Arc<AtomicBool>>,
    pub panic_during_paused_cancel: Option<Arc<AtomicBool>>,
    pub panic_during_mux: Option<BoxedUnitHook>,
    pub before_lock_fail_settle: Option<BoxedUnitHook>,
    pub ffmpeg_timeout_override: Option<Duration>,
    pub side_effect_counter: Option<Arc<AtomicU64>>,
    pub commit_entered_notify: Option<Arc<Notify>>,
    pub inject_queue_persist_error: Option<String>,
    pub before_finalize_publish: Option<BoxedUnitHook>,
    pub after_finalize_publish: Option<BoxedUnitHook>,
}

/// Async concurrent download queue with unified state locking, generation-guarded lifecycle,
/// versioned verified checkpoints, cross-process file ownership, and atomic non-overwriting commit.
#[derive(Clone)]
pub struct DownloadManager {
    client: BiliClient,
    config: Arc<RwLock<AppConfig>>,
    repo: Arc<RwLock<DownloadRepo>>,
    history: Arc<RwLock<DownloadHistory>>,
    platform: Arc<dyn DownloadPlatform>,
    limiter: Arc<DynamicConcurrency>,
    queue: Arc<RwLock<QueueState>>,
    save_root_locks:
        Arc<std::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::RwLock<()>>>>>,
    active_direct_downloads: Arc<std::sync::Mutex<std::collections::HashMap<String, usize>>>,
    persistence: Arc<tokio::sync::RwLock<Option<Arc<QueuePersistence>>>>,
    events_tx: broadcast::Sender<DownloadTaskSnapshot>,
    #[cfg(test)]
    test_hooks: TestHooks,
}

struct QueuePersistence {
    path: PathBuf,
    io_lock: tokio::sync::Mutex<()>,
    last_progress_flush_ms: AtomicU64,
}

impl QueuePersistence {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            io_lock: tokio::sync::Mutex::new(()),
            last_progress_flush_ms: AtomicU64::new(0),
        }
    }
}

impl DownloadManager {
    pub fn new(
        client: BiliClient,
        config: Arc<RwLock<AppConfig>>,
        repo: Arc<RwLock<DownloadRepo>>,
        history: Arc<RwLock<DownloadHistory>>,
        max_concurrent: usize,
    ) -> Self {
        Self::new_with_platform(
            client,
            config,
            repo,
            history,
            max_concurrent,
            Arc::new(DesktopPlatform),
        )
    }

    pub fn new_with_platform(
        client: BiliClient,
        config: Arc<RwLock<AppConfig>>,
        repo: Arc<RwLock<DownloadRepo>>,
        history: Arc<RwLock<DownloadHistory>>,
        max_concurrent: usize,
        platform: Arc<dyn DownloadPlatform>,
    ) -> Self {
        let (events_tx, _) = broadcast::channel(512);
        Self {
            client,
            config,
            repo,
            history,
            platform,
            limiter: DynamicConcurrency::new(max_concurrent),
            queue: Arc::new(RwLock::new(QueueState::new())),
            save_root_locks: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            active_direct_downloads: Arc::new(std::sync::Mutex::new(
                std::collections::HashMap::new(),
            )),
            persistence: Arc::new(tokio::sync::RwLock::new(None)),
            events_tx,
            #[cfg(test)]
            test_hooks: TestHooks::default(),
        }
    }

    fn save_root_lock(&self, save_root: &Path) -> Arc<tokio::sync::RwLock<()>> {
        let key = canonical_root_id(save_root);
        let mut map = self
            .save_root_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.entry(key)
            .or_insert_with(|| Arc::new(tokio::sync::RwLock::new(())))
            .clone()
    }

    /// Enable persistent queue storage at `path` and restore previously persisted
    /// unfinished/paused tasks into the queue as `Paused` entries (never auto-downloading).
    pub async fn enable_persistence(&self, path: PathBuf) -> Result<usize> {
        let load_path = path.clone();
        let loaded = tokio::task::spawn_blocking(move || load_persisted_queue(&load_path))
            .await
            .map_err(|e| BiliError::Other(format!("恢复下载队列任务异常: {e}")))??;
        *self.persistence.write().await = Some(Arc::new(QueuePersistence::new(path)));

        let mut restored = 0usize;
        let mut sanitized = false;
        {
            let mut q = self.queue.write().await;
            let mut seen_ids: std::collections::HashSet<String> = q.order.iter().cloned().collect();
            let mut seen_owners: std::collections::HashSet<String> =
                q.owners.keys().cloned().collect();
            for mut item in loaded {
                if item.task_id.trim().is_empty() {
                    sanitized = true;
                    continue;
                }
                if !seen_ids.insert(item.task_id.clone()) {
                    sanitized = true;
                    continue;
                }
                let canonical = canonical_root_id(&item.frozen.save_root);
                let owners_key = format!("{canonical}\0{}", item.frozen.request_digest);
                if !seen_owners.insert(owners_key.clone()) {
                    sanitized = true;
                    continue;
                }
                item.frozen.owners_key = owners_key.clone();
                let snapshot = DownloadTaskSnapshot {
                    id: item.task_id.clone(),
                    av_id: item.request.clip.av_id.clone(),
                    cid: item.request.clip.cid,
                    page: item.request.clip.page,
                    title: item.title.clone(),
                    requested_qn: item.request.qn,
                    real_qn: item.real_qn,
                    mode: item.frozen.effective_mode,
                    status: TaskStatus::Paused,
                    stage_label: if item.was_paused {
                        "已暂停（重启后保留）".into()
                    } else {
                        "上次未完成，点击继续".into()
                    },
                    downloaded_bytes: item.downloaded_bytes,
                    total_bytes: item.total_bytes,
                    speed_bytes_per_sec: 0,
                    progress: item.progress.clamp(0.0, 1.0),
                    output_path: None,
                    content_uri: None,
                    notice: item.notice,
                    error: None,
                };
                let control = ActiveControl::new_settled(snapshot.clone());
                let entry = TaskEntry {
                    snapshot,
                    request: item.request,
                    frozen: item.frozen,
                    generation: 1,
                    phase: TaskPhase::Settled,
                    control,
                    workspace: None,
                    owner_key: Some(owners_key.clone()),
                    has_executor: false,
                    published_main: item.published_main,
                };
                q.owners.insert(owners_key, item.task_id.clone());
                q.order.push(item.task_id.clone());
                q.entries.insert(item.task_id, entry);
                restored += 1;
            }
        }
        if restored > 0 || sanitized {
            self.persist_queue_now().await;
        }
        Ok(restored)
    }

    fn snapshot_persistable_entries(q: &QueueState) -> Vec<PersistedQueueEntry> {
        q.order
            .iter()
            .filter_map(|id| {
                let entry = q.entries.get(id)?;
                if entry.phase == TaskPhase::Cancelling {
                    return None;
                }
                let status = entry.snapshot.status;
                let is_active_or_paused = matches!(
                    status,
                    TaskStatus::Queued
                        | TaskStatus::Resolving
                        | TaskStatus::Downloading
                        | TaskStatus::Muxing
                        | TaskStatus::Paused
                );
                let is_failed_with_checkpoint =
                    status == TaskStatus::Failed && entry.published_main.is_some();
                if !is_active_or_paused && !is_failed_with_checkpoint {
                    return None;
                }
                Some(PersistedQueueEntry {
                    task_id: id.clone(),
                    request: entry.request.clone(),
                    frozen: entry.frozen.clone(),
                    title: entry.snapshot.title.clone(),
                    real_qn: entry.snapshot.real_qn,
                    downloaded_bytes: entry.snapshot.downloaded_bytes,
                    total_bytes: entry.snapshot.total_bytes,
                    progress: entry.snapshot.progress,
                    notice: entry.snapshot.notice.clone(),
                    was_paused: status == TaskStatus::Paused || entry.phase == TaskPhase::Pausing,
                    published_main: entry.published_main.clone(),
                })
            })
            .collect()
    }

    async fn persist_queue_strict(&self) -> Result<()> {
        let Some(persistence) = ({ self.persistence.read().await.clone() }) else {
            return Ok(());
        };
        #[cfg(test)]
        if let Some(ref msg) = self.test_hooks.inject_queue_persist_error {
            return Err(BiliError::Other(msg.clone()));
        }
        let _io_guard = persistence.io_lock.lock().await;
        let entries = {
            let q = self.queue.read().await;
            Self::snapshot_persistable_entries(&q)
        };
        let path = persistence.path.clone();
        tokio::task::spawn_blocking(move || save_persisted_queue(&path, &entries))
            .await
            .map_err(|e| BiliError::Other(format!("持久化队列任务异常: {e}")))?
    }

    async fn persist_queue_now(&self) {
        if let Err(err) = self.persist_queue_strict().await {
            eprintln!("Warning: failed to persist download queue: {err}");
        }
    }

    async fn persist_queue_throttled(&self) {
        let Some(persistence) = ({ self.persistence.read().await.clone() }) else {
            return;
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let last = persistence.last_progress_flush_ms.load(Ordering::Acquire);
        if now.saturating_sub(last) < QUEUE_PROGRESS_FLUSH_INTERVAL_MS {
            return;
        }
        persistence
            .last_progress_flush_ms
            .store(now, Ordering::Release);
        self.persist_queue_now().await;
    }

    #[cfg(test)]
    pub(crate) fn with_test_hooks(mut self, hooks: TestHooks) -> Self {
        self.test_hooks = hooks;
        self
    }

    pub fn set_max_concurrent(&self, max_concurrent: usize) {
        self.limiter.set_limit(max_concurrent);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<DownloadTaskSnapshot> {
        self.events_tx.subscribe()
    }

    /// Return snapshots of all queue entries in enqueue order under a single read lock.
    pub async fn list_tasks(&self) -> Vec<DownloadTaskSnapshot> {
        let q = self.queue.read().await;
        q.order
            .iter()
            .filter_map(|id| q.entries.get(id).map(|e| e.snapshot.clone()))
            .collect()
    }

    /// Pause a running/queued/resolving/downloading task and wait until its current round settles.
    pub async fn pause_task(&self, task_id: &str) -> bool {
        let Some(mut rx) = self.begin_pause_one(task_id, None).await else {
            return false;
        };
        wait_settled(&mut rx).await;
        true
    }

    /// Cancel an active, muxing, pausing, or paused task and wait until cleanup settles.
    /// Once accepted, cleanup runs in a detached task so dropping this Future never strands the task.
    pub async fn cancel_task(&self, task_id: &str) -> bool {
        let Some(mut rx) = self.begin_cancel_one(task_id, None).await else {
            return false;
        };
        wait_settled(&mut rx).await;
        true
    }

    /// Resume a paused task (reusing verified checkpoints) or retry a failed/cancelled task from scratch.
    pub async fn resume_or_retry_task(&self, task_id: &str) -> bool {
        self.begin_resume_or_retry_one(task_id, None).await
    }

    /// Pause all eligible tasks atomically per generation: issue all stops first, then wait all settlements.
    pub async fn pause_all_tasks(&self) -> usize {
        let candidates: Vec<(TaskId, Generation)> = {
            let q = self.queue.read().await;
            q.order
                .iter()
                .filter_map(|id| {
                    q.entries.get(id).and_then(|e| {
                        if e.phase == TaskPhase::Running
                            && matches!(
                                e.snapshot.status,
                                TaskStatus::Queued
                                    | TaskStatus::Resolving
                                    | TaskStatus::Downloading
                            )
                        {
                            Some((id.clone(), e.generation))
                        } else {
                            None
                        }
                    })
                })
                .collect()
        };

        let mut waiters = Vec::new();
        for (id, expected_gen) in candidates {
            if let Some(rx) = self.begin_pause_one(&id, Some(expected_gen)).await {
                waiters.push(rx);
            }
        }
        let accepted = waiters.len();
        for mut rx in waiters {
            wait_settled(&mut rx).await;
        }
        accepted
    }

    /// Cancel all eligible tasks: issue all stops first, then await every cleanup/settlement.
    pub async fn cancel_all_tasks(&self) -> usize {
        let candidates: Vec<(TaskId, Generation)> = {
            let q = self.queue.read().await;
            q.order
                .iter()
                .filter_map(|id| {
                    q.entries.get(id).and_then(|e| {
                        let eligible = matches!(e.phase, TaskPhase::Running | TaskPhase::Pausing)
                            || (e.phase == TaskPhase::Settled
                                && e.snapshot.status == TaskStatus::Paused);
                        if eligible {
                            Some((id.clone(), e.generation))
                        } else {
                            None
                        }
                    })
                })
                .collect()
        };

        let mut waiters = Vec::new();
        for (id, expected_gen) in candidates {
            if let Some(rx) = self.begin_cancel_one(&id, Some(expected_gen)).await {
                waiters.push(rx);
            }
        }
        let accepted = waiters.len();
        for mut rx in waiters {
            wait_settled(&mut rx).await;
        }
        accepted
    }

    /// Resume all paused tasks and restart all failed/cancelled tasks.
    pub async fn resume_or_retry_all_tasks(&self) -> usize {
        let candidates: Vec<(TaskId, Generation)> = {
            let q = self.queue.read().await;
            q.order
                .iter()
                .filter_map(|id| {
                    q.entries.get(id).and_then(|e| {
                        if e.phase == TaskPhase::Settled
                            && matches!(
                                e.snapshot.status,
                                TaskStatus::Paused | TaskStatus::Failed | TaskStatus::Cancelled
                            )
                        {
                            Some((id.clone(), e.generation))
                        } else {
                            None
                        }
                    })
                })
                .collect()
        };
        let mut count = 0;
        for (id, expected_gen) in candidates {
            if self
                .begin_resume_or_retry_one(&id, Some(expected_gen))
                .await
            {
                count += 1;
            }
        }
        count
    }

    /// Remove only settled terminal entries (`Completed`, `Skipped`, `Failed`, `Cancelled`).
    /// Keeps active, stopping, committing, and `Paused` entries under a single write lock.
    pub async fn clear_finished(&self) {
        let pending_discard_uris: Vec<String> = {
            let mut q = self.queue.write().await;
            let uris = q
                .order
                .iter()
                .filter_map(|id| {
                    let entry = q.entries.get(id)?;
                    if entry.phase != TaskPhase::Settled
                        || entry.snapshot.status == TaskStatus::Paused
                    {
                        return None;
                    }
                    let cp = entry.published_main.as_ref()?;
                    if cp.finalized {
                        return None;
                    }
                    cp.content_uri.clone()
                })
                .collect::<Vec<_>>();
            q.clear_finished();
            uris
        };
        for uri in pending_discard_uris {
            self.platform.discard_prepared_output(uri).await;
        }
        self.persist_queue_now().await;
    }

    /// Enqueue a download request.
    /// Per D1: if the same logical active/paused request already has an owner in the same save root,
    /// the duplicate keeps its own TaskId and immediately settles as `Failed` with conflict error.
    pub async fn enqueue(&self, req: DownloadRequest) -> DownloadTaskSnapshot {
        let (snap, _rx) = self.enqueue_internal(req, false).await;
        snap
    }

    /// Enqueue a request, or resume an existing paused entry matching the same logical request
    /// in place (used by CLI batch runs to continue interrupted downloads).
    pub async fn enqueue_or_resume_paused(&self, req: DownloadRequest) -> DownloadTaskSnapshot {
        let (snap, _rx) = self.enqueue_internal(req, true).await;
        snap
    }

    /// Enqueue and wait for THIS generation's exact terminal snapshot via an independent `watch` channel.
    /// Immune to broadcast lag and immediate `clear_finished()`.
    pub async fn download_and_wait(&self, req: DownloadRequest) -> Result<DownloadTaskSnapshot> {
        let (_initial, mut settled_rx) = self.enqueue_internal(req, true).await;
        let snap = wait_settled(&mut settled_rx).await;
        finish_result(snap)
    }

    /// Execute a blocking cache cleanup closure for `save_root` under an exclusive per-root lock.
    /// Re-checks active/paused/draining tasks for `save_root` AFTER acquiring the exclusive lock
    /// so concurrent `enqueue` / `resume_or_retry` cannot race with `.bili-work` deletion.
    pub async fn run_exclusive_save_root_cleanup<F, T>(
        &self,
        save_root: &Path,
        clean_fn: F,
    ) -> Result<T>
    where
        F: FnOnce(&Path) -> T + Send + 'static,
        T: Send + 'static,
    {
        let target_root_id = canonical_root_id(save_root);
        let root_lock = self.save_root_lock(save_root);
        let root_guard = root_lock.write_owned().await;
        {
            let q = self.queue.read().await;
            let has_blocking_entry = q.entries.values().any(|entry| {
                canonical_root_id(&entry.frozen.save_root) == target_root_id
                    && (entry.phase != TaskPhase::Settled
                        || entry.snapshot.status == TaskStatus::Paused)
            });
            let has_active_direct = self
                .active_direct_downloads
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&target_root_id)
                .copied()
                .unwrap_or(0)
                > 0;
            if has_blocking_entry || has_active_direct {
                return Err(BiliError::Other(
                    "当前有进行中或已暂停的下载任务，请先完成或取消后再清理缓存".into(),
                ));
            }
        }
        let root_owned = save_root.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let _guard = root_guard;
            clean_fn(&root_owned)
        })
        .await
        .map_err(|e| BiliError::Other(format!("清理下载缓存任务异常: {e}")))
    }

    /// Low-level direct URL download helper sharing the EXACT same workspace locking,
    /// versioned manifest checkpointing, strict HTTP validation, and non-overwriting commit logic.
    /// Refuses to silently rename or overwrite `dst`.
    pub async fn download_direct_urls(
        &self,
        urls: &[String],
        av_id: &str,
        dst: &Path,
        signal: &TaskSignal,
    ) -> Result<u64> {
        let cfg = self.config.read().await.clone();
        let save_root = dst
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        tokio::fs::create_dir_all(&save_root).await?;
        // Briefly acquire shared save_root_lock to register an active direct download count,
        // then release immediately so concurrent enqueue/resume calls are never starved.
        struct DirectDownloadGuard {
            active: Arc<std::sync::Mutex<std::collections::HashMap<String, usize>>>,
            root_id: String,
        }
        impl Drop for DirectDownloadGuard {
            fn drop(&mut self) {
                let mut map = self.active.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(count) = map.get_mut(&self.root_id) {
                    if *count <= 1 {
                        map.remove(&self.root_id);
                    } else {
                        *count -= 1;
                    }
                }
            }
        }
        let root_id = canonical_root_id(&save_root);
        let _direct_guard = {
            let root_lock = self.save_root_lock(&save_root);
            let _read_guard = root_lock.read().await;
            let mut active = self
                .active_direct_downloads
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *active.entry(root_id.clone()).or_insert(0) += 1;
            DirectDownloadGuard {
                active: self.active_direct_downloads.clone(),
                root_id,
            }
        };
        let exact_name = dst
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| BiliError::Config(format!("无效的目标文件路径: {}", dst.display())))?
            .to_string();
        let ext = dst
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| format!(".{e}"))
            .unwrap_or_default();

        // Pre-flight non-overwrite check (exact commit still enforces atomic fail-if-exists!)
        if tokio::fs::metadata(dst).await.is_ok() {
            return Err(BiliError::Other(format!(
                "目标文件已存在，已拒绝覆盖: {}",
                dst.display()
            )));
        }

        let req_digest = compute_direct_request_digest(av_id, &exact_name);
        let lease = WorkspaceLease::acquire(
            save_root.clone(),
            req_digest.clone(),
            #[cfg(test)]
            self.test_hooks.inject_lock_error.clone(),
        )
        .await
        .map_err(|e| e.into_bili_error())?;
        // R2-02: Drain any previously-failed cancelled workspace cleanup for this exact request.
        lease.drain_pending_cleanups_async().await;

        let identity = MediaIdentity {
            av_id: av_id.to_string(),
            cid: 0,
            page: 0,
            real_qn: 0,
            mode: DownloadMode::All,
            stream_kind: "direct_helper".to_string(),
            track_id: None,
            codec: None,
            segment_index: 0,
            total_segments: 1,
        };

        let writers = ActiveWriters::new();
        let ctx = TransferCtx {
            task_id: String::new(),
            generation: 0,
            av_id: av_id.to_string(),
            stage_label: "下载媒体".to_string(),
            cfg: &cfg,
            signal,
            lease: &lease,
            writers: &writers,
        };

        let dl_res = self
            .download_stream_with_fallback(&ctx, urls, &identity, None)
            .await;

        let (assembled_path, written) = match dl_res {
            Ok(pair) => pair,
            Err(BiliError::Cancelled) => {
                if let Err(e) = lease.cleanup_owned_workspace_async().await {
                    return Err(BiliError::Other(format!("取消清理临时工作区失败: {e}")));
                }
                return Err(BiliError::Cancelled);
            }
            Err(BiliError::Paused) => {
                // Keep sealed checkpoint on disk so next call can re-acquire and resume safely
                return Err(BiliError::Paused);
            }
            Err(e) => return Err(e),
        };

        // A05: Reject empty assembled main files before staging or installing.
        verify_staging_non_empty(&assembled_path)?;

        // Copy verified assembled bytes into an exclusive staging file in target dir, then commit atomically.
        let mut staging = StagingFile::create_exclusive_async(save_root.clone(), ext).await?;
        let copy_res = copy_file_cancellable(&assembled_path, &staging.path, signal).await;
        if let Err(e) = copy_res {
            staging.remove_now();
            if matches!(e, BiliError::Cancelled) {
                if let Err(ce) = lease.cleanup_owned_workspace_async().await {
                    return Err(BiliError::Other(format!("取消清理临时工作区失败: {ce}")));
                }
            }
            return Err(e);
        }
        verify_staging_non_empty(&staging.path)?;

        let dst_owned = dst.to_path_buf();
        let staging_path_commit = staging.path.clone();
        #[cfg(test)]
        let inject_install_err = self.test_hooks.inject_install_error.clone();
        let commit_res = tokio::task::spawn_blocking(move || {
            output::commit_exact_no_overwrite_path(
                &staging_path_commit,
                &dst_owned,
                #[cfg(test)]
                inject_install_err.as_deref(),
            )
        })
        .await
        .map_err(|e| BiliError::Other(format!("提交文件任务异常: {e}")))?;
        match commit_res {
            Ok(_) => {
                staging.disarm();
                if let Err(e) = lease.cleanup_owned_workspace_async().await {
                    tracing::warn!("Post-commit direct workspace cleanup failed: {e}");
                }
                Ok(written)
            }
            Err(e) => {
                staging.remove_now();
                Err(e)
            }
        }
    }

    async fn enqueue_internal(
        &self,
        req: DownloadRequest,
        resume_matching_paused: bool,
    ) -> (
        DownloadTaskSnapshot,
        watch::Receiver<Option<DownloadTaskSnapshot>>,
    ) {
        struct SpawnPayload {
            task_id: TaskId,
            generation: Generation,
            req: DownloadRequest,
            frozen: FrozenRequestParams,
            signal: TaskSignal,
            existing_lease: Option<Arc<WorkspaceLease>>,
        }

        let cfg = self.config.read().await.clone();
        let frozen = FrozenRequestParams::from_request(&req, &cfg);
        let root_lock = self.save_root_lock(&frozen.save_root);
        let root_guard = root_lock.read().await;
        let id = Uuid::new_v4().to_string();
        let display_title = if req.clip.title == req.clip.av_title || req.clip.title.is_empty() {
            req.clip.av_title.clone()
        } else {
            format!("{} - {}", req.clip.av_title, req.clip.title)
        };

        let (snapshot, settled_rx, spawn_payload) = {
            let mut q = self.queue.write().await;
            if let Some(existing_id) = q.owners.get(&frozen.owners_key).cloned() {
                let can_resume_paused = resume_matching_paused
                    && q.entries.get(&existing_id).is_some_and(|entry| {
                        entry.phase == TaskPhase::Settled
                            && entry.snapshot.status == TaskStatus::Paused
                            && !entry.has_executor
                    });
                if can_resume_paused {
                    // CLI retry of an interrupted persisted request: resume ONLY that matching
                    // paused entry in place (never touching any other paused task).
                    let entry = q
                        .entries
                        .get_mut(&existing_id)
                        .expect("owner references existing entry");
                    entry.generation = entry.generation.wrapping_add(1);
                    let generation = entry.generation;
                    entry.phase = TaskPhase::Running;
                    entry.has_executor = true;
                    entry.request = req.clone();
                    entry.snapshot.title = display_title;
                    let signal = TaskSignal::new();
                    let control = ActiveControl::new(signal.clone());
                    entry.control = control.clone();
                    let rx = control.settled_rx.clone();
                    entry.snapshot.status = TaskStatus::Queued;
                    entry.snapshot.stage_label = "等待继续下载".into();
                    entry.snapshot.error = None;
                    entry.snapshot.speed_bytes_per_sec = 0;
                    let snap = entry.snapshot.clone();
                    let existing_lease = entry.workspace.clone();
                    let payload = SpawnPayload {
                        task_id: existing_id.clone(),
                        generation,
                        req: req.clone(),
                        frozen: entry.frozen.clone(),
                        signal,
                        existing_lease,
                    };
                    QueueState::emit(&self.events_tx, &snap);
                    (snap, rx, Some(payload))
                } else {
                    // D1: Duplicate active/paused request retains its own TaskId and fails immediately.
                    let conflict_snap = DownloadTaskSnapshot {
                        id: id.clone(),
                        av_id: req.clip.av_id.clone(),
                        cid: req.clip.cid,
                        page: req.clip.page,
                        title: display_title,
                        requested_qn: req.qn,
                        real_qn: req.qn,
                        mode: frozen.effective_mode,
                        status: TaskStatus::Failed,
                        stage_label: "请求冲突".into(),
                        downloaded_bytes: 0,
                        total_bytes: 0,
                        speed_bytes_per_sec: 0,
                        progress: 0.0,
                        output_path: None,
                        content_uri: None,
                        notice: None,
                        error: Some(DUPLICATE_TASK_MSG.into()),
                    };
                    let control = ActiveControl::new_settled(conflict_snap.clone());
                    let rx = control.settled_rx.clone();
                    let entry = TaskEntry {
                        snapshot: conflict_snap.clone(),
                        request: req.clone(),
                        frozen,
                        generation: 1,
                        phase: TaskPhase::Settled,
                        control,
                        workspace: None,
                        owner_key: None,
                        has_executor: false,
                        published_main: None,
                    };
                    q.order.push(id.clone());
                    q.entries.insert(id.clone(), entry);
                    QueueState::emit(&self.events_tx, &conflict_snap);
                    (conflict_snap, rx, None)
                }
            } else {
                let failed_checkpoint_id = q
                    .order
                    .iter()
                    .rev()
                    .find(|tid| {
                        q.entries.get(*tid).is_some_and(|entry| {
                            entry.phase == TaskPhase::Settled
                                && entry.snapshot.status == TaskStatus::Failed
                                && !entry.has_executor
                                && entry.frozen.owners_key == frozen.owners_key
                                && entry.published_main.is_some()
                        })
                    })
                    .cloned();
                if let Some(existing_id) = failed_checkpoint_id {
                    let owner_key = frozen.owners_key.clone();
                    let entry = q
                        .entries
                        .get_mut(&existing_id)
                        .expect("existing checkpoint entry");
                    entry.generation = entry.generation.wrapping_add(1);
                    let generation = entry.generation;
                    entry.phase = TaskPhase::Running;
                    entry.has_executor = true;
                    entry.owner_key = Some(owner_key.clone());
                    entry.request = req.clone();
                    entry.snapshot.title = display_title;
                    let signal = TaskSignal::new();
                    let control = ActiveControl::new(signal.clone());
                    entry.control = control.clone();
                    let rx = control.settled_rx.clone();
                    entry.snapshot.status = TaskStatus::Queued;
                    entry.snapshot.stage_label = "等待继续导出".into();
                    entry.snapshot.error = None;
                    entry.snapshot.speed_bytes_per_sec = 0;
                    let snap = entry.snapshot.clone();
                    let existing_lease = entry.workspace.clone();
                    let reused_frozen = entry.frozen.clone();
                    q.owners.insert(owner_key, existing_id.clone());
                    QueueState::emit(&self.events_tx, &snap);
                    (
                        snap,
                        rx,
                        Some(SpawnPayload {
                            task_id: existing_id,
                            generation,
                            req,
                            frozen: reused_frozen,
                            signal,
                            existing_lease,
                        }),
                    )
                } else {
                    let queued_snap = DownloadTaskSnapshot {
                        id: id.clone(),
                        av_id: req.clip.av_id.clone(),
                        cid: req.clip.cid,
                        page: req.clip.page,
                        title: display_title,
                        requested_qn: req.qn,
                        real_qn: req.qn,
                        mode: frozen.effective_mode,
                        status: TaskStatus::Queued,
                        stage_label: "等待队列".into(),
                        downloaded_bytes: 0,
                        total_bytes: 0,
                        speed_bytes_per_sec: 0,
                        progress: 0.0,
                        output_path: None,
                        content_uri: None,
                        notice: None,
                        error: None,
                    };
                    let signal = TaskSignal::new();
                    let control = ActiveControl::new(signal.clone());
                    let rx = control.settled_rx.clone();
                    let owner_key = frozen.owners_key.clone();
                    let entry = TaskEntry {
                        snapshot: queued_snap.clone(),
                        request: req.clone(),
                        frozen: frozen.clone(),
                        generation: 1,
                        phase: TaskPhase::Running,
                        control,
                        workspace: None,
                        owner_key: Some(owner_key.clone()),
                        has_executor: true,
                        published_main: None,
                    };
                    q.owners.insert(owner_key, id.clone());
                    q.order.push(id.clone());
                    q.entries.insert(id.clone(), entry);
                    QueueState::emit(&self.events_tx, &queued_snap);
                    let payload = SpawnPayload {
                        task_id: id.clone(),
                        generation: 1,
                        req,
                        frozen,
                        signal,
                        existing_lease: None,
                    };
                    (queued_snap, rx, Some(payload))
                }
            }
        };

        if let Some(payload) = spawn_payload {
            // Spawn immediately after releasing the queue lock with ZERO awaits in between,
            // then await the initial persistence ack so dropping this caller future can never
            // orphan an already-registered entry without an executor.
            let (persisted_tx, persisted_rx) = tokio::sync::oneshot::channel::<()>();
            let manager = self.clone();
            tokio::spawn(async move {
                manager
                    .run_task_guarded(
                        payload.task_id,
                        payload.generation,
                        payload.req,
                        payload.frozen,
                        payload.signal,
                        payload.existing_lease,
                        Some(persisted_tx),
                    )
                    .await;
            });
            drop(root_guard);
            let _ = persisted_rx.await;
        }

        (snapshot, settled_rx)
    }

    async fn begin_pause_one(
        &self,
        task_id: &str,
        expected_gen: Option<Generation>,
    ) -> Option<watch::Receiver<Option<DownloadTaskSnapshot>>> {
        let mut q = self.queue.write().await;
        let entry = q.entries.get_mut(task_id)?;
        if let Some(g) = expected_gen {
            if entry.generation != g {
                return None;
            }
        }
        if entry.phase != TaskPhase::Running {
            return None;
        }
        if !matches!(
            entry.snapshot.status,
            TaskStatus::Queued | TaskStatus::Resolving | TaskStatus::Downloading
        ) {
            return None;
        }
        entry.phase = TaskPhase::Pausing;
        entry.snapshot.stage_label = "正在暂停...".into();
        entry.snapshot.speed_bytes_per_sec = 0;
        let signal = entry.control.signal.clone();
        let rx = entry.control.settled_rx.clone();
        let snap = entry.snapshot.clone();
        signal.pause();
        QueueState::emit(&self.events_tx, &snap);
        Some(rx)
    }

    async fn begin_cancel_one(
        &self,
        task_id: &str,
        expected_gen: Option<Generation>,
    ) -> Option<watch::Receiver<Option<DownloadTaskSnapshot>>> {
        let mut q = self.queue.write().await;
        let entry = q.entries.get_mut(task_id)?;
        if let Some(g) = expected_gen {
            if entry.generation != g {
                return None;
            }
        }
        match entry.phase {
            TaskPhase::Running | TaskPhase::Pausing => {
                // Cancel takes priority and can upgrade an in-flight pause.
                entry.phase = TaskPhase::Cancelling;
                entry.snapshot.stage_label = "正在取消...".into();
                entry.snapshot.speed_bytes_per_sec = 0;
                let signal = entry.control.signal.clone();
                let rx = entry.control.settled_rx.clone();
                let snap = entry.snapshot.clone();
                signal.cancel();
                QueueState::emit(&self.events_tx, &snap);
                Some(rx)
            }
            TaskPhase::Settled if entry.snapshot.status == TaskStatus::Paused => {
                // R2-08: Spawn a single detached cleanup task so dropping the caller Future
                // after cancel acceptance NEVER leaves the task stuck in `Paused / 正在取消...`.
                entry.phase = TaskPhase::Cancelling;
                entry.has_executor = true;
                entry.snapshot.stage_label = "正在取消...".into();
                entry.snapshot.speed_bytes_per_sec = 0;
                let signal = TaskSignal::new();
                signal.cancel();
                let control = ActiveControl::new(signal);
                entry.control = control.clone();
                let workspace = entry.workspace.take();
                let save_root = entry.frozen.save_root.clone();
                let request_digest = entry.frozen.request_digest.clone();
                let generation = entry.generation;
                let rx = control.settled_rx.clone();
                let snap = entry.snapshot.clone();
                QueueState::emit(&self.events_tx, &snap);
                let mgr = self.clone();
                let tid = task_id.to_string();
                tokio::spawn(async move {
                    mgr.finish_paused_cancel_guarded(
                        tid,
                        generation,
                        workspace,
                        save_root,
                        request_digest,
                        control,
                    )
                    .await;
                });
                Some(rx)
            }
            _ => None,
        }
    }

    async fn finish_paused_cancel_guarded(
        &self,
        task_id: String,
        generation: Generation,
        workspace: Option<Arc<WorkspaceLease>>,
        save_root: PathBuf,
        request_digest: String,
        control: ActiveControl,
    ) {
        let shared_lease = Arc::new(std::sync::Mutex::new(workspace.clone()));
        let mut guard = PausedCancelDropGuard {
            manager: self.clone(),
            task_id: task_id.clone(),
            generation,
            workspace: shared_lease.clone(),
            control: control.clone(),
            armed: true,
        };
        let mut cleanup_err: Option<String> = None;
        if let Some(lease) = workspace {
            let res = lease.cleanup_owned_workspace_async().await;
            // R2-05: Drop ALL Arc<WorkspaceLease> refs BEFORE acquiring QueueState write lock.
            let _ = shared_lease
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Err(e) = res {
                cleanup_err = Some(format!("清理临时工作区失败: {e}"));
            }
            drop(lease);
        } else {
            // Restart-restored paused tasks hold no in-memory lease; re-acquire the exclusive
            // request lock and delete every leftover workspace/shard from previous runs.
            match WorkspaceLease::acquire(
                save_root,
                request_digest,
                #[cfg(test)]
                self.test_hooks.inject_lock_error.clone(),
            )
            .await
            {
                Ok(lease) => {
                    let res = lease.cleanup_all_request_workspaces_async().await;
                    drop(lease);
                    if let Err(e) = res {
                        cleanup_err = Some(format!("清理临时工作区失败: {e}"));
                    }
                }
                Err(e) => {
                    cleanup_err = Some(format!("清理临时工作区失败: {}", e.into_bili_error()));
                }
            }
        }

        #[cfg(test)]
        if let Some(ref flag) = self.test_hooks.panic_during_paused_cancel {
            if flag.swap(false, Ordering::SeqCst) {
                panic!("injected paused-cancel cleanup panic");
            }
        }

        let mut pending_discard_uri: Option<String> = None;
        let snap_opt = {
            let mut q = self.queue.write().await;
            if let Some(entry) = q.entries.get_mut(&task_id) {
                if entry.generation == generation {
                    entry.phase = TaskPhase::Settled;
                    entry.has_executor = false;
                    entry.workspace = None;
                    if let Some(cp) = entry.published_main.as_ref() {
                        if !cp.finalized {
                            pending_discard_uri = cp.content_uri.clone();
                        }
                    }
                    entry.published_main = None;
                    entry.snapshot.speed_bytes_per_sec = 0;
                    if let Some(err) = cleanup_err {
                        entry.snapshot.status = TaskStatus::Failed;
                        entry.snapshot.stage_label = "取消清理失败".into();
                        entry.snapshot.error = Some(err);
                    } else {
                        entry.snapshot.status = TaskStatus::Cancelled;
                        entry.snapshot.stage_label = "已取消".into();
                    }
                    let snap = entry.snapshot.clone();
                    q.release_owner(&task_id);
                    QueueState::emit(&self.events_tx, &snap);
                    Some(snap)
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(uri) = pending_discard_uri {
            self.platform.discard_prepared_output(uri).await;
        }
        self.persist_queue_now().await;
        if let Some(snap) = snap_opt {
            control.notify_settled(snap);
        }
        guard.armed = false;
    }

    async fn begin_resume_or_retry_one(
        &self,
        task_id: &str,
        expected_gen: Option<Generation>,
    ) -> bool {
        let save_root = {
            let q = self.queue.read().await;
            let Some(entry) = q.entries.get(task_id) else {
                return false;
            };
            entry.frozen.save_root.clone()
        };
        let root_lock = self.save_root_lock(&save_root);
        let root_guard = root_lock.read().await;
        let spawn_args = {
            let mut q = self.queue.write().await;
            let Some(entry) = q.entries.get(task_id) else {
                return false;
            };
            if let Some(g) = expected_gen {
                if entry.generation != g {
                    return false;
                }
            }
            if entry.phase != TaskPhase::Settled || entry.has_executor {
                return false;
            }
            let prev_status = entry.snapshot.status;
            if !matches!(
                prev_status,
                TaskStatus::Paused | TaskStatus::Failed | TaskStatus::Cancelled
            ) {
                return false;
            }
            let is_resume = prev_status == TaskStatus::Paused;
            let owners_key = entry.frozen.owners_key.clone();

            // If restarting a Failed/Cancelled entry (including a duplicate conflict), re-compete for ownership.
            if !is_resume {
                if let Some(cur_owner) = q.owners.get(&owners_key) {
                    if cur_owner != task_id {
                        return false;
                    }
                }
                q.owners.insert(owners_key.clone(), task_id.to_string());
            }

            let entry = q.entries.get_mut(task_id).unwrap();
            entry.generation = entry.generation.wrapping_add(1);
            let generation = entry.generation;
            entry.phase = TaskPhase::Running;
            entry.has_executor = true;
            entry.owner_key = Some(owners_key);
            let signal = TaskSignal::new();
            let control = ActiveControl::new(signal.clone());
            entry.control = control;
            entry.snapshot.status = TaskStatus::Queued;
            entry.snapshot.stage_label = if is_resume {
                "等待继续下载".into()
            } else {
                "等待重新开始".into()
            };
            entry.snapshot.error = None;
            entry.snapshot.speed_bytes_per_sec = 0;
            if !is_resume {
                entry.snapshot.downloaded_bytes = 0;
                entry.snapshot.total_bytes = 0;
                entry.snapshot.progress = 0.0;
                entry.snapshot.output_path = None;
                entry.snapshot.content_uri = None;
                entry.snapshot.notice = None;
            }
            let existing_lease = entry.workspace.clone();
            let req = entry.request.clone();
            let frozen = entry.frozen.clone();
            let snap = entry.snapshot.clone();
            QueueState::emit(&self.events_tx, &snap);
            (generation, req, frozen, signal, existing_lease)
        };

        let (generation, req, frozen, signal, existing_lease) = spawn_args;
        // Spawn immediately after releasing the queue lock with ZERO awaits in between.
        let (persisted_tx, persisted_rx) = tokio::sync::oneshot::channel::<()>();
        let manager = self.clone();
        let id = task_id.to_string();
        tokio::spawn(async move {
            manager
                .run_task_guarded(
                    id,
                    generation,
                    req,
                    frozen,
                    signal,
                    existing_lease,
                    Some(persisted_tx),
                )
                .await;
        });
        drop(root_guard);
        let _ = persisted_rx.await;
        true
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_task_guarded(
        &self,
        task_id: String,
        generation: Generation,
        req: DownloadRequest,
        frozen: FrozenRequestParams,
        signal: TaskSignal,
        existing_lease: Option<Arc<WorkspaceLease>>,
        initial_persist_ack: Option<tokio::sync::oneshot::Sender<()>>,
    ) {
        let writers = ActiveWriters::new();
        let active_lease = Arc::new(std::sync::Mutex::new(existing_lease.clone()));
        let mut guard = ExecutorDropGuard {
            manager: self.clone(),
            task_id: task_id.clone(),
            generation,
            signal: signal.clone(),
            writers: writers.clone(),
            active_lease: active_lease.clone(),
            armed: true,
        };
        self.run_task(
            task_id,
            generation,
            req,
            frozen,
            signal,
            existing_lease,
            writers,
            active_lease,
            initial_persist_ack,
        )
        .await;
        guard.armed = false;
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_task(
        &self,
        task_id: String,
        generation: Generation,
        req: DownloadRequest,
        frozen: FrozenRequestParams,
        signal: TaskSignal,
        mut lease: Option<Arc<WorkspaceLease>>,
        writers: ActiveWriters,
        active_lease: Arc<std::sync::Mutex<Option<Arc<WorkspaceLease>>>>,
        initial_persist_ack: Option<tokio::sync::oneshot::Sender<()>>,
    ) {
        // Persist the initial registration BEFORE contending for a concurrency permit, and
        // honor any stop accepted while waiting so cancellation can never orphan this entry.
        if let Some(ack) = initial_persist_ack {
            self.persist_queue_now().await;
            let _ = ack.send(());
        }
        if let Err(stop_err) = signal.check() {
            if matches!(stop_err, BiliError::Paused) {
                self.finish_or_upgrade_pause(
                    &task_id,
                    generation,
                    &signal,
                    &mut permit_none(),
                    &mut lease,
                    &active_lease,
                )
                .await;
            } else {
                self.finish_cancel_and_cleanup(
                    &task_id,
                    generation,
                    &signal,
                    &mut permit_none(),
                    &mut lease,
                    &active_lease,
                )
                .await;
            }
            return;
        }

        // Step 1: Acquire dynamic concurrency permit (always dropped BEFORE notifying settled!).
        let mut permit: Option<ConcurrencyPermit> = match signal.race(self.limiter.acquire()).await
        {
            Ok(p) => Some(p),
            Err(BiliError::Paused) => {
                self.finish_or_upgrade_pause(
                    &task_id,
                    generation,
                    &signal,
                    &mut permit_none(),
                    &mut lease,
                    &active_lease,
                )
                .await;
                return;
            }
            Err(_) => {
                self.finish_cancel_and_cleanup(
                    &task_id,
                    generation,
                    &signal,
                    &mut permit_none(),
                    &mut lease,
                    &active_lease,
                )
                .await;
                return;
            }
        };

        if let Err(stop_err) = signal.check() {
            if matches!(stop_err, BiliError::Paused) {
                self.finish_or_upgrade_pause(
                    &task_id,
                    generation,
                    &signal,
                    &mut permit,
                    &mut lease,
                    &active_lease,
                )
                .await;
            } else {
                self.finish_cancel_and_cleanup(
                    &task_id,
                    generation,
                    &signal,
                    &mut permit,
                    &mut lease,
                    &active_lease,
                )
                .await;
            }
            return;
        }

        // Step 2: Acquire cross-process exclusive file lock if not already held from a paused round.
        if lease.is_none() {
            match WorkspaceLease::acquire(
                frozen.save_root.clone(),
                frozen.request_digest.clone(),
                #[cfg(test)]
                self.test_hooks.inject_lock_error.clone(),
            )
            .await
            {
                Ok(acquired) => {
                    acquired.drain_pending_cleanups_async().await;
                    *active_lease.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some(acquired.clone());
                    self.store_lease_if_active(&task_id, generation, acquired.clone())
                        .await;
                    lease = Some(acquired);
                }
                Err(e) => {
                    #[cfg(test)]
                    if let Some(ref hook) = self.test_hooks.before_lock_fail_settle {
                        hook().await;
                    }
                    self.settle_failure_or_stop(
                        &task_id,
                        generation,
                        &signal,
                        &mut permit,
                        &mut lease,
                        &active_lease,
                        Some(e.into_bili_error().to_string()),
                    )
                    .await;
                    return;
                }
            }
        }

        // Snapshot live config while applying the enqueue-frozen request parameters.
        let live_cfg = self.config.read().await.clone();
        let cfg = frozen.apply_to_config(&live_cfg);

        // Crash-recovery checkpoint: main output was already publicly exported before
        // sidecars/bookkeeping finished. Reuse it instead of exporting a duplicate main file.
        if let Some(mut cp) = self.get_published_main(&task_id, generation).await {
            if !cp.finalized {
                if let Err(stop_err) = signal.check() {
                    if matches!(stop_err, BiliError::Paused) {
                        self.finish_or_upgrade_pause(
                            &task_id,
                            generation,
                            &signal,
                            &mut permit,
                            &mut lease,
                            &active_lease,
                        )
                        .await;
                    } else {
                        self.finish_cancel_and_cleanup(
                            &task_id,
                            generation,
                            &signal,
                            &mut permit,
                            &mut lease,
                            &active_lease,
                        )
                        .await;
                    }
                    return;
                }
                if !self
                    .try_enter_committing(&task_id, generation, &signal)
                    .await
                {
                    if signal.is_cancelled() {
                        self.finish_cancel_and_cleanup(
                            &task_id,
                            generation,
                            &signal,
                            &mut permit,
                            &mut lease,
                            &active_lease,
                        )
                        .await;
                    } else {
                        self.finish_or_upgrade_pause(
                            &task_id,
                            generation,
                            &signal,
                            &mut permit,
                            &mut lease,
                            &active_lease,
                        )
                        .await;
                    }
                    return;
                }
                self.update_committing_stage(&task_id, generation, &signal, "完成最终导出...")
                    .await;
                match self
                    .platform
                    .finalize_prepared_output(
                        cp.output_path.clone(),
                        cp.content_uri.clone(),
                        signal.clone(),
                    )
                    .await
                {
                    Ok(Some(finalized)) => {
                        cp.output_path = finalized.output_path;
                        cp.content_uri = finalized.content_uri;
                        cp.file_size = finalized.file_size;
                        cp.finalized = true;
                        self.record_published_main(&task_id, generation, &signal, cp.clone())
                            .await;
                        self.persist_queue_now().await;
                        let _ = tokio::fs::create_dir_all(&cp.staging_base).await;
                        let sidecar_notice = if req.qn != 800
                            && req.qn != 801
                            && !req.clip.av_id.starts_with("cv")
                            && !req.clip.av_id.starts_with("opus")
                        {
                            self.download_sidecars_no_overwrite(
                                &req.clip,
                                &cp.output_path,
                                &cp.staging_base,
                                &req,
                                &signal,
                            )
                            .await
                        } else {
                            None
                        };
                        self.finalize_committed_outcome(
                            &task_id,
                            generation,
                            &req,
                            &cfg,
                            &frozen,
                            CommittedOutcome {
                                output_path: cp.output_path,
                                file_size: cp.file_size,
                                content_uri: cp.content_uri,
                                real_qn: cp.real_qn,
                                sidecar_notice,
                            },
                            &mut lease,
                            &mut permit,
                            &active_lease,
                        )
                        .await;
                        return;
                    }
                    Ok(None) => {
                        // Finalize could not confirm the row via the normal publish/verify path.
                        // Double-check whether the output is already publicly visible before
                        // treating the checkpoint as missing (avoids duplicate exports).
                        if self
                            .platform
                            .output_exists(cp.output_path.clone(), cp.content_uri.clone())
                            .await
                        {
                            cp.finalized = true;
                            self.record_published_main(&task_id, generation, &signal, cp.clone())
                                .await;
                            self.persist_queue_now().await;
                            let _ = tokio::fs::create_dir_all(&cp.staging_base).await;
                            let sidecar_notice = if req.qn != 800
                                && req.qn != 801
                                && !req.clip.av_id.starts_with("cv")
                                && !req.clip.av_id.starts_with("opus")
                            {
                                self.download_sidecars_no_overwrite(
                                    &req.clip,
                                    &cp.output_path,
                                    &cp.staging_base,
                                    &req,
                                    &signal,
                                )
                                .await
                            } else {
                                None
                            };
                            self.finalize_committed_outcome(
                                &task_id,
                                generation,
                                &req,
                                &cfg,
                                &frozen,
                                CommittedOutcome {
                                    output_path: cp.output_path,
                                    file_size: cp.file_size,
                                    content_uri: cp.content_uri,
                                    real_qn: cp.real_qn,
                                    sidecar_notice,
                                },
                                &mut lease,
                                &mut permit,
                                &active_lease,
                            )
                            .await;
                            return;
                        }
                        // The pending/prepared row is genuinely gone: leave Committing,
                        // clear the stale checkpoint, and fall through to a normal fresh download.
                        {
                            let mut q = self.queue.write().await;
                            if let Some(entry) = q.entries.get_mut(&task_id) {
                                if entry.generation == generation
                                    && entry.control.signal.same_instance(&signal)
                                    && entry.phase == TaskPhase::Committing
                                {
                                    entry.phase = TaskPhase::Running;
                                    entry.published_main = None;
                                }
                            }
                        }
                        self.persist_queue_now().await;
                    }
                    Err(e) => {
                        self.settle_failure_or_stop(
                            &task_id,
                            generation,
                            &signal,
                            &mut permit,
                            &mut lease,
                            &active_lease,
                            Some(e.to_string()),
                        )
                        .await;
                        return;
                    }
                }
            } else if self
                .platform
                .output_exists(cp.output_path.clone(), cp.content_uri.clone())
                .await
            {
                if let Err(stop_err) = signal.check() {
                    if matches!(stop_err, BiliError::Paused) {
                        self.finish_or_upgrade_pause(
                            &task_id,
                            generation,
                            &signal,
                            &mut permit,
                            &mut lease,
                            &active_lease,
                        )
                        .await;
                    } else {
                        self.finish_cancel_and_cleanup(
                            &task_id,
                            generation,
                            &signal,
                            &mut permit,
                            &mut lease,
                            &active_lease,
                        )
                        .await;
                    }
                    return;
                }
                if !self
                    .try_enter_committing(&task_id, generation, &signal)
                    .await
                {
                    if signal.is_cancelled() {
                        self.finish_cancel_and_cleanup(
                            &task_id,
                            generation,
                            &signal,
                            &mut permit,
                            &mut lease,
                            &active_lease,
                        )
                        .await;
                    } else {
                        self.finish_or_upgrade_pause(
                            &task_id,
                            generation,
                            &signal,
                            &mut permit,
                            &mut lease,
                            &active_lease,
                        )
                        .await;
                    }
                    return;
                }
                self.update_committing_stage(&task_id, generation, &signal, "补全附属文件...")
                    .await;
                let _ = tokio::fs::create_dir_all(&cp.staging_base).await;
                let sidecar_notice = if req.qn != 800
                    && req.qn != 801
                    && !req.clip.av_id.starts_with("cv")
                    && !req.clip.av_id.starts_with("opus")
                {
                    self.download_sidecars_no_overwrite(
                        &req.clip,
                        &cp.output_path,
                        &cp.staging_base,
                        &req,
                        &signal,
                    )
                    .await
                } else {
                    None
                };
                self.finalize_committed_outcome(
                    &task_id,
                    generation,
                    &req,
                    &cfg,
                    &frozen,
                    CommittedOutcome {
                        output_path: cp.output_path,
                        file_size: cp.file_size,
                        content_uri: cp.content_uri,
                        real_qn: cp.real_qn,
                        sidecar_notice,
                    },
                    &mut lease,
                    &mut permit,
                    &active_lease,
                )
                .await;
                return;
            } else {
                // Previously exported output is gone: clear the stale checkpoint and download again.
                self.clear_published_main(&task_id, generation).await;
                self.persist_queue_now().await;
            }
        }

        // Step 3: Check existing repo dedup & local file existence (preserving v0.4.0 behavior),
        // ALWAYS respecting pause/cancel accepted while waiting on repo/history locks (A04).
        let record_key = DownloadRepo::make_record(&req.clip.av_id, req.qn, req.clip.page);
        if cfg.use_repo && self.repo.read().await.contains(&record_key) {
            if let Err(stop_err) = signal.check() {
                if matches!(stop_err, BiliError::Paused) {
                    self.finish_or_upgrade_pause(
                        &task_id,
                        generation,
                        &signal,
                        &mut permit,
                        &mut lease,
                        &active_lease,
                    )
                    .await;
                } else {
                    self.finish_cancel_and_cleanup(
                        &task_id,
                        generation,
                        &signal,
                        &mut permit,
                        &mut lease,
                        &active_lease,
                    )
                    .await;
                }
                return;
            }
            if let Some((existing_path, existing_uri)) = self
                .find_existing_downloaded_file(&req.clip, req.qn, frozen.effective_mode, &cfg)
                .await
            {
                // Re-check stop intent before touching workspace or settling Skipped!
                if let Err(stop_err) = signal.check() {
                    if matches!(stop_err, BiliError::Paused) {
                        self.finish_or_upgrade_pause(
                            &task_id,
                            generation,
                            &signal,
                            &mut permit,
                            &mut lease,
                            &active_lease,
                        )
                        .await;
                    } else {
                        self.finish_cancel_and_cleanup(
                            &task_id,
                            generation,
                            &signal,
                            &mut permit,
                            &mut lease,
                            &active_lease,
                        )
                        .await;
                    }
                    return;
                }
                if !self
                    .try_reserve_skipped_if_running(&task_id, generation, &signal)
                    .await
                {
                    if signal.is_cancelled() {
                        self.finish_cancel_and_cleanup(
                            &task_id,
                            generation,
                            &signal,
                            &mut permit,
                            &mut lease,
                            &active_lease,
                        )
                        .await;
                    } else {
                        self.finish_or_upgrade_pause(
                            &task_id,
                            generation,
                            &signal,
                            &mut permit,
                            &mut lease,
                            &active_lease,
                        )
                        .await;
                    }
                    return;
                }
                if let Some(l) = lease.as_ref() {
                    if let Err(e) = l.cleanup_owned_workspace_async().await {
                        tracing::warn!("Dedup skip workspace cleanup failed: {e}");
                    }
                }
                // R2-05: Clear active_lease and drop lease/permit BEFORE settle_skipped notifies waiters!
                *active_lease.lock().unwrap_or_else(|e| e.into_inner()) = None;
                drop(lease.take());
                drop(permit.take());
                self.settle_skipped(&task_id, generation, existing_path, existing_uri)
                    .await;
                return;
            }
            let hist_guard = self.history.clone().read_owned().await;
            let av_id_q = req.clip.av_id.clone();
            let page_q = req.clip.page;
            let qn_q = req.qn;
            let strict_q = cfg.repo_definition_strict_mode;
            let (history_matches, hist_at_capacity) = tokio::task::spawn_blocking(move || {
                let matches = hist_guard.find_matching(&av_id_q, page_q, qn_q, strict_q);
                let at_cap = hist_guard.count() >= crate::history::MAX_HISTORY_ENTRIES;
                (matches, at_cap)
            })
            .await
            .unwrap_or_else(|_| (Vec::new(), true));
            let mut any_file_still_exists = false;
            for entry in &history_matches {
                if self
                    .platform
                    .output_exists(entry.output_path.clone(), entry.content_uri.clone())
                    .await
                {
                    any_file_still_exists = true;
                    break;
                }
            }
            // Do not evict a repo dedup record simply because history.json hit its 2000-entry cap.
            if !any_file_still_exists && !(history_matches.is_empty() && hist_at_capacity) {
                let repo_guard = self.repo.clone().read_owned().await;
                let rk = record_key.clone();
                let _ = tokio::task::spawn_blocking(move || repo_guard.remove_record(&rk)).await;
            }
        }

        let max_attempts = cfg.max_fail_retry + 1;
        let mut last_err = None;

        for attempt in 1..=max_attempts {
            if let Err(stop_err) = signal.check() {
                if matches!(stop_err, BiliError::Paused) {
                    self.finish_or_upgrade_pause(
                        &task_id,
                        generation,
                        &signal,
                        &mut permit,
                        &mut lease,
                        &active_lease,
                    )
                    .await;
                } else {
                    self.finish_cancel_and_cleanup(
                        &task_id,
                        generation,
                        &signal,
                        &mut permit,
                        &mut lease,
                        &active_lease,
                    )
                    .await;
                }
                return;
            }

            let step_res = {
                let lease_ref = lease.as_ref().unwrap();
                self.execute_once(
                    &task_id,
                    generation,
                    &req,
                    &cfg,
                    frozen.effective_format,
                    frozen.effective_mode,
                    &signal,
                    lease_ref,
                    &writers,
                )
                .await
            };

            match step_res {
                Ok(committed) => {
                    self.finalize_committed_outcome(
                        &task_id,
                        generation,
                        &req,
                        &cfg,
                        &frozen,
                        committed,
                        &mut lease,
                        &mut permit,
                        &active_lease,
                    )
                    .await;
                    return;
                }
                Err(BiliError::Paused) => {
                    self.finish_or_upgrade_pause(
                        &task_id,
                        generation,
                        &signal,
                        &mut permit,
                        &mut lease,
                        &active_lease,
                    )
                    .await;
                    return;
                }
                Err(BiliError::Cancelled) => {
                    self.finish_cancel_and_cleanup(
                        &task_id,
                        generation,
                        &signal,
                        &mut permit,
                        &mut lease,
                        &active_lease,
                    )
                    .await;
                    return;
                }
                Err(e) => {
                    // Once we entered TaskPhase::Committing, publish/finalize errors MUST NOT
                    // re-enter the outer download retry loop (where a second `try_enter_committing`
                    // would return false and mis-settle as Paused, swallowing the original error).
                    if self.is_in_committing(&task_id, generation).await {
                        last_err = Some(e.to_string());
                        break;
                    }
                    // A04: Stop intent accepted during a failing attempt wins over Failed.
                    if let Err(stop_err) = signal.check() {
                        if matches!(stop_err, BiliError::Paused) {
                            self.finish_or_upgrade_pause(
                                &task_id,
                                generation,
                                &signal,
                                &mut permit,
                                &mut lease,
                                &active_lease,
                            )
                            .await;
                        } else {
                            self.finish_cancel_and_cleanup(
                                &task_id,
                                generation,
                                &signal,
                                &mut permit,
                                &mut lease,
                                &active_lease,
                            )
                            .await;
                        }
                        return;
                    }
                    let retryable = is_retryable_download_error(&e);
                    let err_msg = e.to_string();
                    last_err = Some(err_msg.clone());
                    if retryable && attempt < max_attempts {
                        self.update_entry_if_running(&task_id, generation, &signal, |t| {
                            t.stage_label = format!("重试中 ({attempt}/{})", cfg.max_fail_retry);
                            t.error = Some(err_msg);
                            t.speed_bytes_per_sec = 0;
                        })
                        .await;
                        if let Err(sig_err) = signal
                            .race(tokio::time::sleep(Duration::from_secs(1)))
                            .await
                        {
                            if matches!(sig_err, BiliError::Paused) && !signal.is_cancelled() {
                                self.finish_or_upgrade_pause(
                                    &task_id,
                                    generation,
                                    &signal,
                                    &mut permit,
                                    &mut lease,
                                    &active_lease,
                                )
                                .await;
                            } else {
                                self.finish_cancel_and_cleanup(
                                    &task_id,
                                    generation,
                                    &signal,
                                    &mut permit,
                                    &mut lease,
                                    &active_lease,
                                )
                                .await;
                            }
                            return;
                        }
                    } else {
                        break;
                    }
                }
            }
        }

        #[cfg(test)]
        if let Some(ref hook) = self.test_hooks.before_lock_fail_settle {
            hook().await;
        }
        self.settle_failure_or_stop(
            &task_id,
            generation,
            &signal,
            &mut permit,
            &mut lease,
            &active_lease,
            last_err,
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn finalize_committed_outcome(
        &self,
        task_id: &str,
        generation: Generation,
        req: &DownloadRequest,
        cfg: &AppConfig,
        frozen: &FrozenRequestParams,
        committed: CommittedOutcome,
        lease: &mut Option<Arc<WorkspaceLease>>,
        permit: &mut Option<ConcurrencyPermit>,
        active_lease: &Arc<std::sync::Mutex<Option<Arc<WorkspaceLease>>>>,
    ) {
        let CommittedOutcome {
            output_path,
            file_size,
            content_uri,
            real_qn,
            sidecar_notice,
        } = committed;
        // Main file is ALREADY atomically committed! Never roll back or re-run main media.
        if cfg.save_to_repo {
            let done_record = DownloadRepo::make_record(&req.clip.av_id, real_qn, req.clip.page);
            let repo_guard = self.repo.clone().read_owned().await;
            let _ =
                tokio::task::spawn_blocking(move || repo_guard.insert_and_save(&done_record)).await;
        }
        if cfg.thumb_up_after_download && req.clip.av_id.starts_with("BV") {
            let _ = self.client.like_video(&req.clip.av_id).await;
        }
        let out_str = output_path.clone();
        {
            let hist_guard = self.history.clone().read_owned().await;
            let av_id_h = req.clip.av_id.clone();
            let cid_h = req.clip.cid;
            let page_h = req.clip.page;
            let av_title_h = req.clip.av_title.clone();
            let title_h = req.clip.title.clone();
            let up_name_h = req.clip.up_name.clone();
            let out_h = out_str.clone();
            let uri_h = content_uri.clone();
            let mode_h = Some(frozen.effective_mode);
            let _ = tokio::task::spawn_blocking(move || {
                hist_guard.record_full(
                    &av_id_h,
                    cid_h,
                    page_h,
                    &av_title_h,
                    &title_h,
                    &up_name_h,
                    real_qn,
                    &out_h,
                    file_size,
                    uri_h,
                    mode_h,
                )
            })
            .await;
        }
        #[cfg(test)]
        if let Some(ref counter) = self.test_hooks.side_effect_counter {
            counter.fetch_add(1, Ordering::SeqCst);
        }

        // Cleanup owned workspace after successful commit (failure must NOT undo Completed!).
        let mut final_notice = sidecar_notice;
        if let Some(l) = lease.as_ref() {
            if let Err(e) = l.cleanup_owned_workspace_async().await {
                let warn = format!("临时目录清理失败（成品已保存）: {e}");
                tracing::warn!("{warn}");
                final_notice = match final_notice {
                    Some(prev) => Some(format!("{prev}；{warn}")),
                    None => Some(warn),
                };
            }
        }
        *active_lease.lock().unwrap_or_else(|e| e.into_inner()) = None;
        drop(lease.take());
        drop(permit.take());

        self.settle_completed(
            task_id,
            generation,
            real_qn,
            out_str.clone(),
            content_uri,
            final_notice,
        )
        .await;

        if cfg.push_enabled {
            if let Some(ref webhook) = cfg.push_webhook_url {
                if let Ok(http) = build_webhook_client(cfg.proxy_url.as_deref()) {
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
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_or_upgrade_pause(
        &self,
        task_id: &str,
        generation: Generation,
        signal: &TaskSignal,
        permit: &mut Option<ConcurrencyPermit>,
        lease: &mut Option<Arc<WorkspaceLease>>,
        active_lease: &Arc<std::sync::Mutex<Option<Arc<WorkspaceLease>>>>,
    ) {
        // Check atomically under QueueState write lock whether cancel already upgraded this pause!
        let mut pause_notify: Option<(ActiveControl, DownloadTaskSnapshot)> = None;
        let upgraded_to_cancel = {
            let mut q = self.queue.write().await;
            let Some(entry) = q.entries.get_mut(task_id) else {
                drop(permit.take());
                return;
            };
            if entry.generation != generation
                || !entry.control.signal.same_instance(signal)
                || entry.phase == TaskPhase::Settled
            {
                drop(permit.take());
                return;
            }
            if entry.phase == TaskPhase::Cancelling || signal.is_cancelled() {
                true
            } else {
                // Release concurrency permit BEFORE notifying settled waiters!
                drop(permit.take());
                entry.phase = TaskPhase::Settled;
                entry.has_executor = false;
                entry.workspace = lease.clone();
                entry.snapshot.status = TaskStatus::Paused;
                entry.snapshot.stage_label = "已暂停（保留断点）".into();
                entry.snapshot.speed_bytes_per_sec = 0;
                let snap = entry.snapshot.clone();
                let ctrl = entry.control.clone();
                QueueState::emit(&self.events_tx, &snap);
                pause_notify = Some((ctrl, snap));
                false
            }
        };
        if upgraded_to_cancel {
            self.finish_cancel_and_cleanup(
                task_id,
                generation,
                signal,
                permit,
                lease,
                active_lease,
            )
            .await;
        } else {
            self.persist_queue_now().await;
            if let Some((ctrl, snap)) = pause_notify {
                ctrl.notify_settled(snap);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_cancel_and_cleanup(
        &self,
        task_id: &str,
        generation: Generation,
        signal: &TaskSignal,
        permit: &mut Option<ConcurrencyPermit>,
        lease: &mut Option<Arc<WorkspaceLease>>,
        active_lease: &Arc<std::sync::Mutex<Option<Arc<WorkspaceLease>>>>,
    ) {
        let mut cleanup_err: Option<String> = None;
        if let Some(l) = lease.as_ref() {
            if let Err(e) = l.cleanup_owned_workspace_async().await {
                cleanup_err = Some(format!("取消清理临时工作区失败: {e}"));
            }
        }
        // Release ALL task-held WorkspaceLease refs & concurrency permit before waking any settled waiter (A07 / R2-05).
        *active_lease.lock().unwrap_or_else(|e| e.into_inner()) = None;
        drop(lease.take());
        drop(permit.take());

        let mut pending_discard_uri: Option<String> = None;
        let cancel_notify = {
            let mut q = self.queue.write().await;
            let mut notify = None;
            if let Some(entry) = q.entries.get_mut(task_id) {
                if entry.generation == generation
                    && entry.control.signal.same_instance(signal)
                    && entry.phase != TaskPhase::Settled
                {
                    entry.phase = TaskPhase::Settled;
                    entry.has_executor = false;
                    entry.workspace = None;
                    if let Some(cp) = entry.published_main.as_ref() {
                        if !cp.finalized {
                            pending_discard_uri = cp.content_uri.clone();
                        }
                    }
                    entry.published_main = None;
                    entry.snapshot.speed_bytes_per_sec = 0;
                    if let Some(err) = cleanup_err {
                        entry.snapshot.status = TaskStatus::Failed;
                        entry.snapshot.stage_label = "取消清理失败".into();
                        entry.snapshot.error = Some(err);
                    } else {
                        entry.snapshot.status = TaskStatus::Cancelled;
                        entry.snapshot.stage_label = "已取消".into();
                    }
                    let snap = entry.snapshot.clone();
                    let ctrl = entry.control.clone();
                    q.release_owner(task_id);
                    QueueState::emit(&self.events_tx, &snap);
                    notify = Some((ctrl, snap));
                }
            }
            notify
        };
        if let Some(uri) = pending_discard_uri {
            self.platform.discard_prepared_output(uri).await;
        }
        self.persist_queue_now().await;
        if let Some((ctrl, snap)) = cancel_notify {
            ctrl.notify_settled(snap);
        }
    }

    async fn try_reserve_skipped_if_running(
        &self,
        task_id: &str,
        generation: Generation,
        signal: &TaskSignal,
    ) -> bool {
        let mut q = self.queue.write().await;
        let Some(entry) = q.entries.get_mut(task_id) else {
            return false;
        };
        if entry.generation != generation
            || entry.phase != TaskPhase::Running
            || !entry.control.signal.same_instance(signal)
            || signal.is_paused()
            || signal.is_cancelled()
        {
            return false;
        }
        entry.phase = TaskPhase::Committing;
        entry.snapshot.stage_label = "校验已存在文件...".into();
        true
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_once(
        &self,
        task_id: &str,
        generation: Generation,
        req: &DownloadRequest,
        cfg: &AppConfig,
        format: DownloadFormat,
        mode: DownloadMode,
        signal: &TaskSignal,
        lease: &Arc<WorkspaceLease>,
        writers: &ActiveWriters,
    ) -> Result<CommittedOutcome> {
        self.update_entry_if_running(task_id, generation, signal, |t| {
            t.status = TaskStatus::Resolving;
            t.stage_label = "解析流地址".into();
        })
        .await;

        let resolved: ResolvedMediaWithMeta = {
            let stream_policy = self.platform.stream_policy();
            #[cfg(test)]
            if let Some(ref ov) = self.test_hooks.resolve_override {
                signal.check()?;
                signal.race(ov(&req.clip, req.qn, format, mode)).await??
            } else {
                signal
                    .race(resolve_media_with_meta_and_policy(
                        &self.client,
                        &req.clip,
                        req.qn,
                        format,
                        mode,
                        &stream_policy,
                    ))
                    .await??
            }
            #[cfg(not(test))]
            {
                signal
                    .race(resolve_media_with_meta_and_policy(
                        &self.client,
                        &req.clip,
                        req.qn,
                        format,
                        mode,
                        &stream_policy,
                    ))
                    .await??
            }
        };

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

        let (mut staging, base, stem, ext, real_qn) = match resolved.media {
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
                let (base, stem) = resolve_base_and_stem(&save_dir, &rel);
                tokio::fs::create_dir_all(&base).await?;

                let notice = downgrade_notice(real_qn);
                signal.check()?;
                self.update_entry_if_running(task_id, generation, signal, |t| {
                    t.status = TaskStatus::Downloading;
                    t.stage_label = "连接视频节点".into();
                    t.real_qn = real_qn;
                    t.notice = notice;
                    t.error = None;
                })
                .await;

                let video_id = MediaIdentity {
                    av_id: req.clip.av_id.clone(),
                    cid: req.clip.cid,
                    page: req.clip.page,
                    real_qn,
                    mode,
                    stream_kind: "dash_video".into(),
                    track_id: resolved.video_meta.track_id.clone(),
                    codec: resolved.video_meta.codec.clone(),
                    segment_index: 0,
                    total_segments: 1,
                };
                let audio_id = MediaIdentity {
                    av_id: req.clip.av_id.clone(),
                    cid: req.clip.cid,
                    page: req.clip.page,
                    real_qn,
                    mode,
                    stream_kind: "dash_audio".into(),
                    track_id: resolved.audio_meta.track_id.clone(),
                    codec: resolved.audio_meta.codec.clone(),
                    segment_index: 0,
                    total_segments: 1,
                };

                let mut staging = StagingFile::create_exclusive(&base, ext)?;
                match (!video_urls.is_empty(), !audio_urls.is_empty()) {
                    (true, true) => {
                        let v_ctx = TransferCtx {
                            task_id: task_id.to_string(),
                            generation,
                            av_id: req.clip.av_id.clone(),
                            stage_label: "下载视频流".into(),
                            cfg,
                            signal,
                            lease,
                            writers,
                        };
                        let (video_assembled, _) = self
                            .download_stream_with_fallback(&v_ctx, &video_urls, &video_id, None)
                            .await?;

                        let a_ctx = TransferCtx {
                            task_id: task_id.to_string(),
                            generation,
                            av_id: req.clip.av_id.clone(),
                            stage_label: "下载音频流".into(),
                            cfg,
                            signal,
                            lease,
                            writers,
                        };
                        let (audio_assembled, _) = self
                            .download_stream_with_fallback(&a_ctx, &audio_urls, &audio_id, None)
                            .await?;

                        signal.check()?;
                        let mux_label = self.platform.mux_stage_label(MuxKind::VideoAudio);
                        self.update_entry_if_running(task_id, generation, signal, |t| {
                            t.status = TaskStatus::Muxing;
                            t.stage_label = mux_label.into();
                            t.speed_bytes_per_sec = 0;
                        })
                        .await;

                        let mux_fut = self.platform.mux_video_audio(
                            cfg.ffmpeg_path.clone(),
                            video_assembled,
                            audio_assembled,
                            staging.path.clone(),
                            signal.clone(),
                            Box::new(writers.enter()) as Box<dyn Send + 'static>,
                        );
                        #[cfg(test)]
                        {
                            if let Some(ref hook) = self.test_hooks.panic_during_mux {
                                let h = hook.clone();
                                tokio::select! {
                                    res = mux_fut => {
                                        res?;
                                    }
                                    _ = h() => {
                                        panic!("injected executor panic during ffmpeg mux");
                                    }
                                }
                            } else {
                                mux_fut.await?;
                            }
                        }
                        #[cfg(not(test))]
                        mux_fut.await?;
                    }
                    (true, false) => {
                        let v_ctx = TransferCtx {
                            task_id: task_id.to_string(),
                            generation,
                            av_id: req.clip.av_id.clone(),
                            stage_label: "下载视频流".into(),
                            cfg,
                            signal,
                            lease,
                            writers,
                        };
                        let (video_assembled, _) = self
                            .download_stream_with_fallback(&v_ctx, &video_urls, &video_id, None)
                            .await?;
                        signal.check()?;
                        let mux_label = self.platform.mux_stage_label(MuxKind::VideoOnly);
                        self.update_entry_if_running(task_id, generation, signal, |t| {
                            t.status = TaskStatus::Muxing;
                            t.stage_label = mux_label.into();
                            t.speed_bytes_per_sec = 0;
                        })
                        .await;
                        self.platform
                            .remux_single(
                                cfg.ffmpeg_path.clone(),
                                video_assembled,
                                staging.path.clone(),
                                false,
                                signal.clone(),
                                Box::new(writers.enter()) as Box<dyn Send + 'static>,
                            )
                            .await?;
                    }
                    (false, true) => {
                        let a_ctx = TransferCtx {
                            task_id: task_id.to_string(),
                            generation,
                            av_id: req.clip.av_id.clone(),
                            stage_label: "下载音频流".into(),
                            cfg,
                            signal,
                            lease,
                            writers,
                        };
                        let (audio_assembled, _) = self
                            .download_stream_with_fallback(&a_ctx, &audio_urls, &audio_id, None)
                            .await?;
                        signal.check()?;
                        let mux_label = self.platform.mux_stage_label(MuxKind::AudioOnly);
                        self.update_entry_if_running(task_id, generation, signal, |t| {
                            t.status = TaskStatus::Muxing;
                            t.stage_label = mux_label.into();
                            t.speed_bytes_per_sec = 0;
                        })
                        .await;
                        self.platform
                            .remux_single(
                                cfg.ffmpeg_path.clone(),
                                audio_assembled,
                                staging.path.clone(),
                                true,
                                signal.clone(),
                                Box::new(writers.enter()) as Box<dyn Send + 'static>,
                            )
                            .await?;
                    }
                    (false, false) => {
                        staging.remove_now();
                        return Err(BiliError::Other("Empty DASH stream URLs".into()));
                    }
                }
                (staging, base, stem, ext.to_string(), real_qn)
            }

            ResolvedMedia::Direct {
                urls,
                extension,
                real_qn,
            } => {
                let rel = format_clip_name(&req.clip, real_qn, cfg);
                let (base, stem) = resolve_base_and_stem(&save_dir, &rel);
                tokio::fs::create_dir_all(&base).await?;

                let notice = downgrade_notice(real_qn);
                signal.check()?;
                self.update_entry_if_running(task_id, generation, signal, |t| {
                    t.status = TaskStatus::Downloading;
                    t.real_qn = real_qn;
                    t.notice = notice;
                })
                .await;

                let staging = StagingFile::create_exclusive(&base, &extension)?;
                if urls.len() == 1 {
                    let id = MediaIdentity {
                        av_id: req.clip.av_id.clone(),
                        cid: req.clip.cid,
                        page: req.clip.page,
                        real_qn,
                        mode,
                        stream_kind: "direct".into(),
                        track_id: resolved.video_meta.track_id.clone(),
                        codec: resolved.video_meta.codec.clone(),
                        segment_index: 0,
                        total_segments: 1,
                    };
                    let ctx = TransferCtx {
                        task_id: task_id.to_string(),
                        generation,
                        av_id: req.clip.av_id.clone(),
                        stage_label: "下载媒体文件".into(),
                        cfg,
                        signal,
                        lease,
                        writers,
                    };
                    let (assembled, _) = self
                        .download_stream_with_fallback(&ctx, &urls, &id, None)
                        .await?;
                    copy_file_cancellable(&assembled, &staging.path, signal).await?;
                } else {
                    let total_segs = urls.len();
                    let mut assembled_segs = Vec::with_capacity(total_segs);
                    for (i, u) in urls.iter().enumerate() {
                        let id = MediaIdentity {
                            av_id: req.clip.av_id.clone(),
                            cid: req.clip.cid,
                            page: req.clip.page,
                            real_qn,
                            mode,
                            stream_kind: "direct_segment".into(),
                            track_id: resolved.video_meta.track_id.clone(),
                            codec: resolved.video_meta.codec.clone(),
                            segment_index: i,
                            total_segments: total_segs,
                        };
                        let ctx = TransferCtx {
                            task_id: task_id.to_string(),
                            generation,
                            av_id: req.clip.av_id.clone(),
                            stage_label: format!("下载分段 {}/{}", i + 1, total_segs),
                            cfg,
                            signal,
                            lease,
                            writers,
                        };
                        // IMPORTANT: Direct multi-segment URLs are sequential parts, NOT backup mirrors!
                        let (seg_assembled, _) = self
                            .download_stream_with_fallback(&ctx, std::slice::from_ref(u), &id, None)
                            .await?;
                        assembled_segs.push(seg_assembled);
                    }
                    signal.check()?;
                    let mux_label = self.platform.mux_stage_label(MuxKind::ConcatSegments);
                    self.update_entry_if_running(task_id, generation, signal, |t| {
                        t.status = TaskStatus::Muxing;
                        t.stage_label = mux_label.into();
                        t.speed_bytes_per_sec = 0;
                    })
                    .await;
                    self.platform
                        .concat_segments(
                            cfg.ffmpeg_path.clone(),
                            assembled_segs,
                            staging.path.clone(),
                            signal.clone(),
                            Box::new(writers.enter()) as Box<dyn Send + 'static>,
                        )
                        .await?;
                }
                (staging, base, stem, extension, real_qn)
            }

            ResolvedMedia::Audio {
                url,
                extension,
                real_qn,
            } => {
                let rel = format_clip_name(&req.clip, real_qn, cfg);
                let (base, stem) = resolve_base_and_stem(&save_dir, &rel);
                tokio::fs::create_dir_all(&base).await?;

                let notice = downgrade_notice(real_qn);
                signal.check()?;
                self.update_entry_if_running(task_id, generation, signal, |t| {
                    t.status = TaskStatus::Downloading;
                    t.real_qn = real_qn;
                    t.notice = notice;
                })
                .await;

                let staging = StagingFile::create_exclusive(&base, &extension)?;
                let id = MediaIdentity {
                    av_id: req.clip.av_id.clone(),
                    cid: req.clip.cid,
                    page: req.clip.page,
                    real_qn,
                    mode,
                    stream_kind: "audio".into(),
                    track_id: resolved.audio_meta.track_id.clone(),
                    codec: resolved.audio_meta.codec.clone(),
                    segment_index: 0,
                    total_segments: 1,
                };
                let ctx = TransferCtx {
                    task_id: task_id.to_string(),
                    generation,
                    av_id: req.clip.av_id.clone(),
                    stage_label: "下载音频".into(),
                    cfg,
                    signal,
                    lease,
                    writers,
                };
                let (assembled, _) = self
                    .download_stream_with_fallback(&ctx, &[url], &id, None)
                    .await?;
                copy_file_cancellable(&assembled, &staging.path, signal).await?;
                (staging, base, stem, extension, real_qn)
            }

            ResolvedMedia::Subtitle { url, lang } => {
                let safe_lang = sanitize_subtitle_lang(&lang);
                let rel = format_clip_name(&req.clip, 800, cfg);
                let ext = format!(".{safe_lang}.srt");
                let (base, stem) = resolve_base_and_stem(&save_dir, &rel);
                tokio::fs::create_dir_all(&base).await?;
                let staging =
                    StagingFile::create_exclusive_async(base.clone(), ext.clone()).await?;
                // R2-02: Separate cancellable network fetch from non-abortable local disk write.
                let srt = signal.race(self.fetch_subtitle_srt(&url)).await??;
                signal.check()?;
                tokio::fs::write(&staging.path, srt.as_bytes()).await?;
                signal.check()?;
                (staging, base, stem, ext, 800)
            }

            ResolvedMedia::Danmaku { url } => {
                let rel = format_clip_name(&req.clip, 801, cfg);
                let (base, stem) = resolve_base_and_stem(&save_dir, &rel);
                tokio::fs::create_dir_all(&base).await?;
                let staging =
                    StagingFile::create_exclusive_async(base.clone(), ".ass".to_string()).await?;
                // R2-02: Separate cancellable network fetch from non-abortable local disk write.
                let xml = signal.race(self.fetch_danmaku_xml(&url)).await??;
                signal.check()?;
                let sp = staging.path.clone();
                tokio::task::spawn_blocking(move || write_danmaku_ass_file(&xml, &sp, 1920, 1080))
                    .await
                    .map_err(|e| BiliError::Other(format!("生成弹幕 ASS 任务异常: {e}")))??;
                signal.check()?;
                (staging, base, stem, ".ass".to_string(), 801)
            }

            ResolvedMedia::Cover { url } => {
                let ext = guess_image_extension(&url).to_string();
                let rel = format_clip_name(&req.clip, req.qn, cfg);
                let (base, stem) = resolve_base_and_stem(&save_dir, &rel);
                tokio::fs::create_dir_all(&base).await?;
                signal.check()?;
                self.update_entry_if_running(task_id, generation, signal, |t| {
                    t.status = TaskStatus::Downloading;
                    t.stage_label = "下载图片".into();
                })
                .await;
                let staging = StagingFile::create_exclusive(&base, &ext)?;
                // R2-02: Separate cancellable network fetch from non-abortable local disk write.
                let bytes = signal
                    .race(self.fetch_raw_bytes(&url, &req.clip.av_id))
                    .await??;
                signal.check()?;
                tokio::fs::write(&staging.path, bytes).await?;
                signal.check()?;
                (staging, base, stem, ext, req.qn)
            }
        };

        // A05: Reject zero-byte main output BEFORE entering Committing (never install/record/notify!).
        if let Err(e) = verify_staging_non_empty(&staging.path) {
            staging.remove_now();
            return Err(e);
        }

        // Optional deterministic hook right BEFORE entering Committing (used by F08 tests).
        #[cfg(test)]
        if let Some(ref hook) = self.test_hooks.before_commit {
            hook().await;
        }

        // Atomic decision point: either stop wins (no commit!) or Committing wins (stops rejected!).
        if !self.try_enter_committing(task_id, generation, signal).await {
            staging.remove_now();
            return Err(if signal.is_cancelled() {
                BiliError::Cancelled
            } else {
                BiliError::Paused
            });
        }

        if let Some(label) = self.platform.publish_stage_label() {
            self.update_committing_stage(task_id, generation, signal, label)
                .await;
        }

        #[cfg(test)]
        if let Some(ref notify) = self.test_hooks.commit_entered_notify {
            notify.notify_one();
        }
        #[cfg(test)]
        if let Some(ref hook) = self.test_hooks.after_commit {
            hook().await;
        }

        // Publish the finished staging file through the platform abstraction.
        // Desktop uses non-overwriting atomic hard-link commit; Android may export
        // to MediaStore while `StagingFile` Drop cleans up the private staging file.
        let publish_req = PublishRequest {
            staging_path: staging.path.clone(),
            target_base_dir: base.clone(),
            stem: stem.clone(),
            extension: ext.clone(),
            auto_number_when_exists: cfg.auto_number_when_exists,
            is_sidecar: false,
        };
        let published: PublishedOutput = if let Some(prepared) = self
            .platform
            .prepare_publish_output(publish_req.clone(), signal.clone())
            .await?
        {
            let pending_cp = PublishedMainCheckpoint {
                output_path: prepared.output_path.clone(),
                content_uri: prepared.content_uri.clone(),
                file_size: prepared.file_size,
                real_qn,
                staging_base: base.clone(),
                finalized: false,
            };
            self.record_published_main(task_id, generation, signal, pending_cp)
                .await;
            if let Err(err) = self.persist_queue_strict().await {
                self.clear_published_main(task_id, generation).await;
                if let Some(uri) = prepared.content_uri.clone() {
                    self.platform.discard_prepared_output(uri).await;
                }
                drop(staging);
                return Err(BiliError::Other(format!(
                    "持久化导出检查点失败，已回滚待发布文件: {err}"
                )));
            }
            #[cfg(test)]
            if let Some(ref hook) = self.test_hooks.before_finalize_publish {
                hook().await;
            }
            let finalized = match self
                .platform
                .finalize_prepared_output(
                    prepared.output_path.clone(),
                    prepared.content_uri.clone(),
                    signal.clone(),
                )
                .await?
            {
                Some(finalized) => finalized,
                None => {
                    // Keep the pending checkpoint intact so a retry/restart can re-verify or
                    // finalize the original content_uri instead of leaking the pending row.
                    return Err(BiliError::Other(
                        "待发布文件校验暂时失败，保留检查点以供重试核实".into(),
                    ));
                }
            };
            #[cfg(test)]
            if let Some(ref hook) = self.test_hooks.after_finalize_publish {
                hook().await;
            }
            let final_cp = PublishedMainCheckpoint {
                output_path: finalized.output_path.clone(),
                content_uri: finalized.content_uri.clone(),
                file_size: finalized.file_size,
                real_qn,
                staging_base: base.clone(),
                finalized: true,
            };
            self.record_published_main(task_id, generation, signal, final_cp)
                .await;
            self.persist_queue_now().await;
            drop(staging);
            finalized
        } else {
            let published: PublishedOutput = self
                .platform
                .publish_output(publish_req, signal.clone())
                .await?;
            drop(staging);

            // Persist the publicly exported main output BEFORE downloading sidecars so an abrupt
            // exit during the sidecar/bookkeeping window can resume without re-exporting a duplicate.
            let checkpoint = PublishedMainCheckpoint {
                output_path: published.output_path.clone(),
                content_uri: published.content_uri.clone(),
                file_size: published.file_size,
                real_qn,
                staging_base: base.clone(),
                finalized: true,
            };
            self.record_published_main(task_id, generation, signal, checkpoint)
                .await;
            self.persist_queue_now().await;
            published
        };
        #[cfg(test)]
        if let Some(ref hook) = self.test_hooks.before_sidecars {
            hook().await;
        }

        // Sidecars also stage exclusively and commit without overwrite; failures never roll back main media.
        let sidecar_notice = if req.qn != 800
            && req.qn != 801
            && !req.clip.av_id.starts_with("cv")
            && !req.clip.av_id.starts_with("opus")
        {
            self.download_sidecars_no_overwrite(
                &req.clip,
                &published.output_path,
                &base,
                req,
                signal,
            )
            .await
        } else {
            None
        };

        Ok(CommittedOutcome {
            output_path: published.output_path,
            file_size: published.file_size,
            content_uri: published.content_uri,
            real_qn,
            sidecar_notice,
        })
    }

    async fn download_sidecars_no_overwrite(
        &self,
        clip: &ClipInfo,
        video_output: &str,
        staging_base: &Path,
        req: &DownloadRequest,
        signal: &TaskSignal,
    ) -> Option<String> {
        let mut warnings = Vec::new();
        let video_path = Path::new(video_output);
        let parent = video_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let stem = video_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("video")
            .to_string();

        if req.download_danmaku && clip.cid > 0 {
            let url = format!("https://api.bilibili.com/x/v1/dm/list.so?oid={}", clip.cid);
            match StagingFile::create_exclusive(staging_base, ".ass") {
                Ok(staging) => match self.download_danmaku_to_ass(&url, &staging.path).await {
                    Ok(()) => {
                        if let Err(e) = self
                            .publish_sidecar(&staging, parent, &stem, ".ass", signal)
                            .await
                        {
                            warnings.push(format!("弹幕未写入: {e}"));
                        }
                    }
                    Err(e) => warnings.push(format!("弹幕获取失败: {e}")),
                },
                Err(e) => warnings.push(format!("弹幕暂存失败: {e}")),
            }
        }
        if req.download_subtitle && clip.av_id.starts_with("BV") {
            match crate::parsers::video::resolve_subtitle(&self.client, &clip.av_id, clip.cid)
                .await
                .map(ResolvedMediaWithMeta::plain)
            {
                Ok(ResolvedMediaWithMeta {
                    media: ResolvedMedia::Subtitle { url, lang },
                    ..
                }) => {
                    let safe_lang = sanitize_subtitle_lang(&lang);
                    let ext = format!(".{safe_lang}.srt");
                    match StagingFile::create_exclusive_async(
                        staging_base.to_path_buf(),
                        ext.clone(),
                    )
                    .await
                    {
                        Ok(staging) => {
                            match self.download_subtitle_to_srt(&url, &staging.path).await {
                                Ok(()) => {
                                    if let Err(e) = self
                                        .publish_sidecar(&staging, parent, &stem, &ext, signal)
                                        .await
                                    {
                                        warnings.push(format!("字幕未写入: {e}"));
                                    }
                                }
                                Err(e) => warnings.push(format!("字幕下载失败: {e}")),
                            }
                        }
                        Err(e) => warnings.push(format!("字幕暂存失败: {e}")),
                    }
                }
                Ok(_) => {}
                Err(e) => warnings.push(format!("字幕未获取: {e}")),
            }
        }
        if req.download_cover && !clip.pic_preview.is_empty() {
            match StagingFile::create_exclusive(staging_base, ".jpg") {
                Ok(staging) => match self
                    .download_raw_bytes_to_file(&clip.pic_preview, &clip.av_id, &staging.path)
                    .await
                {
                    Ok(()) => {
                        if let Err(e) = self
                            .publish_sidecar(&staging, parent, &stem, ".jpg", signal)
                            .await
                        {
                            warnings.push(format!("封面未写入: {e}"));
                        }
                    }
                    Err(e) => warnings.push(format!("封面下载失败: {e}")),
                },
                Err(e) => warnings.push(format!("封面暂存失败: {e}")),
            }
        }

        if warnings.is_empty() {
            None
        } else {
            Some(warnings.join("；"))
        }
    }

    async fn publish_sidecar(
        &self,
        staging: &StagingFile,
        target_base_dir: &Path,
        stem: &str,
        extension: &str,
        signal: &TaskSignal,
    ) -> Result<()> {
        self.platform
            .publish_output(
                PublishRequest {
                    staging_path: staging.path.clone(),
                    target_base_dir: target_base_dir.to_path_buf(),
                    stem: stem.to_string(),
                    extension: extension.to_string(),
                    auto_number_when_exists: false,
                    is_sidecar: true,
                },
                signal.clone(),
            )
            .await
            .map(|_| ())
    }

    async fn fetch_subtitle_srt(&self, url: &str) -> Result<String> {
        let json_str = self
            .client
            .get_public_text(url, "https://www.bilibili.com/")
            .await?;
        subtitle_json_to_srt(&json_str)
    }

    async fn download_subtitle_to_srt(&self, url: &str, dst: &Path) -> Result<()> {
        let srt = self.fetch_subtitle_srt(url).await?;
        if let Some(parent) = dst.parent() {
            if !parent.as_os_str().is_empty() {
                tokio::fs::create_dir_all(parent).await?;
            }
        }
        tokio::fs::write(dst, srt.as_bytes()).await?;
        Ok(())
    }

    async fn fetch_danmaku_xml(&self, url: &str) -> Result<String> {
        let ua = self.client.config_snapshot().await.user_agent;
        // Bilibili's `dm/list.so` advertises `Content-Encoding: deflate` while returning a raw
        // RFC 1951 deflate stream (no zlib header), which fails reqwest's automatic zlib decoder.
        // Use `media_http()` (auto-decompression disabled, NO cookies) with explicit timeout and size caps.
        let resp = self
            .client
            .media_http()
            .get(url)
            .header(reqwest::header::USER_AGENT, ua)
            .header(reqwest::header::REFERER, "https://www.bilibili.com/")
            .timeout(Duration::from_secs(20))
            .send()
            .await?
            .error_for_status()?;
        let bytes = read_response_bytes_limited(resp, MAX_DANMAKU_COMPRESSED_BYTES, "弹幕").await?;

        let xml = tokio::task::spawn_blocking(move || -> Result<String> {
            fn try_decode_limited<R: Read>(mut reader: R) -> Result<Option<String>> {
                let mut buf = Vec::new();
                match (&mut reader)
                    .take(MAX_DANMAKU_BYTES + 1)
                    .read_to_end(&mut buf)
                {
                    Ok(_) => {
                        if buf.len() as u64 > MAX_DANMAKU_BYTES {
                            return Err(BiliError::Other("弹幕解压后超过 64 MiB 安全上限".into()));
                        }
                        if buf.is_empty() {
                            return Ok(None);
                        }
                        Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
                    }
                    Err(_) => {
                        if buf.len() as u64 > MAX_DANMAKU_BYTES {
                            return Err(BiliError::Other("弹幕解压后超过 64 MiB 安全上限".into()));
                        }
                        Ok(None)
                    }
                }
            }

            if bytes.starts_with(b"<?xml") || bytes.starts_with(b"<i") {
                if bytes.len() as u64 > MAX_DANMAKU_BYTES {
                    return Err(BiliError::Other("弹幕 XML 超过大小上限".into()));
                }
                return Ok(String::from_utf8_lossy(&bytes).into_owned());
            }

            if let Some(decoded) = try_decode_limited(DeflateDecoder::new(&bytes[..]))? {
                return Ok(decoded);
            }
            if let Some(decoded) = try_decode_limited(flate2::read::ZlibDecoder::new(&bytes[..]))? {
                return Ok(decoded);
            }
            if let Some(decoded) = try_decode_limited(flate2::read::GzDecoder::new(&bytes[..]))? {
                return Ok(decoded);
            }
            Ok(String::from_utf8_lossy(&bytes).into_owned())
        })
        .await
        .map_err(|e| BiliError::Other(format!("弹幕解压任务异常: {e}")))??;
        Ok(xml)
    }

    async fn download_danmaku_to_ass(&self, url: &str, dst: &Path) -> Result<()> {
        let xml = self.fetch_danmaku_xml(url).await?;
        let dst_owned = dst.to_path_buf();
        tokio::task::spawn_blocking(move || write_danmaku_ass_file(&xml, &dst_owned, 1920, 1080))
            .await
            .map_err(|e| BiliError::Other(format!("写入弹幕 ASS 任务异常: {e}")))??;
        Ok(())
    }

    async fn fetch_raw_bytes(&self, url: &str, av_id: &str) -> Result<Vec<u8>> {
        let mut headers = self.client.build_media_headers(av_id).await;
        headers.insert(
            ACCEPT_ENCODING,
            reqwest::header::HeaderValue::from_static("identity"),
        );
        // Rely on `media_http()`'s connect_timeout + per-read idle read_timeout(30s)
        // instead of a hard total timeout so active slow transfers do not fail mid-stream.
        let resp = self
            .client
            .media_http()
            .get(url)
            .headers(headers)
            .send()
            .await?;
        validate_media_http_status(resp.status(), false)?;
        validate_content_encoding(resp.headers())?;
        if let Some(cl) = parse_content_length_strict(resp.headers())? {
            if cl > MAX_COVER_BYTES as u64 {
                return Err(BiliError::Other(format!(
                    "封面/图片响应过大 ({cl} > {MAX_COVER_BYTES} 字节)，已中止"
                )));
            }
        }
        let bytes = read_response_bytes_limited(resp, MAX_COVER_BYTES, "封面/图片").await?;
        if bytes.is_empty() {
            return Err(BiliError::Other(
                "Received empty media/image response".into(),
            ));
        }
        Ok(bytes)
    }

    async fn download_raw_bytes_to_file(&self, url: &str, av_id: &str, dst: &Path) -> Result<()> {
        let bytes = self.fetch_raw_bytes(url, av_id).await?;
        if let Some(parent) = dst.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::write(dst, bytes).await?;
        Ok(())
    }

    /// Download a single logical stream across candidate mirror URLs (`urls`),
    /// returning `(assembled_file_path_inside_workspace, exact_byte_len)`.
    async fn download_stream_with_fallback(
        &self,
        ctx: &TransferCtx<'_>,
        urls: &[String],
        identity: &MediaIdentity,
        trusted_sha256: Option<String>,
    ) -> Result<(PathBuf, u64)> {
        let mut last_err = None;
        for (idx, url) in urls.iter().enumerate() {
            ctx.signal.check()?;
            let label = if idx == 0 {
                ctx.stage_label.clone()
            } else {
                format!("{} (备用线路 {idx})", ctx.stage_label)
            };

            let res = self
                .download_stream_single_source(ctx, url, &label, identity, trusted_sha256.clone())
                .await;

            match res {
                Ok(pair) => return Ok(pair),
                Err(BiliError::Paused) => return Err(BiliError::Paused),
                Err(BiliError::Cancelled) => return Err(BiliError::Cancelled),
                Err(e) => {
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| BiliError::Other("No stream URLs available".into())))
    }

    async fn download_stream_single_source(
        &self,
        ctx: &TransferCtx<'_>,
        url: &str,
        label: &str,
        identity: &MediaIdentity,
        trusted_sha256: Option<String>,
    ) -> Result<(PathBuf, u64)> {
        self.update_progress_if_running(&ctx.task_id, ctx.generation, ctx.signal, |t| {
            t.stage_label = format!("连接{label}...");
        })
        .await;

        let transfer_digest = identity.transfer_digest(&ctx.lease.request_digest);

        // Probe with bounded 1-byte Range (`bytes=0-0`) and `Accept-Encoding: identity`.
        let mut probe_headers = self.client.build_media_headers(&ctx.av_id).await;
        probe_headers.insert(
            RANGE,
            reqwest::header::HeaderValue::from_static("bytes=0-0"),
        );
        probe_headers.insert(
            ACCEPT_ENCODING,
            reqwest::header::HeaderValue::from_static("identity"),
        );

        let probe_resp = ctx
            .signal
            .race(
                self.client
                    .media_http()
                    .get(url)
                    .headers(probe_headers)
                    .send(),
            )
            .await??;

        let probe_final_url = probe_resp.url().as_str().to_string();
        let probe_status = probe_resp.status();
        let mut probe_403 = false;
        let (supports_range, total_bytes, probe_etag) =
            if probe_status == StatusCode::PARTIAL_CONTENT {
                // R2-09: Reject conflicting/malformed Content-Encoding, Content-Length, ETag,
                // or duplicate Content-Range headers immediately instead of falling back.
                validate_content_encoding(probe_resp.headers())?;
                let _ = parse_content_length_strict(probe_resp.headers())?;
                let etag = parse_strong_etag(probe_resp.headers())?;
                if probe_resp
                    .headers()
                    .get_all(reqwest::header::CONTENT_RANGE)
                    .iter()
                    .count()
                    > 1
                {
                    return Err(BiliError::Other(
                        "Conflicting duplicate Content-Range headers on probe response".into(),
                    ));
                }
                match validate_206_response(probe_resp.headers(), 0, Some(0), None) {
                    Ok((_, _, total, _)) => (true, total, etag),
                    Err(_) => (false, 0, etag),
                }
            } else if probe_status == StatusCode::OK {
                validate_content_encoding(probe_resp.headers())?;
                let etag = parse_strong_etag(probe_resp.headers())?;
                let cl = parse_content_length_strict(probe_resp.headers())?.unwrap_or(0);
                (false, cl, etag)
            } else if probe_status == StatusCode::FORBIDDEN {
                // Akamai / PCDN may reject 0-0 probe; let chunked fallback try bounded 4 MiB chunk.
                probe_403 = true;
                (false, 0, None)
            } else {
                // A02: Explicitly reject 302 (without Location), 204, 4xx, 5xx — NEVER call unwrap_err()!
                return Err(BiliError::Other(format!(
                    "Probe failed with unexpected HTTP status {}",
                    probe_status.as_u16()
                )));
            };
        drop(probe_resp);

        // R2-07: Bind source_id_digest strictly to the redirected final URL (SHA-256 hex only; never plaintext URL).
        let final_source_digest = source_id_digest(&probe_final_url);
        let probe_source_digest = if probe_403 {
            None
        } else {
            Some(final_source_digest.clone())
        };
        let source = SourceEvidence {
            source_id_digest: final_source_digest,
            strong_etag: probe_etag.clone(),
            content_sha256: trusted_sha256.clone(),
            total_bytes,
        };

        // R2-06: Only split into multi-thread workers when probe established a strong version
        // (strong ETag or trusted SHA-256). Without strong version proof, fall back to single-stream.
        let min_bytes_mt = ctx.cfg.multi_thread_min_file_size_mb * 1024 * 1024;
        let use_mt = supports_range
            && total_bytes > 0
            && total_bytes >= min_bytes_mt
            && ctx.cfg.multi_thread_count > 1
            && (probe_etag.is_some() || trusted_sha256.is_some());

        // A06: If a compatible `chunked_4m` checkpoint already exists for this exact single-range source,
        // resume directly through `execute_bounded_chunked_transfer` without wasting or resetting it!
        if !use_mt && supports_range && total_bytes > 0 {
            let chunked_ranges = vec![(0, total_bytes - 1)];
            if let Some((_ws_id, tdir, mut m)) = self
                .find_compatible_manifest(
                    ctx.lease,
                    &transfer_digest,
                    identity,
                    &source,
                    "chunked_4m",
                    &chunked_ranges,
                )
                .await?
            {
                let exp_src = probe_source_digest.clone();
                return self
                    .execute_bounded_chunked_transfer(
                        ctx,
                        url,
                        label,
                        &tdir,
                        identity,
                        source,
                        Some(&mut m),
                        exp_src,
                        trusted_sha256.as_deref(),
                    )
                    .await;
            }
        }

        // P1 #5: When Akamai/PCDN rejects the bytes=0-0 probe with 403, we do NOT have probe
        // metadata yet. Check existing candidate workspaces for a valid `chunked_4m` manifest
        // matching `identity` BEFORE creating a fresh workspace or calling `reset_transfer_dir`.
        if probe_403 {
            if let Some((_ws_id, tdir, mut m)) = self
                .find_compatible_chunked_manifest_by_identity(
                    ctx.lease,
                    &transfer_digest,
                    identity,
                    trusted_sha256.as_deref(),
                )
                .await?
            {
                return self
                    .execute_bounded_chunked_transfer(
                        ctx,
                        url,
                        label,
                        &tdir,
                        identity,
                        m.source.clone(),
                        Some(&mut m),
                        None,
                        trusted_sha256.as_deref(),
                    )
                    .await;
            }
            let lease_for_ws = ctx.lease.clone();
            let transfer_digest_owned = transfer_digest.clone();
            let tdir = tokio::task::spawn_blocking(move || -> Result<PathBuf> {
                let ws_id = match lease_for_ws.current_workspace_id() {
                    Some(id) => id,
                    None => lease_for_ws.create_fresh_workspace()?.0,
                };
                let tdir = lease_for_ws
                    .workspace_dir(&ws_id)
                    .join(&transfer_digest_owned);
                reset_transfer_dir(&tdir)?;
                Ok(tdir)
            })
            .await
            .map_err(|e| BiliError::Other(format!("重置临时目录任务异常: {e}")))??;
            return self
                .execute_bounded_chunked_transfer(
                    ctx,
                    url,
                    label,
                    &tdir,
                    identity,
                    source,
                    None,
                    None,
                    trusted_sha256.as_deref(),
                )
                .await;
        }

        let (transport_mode, planned_ranges) = if use_mt {
            let threads = ctx.cfg.multi_thread_count.clamp(2, 16);
            (
                "multi_thread".to_string(),
                plan_segment_ranges(total_bytes, threads),
            )
        } else if supports_range && total_bytes > 0 {
            ("single".to_string(), vec![(0, total_bytes - 1)])
        } else {
            ("unbounded_single".to_string(), Vec::new())
        };

        // Locate compatible existing workspace (if any), else create a fresh workspace UUID.
        // Never touches legacy scattered `.part` files or unowned directories!
        let (ws_id, transfer_dir, mut manifest) = if !planned_ranges.is_empty() {
            self.prepare_verified_manifest(
                ctx.lease,
                &transfer_digest,
                identity,
                &source,
                &transport_mode,
                &planned_ranges,
            )
            .await?
        } else {
            // No reliable range/length -> always use a fresh workspace (never reuse unverified checkpoints!)
            let lease_for_ws = ctx.lease.clone();
            let transfer_digest_owned = transfer_digest.clone();
            let (ws_id, tdir) =
                tokio::task::spawn_blocking(move || -> Result<(String, PathBuf)> {
                    let ws_id = match lease_for_ws.current_workspace_id() {
                        Some(id) => id,
                        None => lease_for_ws.create_fresh_workspace()?.0,
                    };
                    let tdir = lease_for_ws
                        .workspace_dir(&ws_id)
                        .join(&transfer_digest_owned);
                    reset_transfer_dir(&tdir)?;
                    Ok((ws_id, tdir))
                })
                .await
                .map_err(|e| BiliError::Other(format!("重置临时目录任务异常: {e}")))??;
            (
                ws_id,
                tdir,
                TransferManifest::new(
                    ctx.lease.request_digest.clone(),
                    String::new(),
                    transfer_digest.clone(),
                    identity.clone(),
                    source.clone(),
                    transport_mode.clone(),
                    &[],
                ),
            )
        };
        let _ = ws_id;

        if use_mt {
            return self
                .execute_multithread_transfer(
                    ctx,
                    url,
                    label,
                    &transfer_dir,
                    &mut manifest,
                    total_bytes,
                    probe_etag.as_deref(),
                    trusted_sha256.as_deref(),
                )
                .await;
        }

        // Single-stream (with 403 -> bounded 4 MiB chunked fallback & strict 200/206/416 handling)
        self.execute_single_or_chunked_transfer(
            ctx,
            url,
            label,
            &transfer_dir,
            identity,
            source,
            &mut manifest,
            supports_range,
            probe_etag.as_deref(),
            trusted_sha256.as_deref(),
        )
        .await
    }

    /// Locate a valid `chunked_4m` manifest matching `identity` (and `trusted_sha256` if set)
    /// when a `bytes=0-0` probe returned 403 and therefore yielded no `total_bytes`/`etag`.
    async fn find_compatible_chunked_manifest_by_identity(
        &self,
        lease: &Arc<WorkspaceLease>,
        transfer_digest: &str,
        identity: &MediaIdentity,
        trusted_sha256: Option<&str>,
    ) -> Result<Option<(String, PathBuf, TransferManifest)>> {
        let lease_for_scan = lease.clone();
        let td = transfer_digest.to_string();
        let id_owned = identity.clone();
        let sha_owned = trusted_sha256.map(ToString::to_string);
        let found =
            tokio::task::spawn_blocking(move || -> Option<(String, PathBuf, TransferManifest)> {
                let candidate_ws: Vec<(String, PathBuf)> =
                    match lease_for_scan.current_workspace_id() {
                        Some(id) => vec![(id.clone(), lease_for_scan.workspace_dir(&id))],
                        None => lease_for_scan.list_candidate_workspaces(),
                    };

                for (ws_id, ws_path) in candidate_ws {
                    let tdir = ws_path.join(&td);
                    if !tdir.is_dir() {
                        continue;
                    }
                    let Some(mut m) = TransferManifest::load(&tdir) else {
                        continue;
                    };
                    if !m.validate_structure(&lease_for_scan.request_digest, &ws_id, &td) {
                        continue;
                    }
                    if m.transport_mode != "chunked_4m"
                        || m.segments.is_empty()
                        || m.identity != id_owned
                    {
                        continue;
                    }
                    if let Some(expected_sha) = sha_owned.as_deref() {
                        match m.source.content_sha256.as_deref() {
                            Some(m_sha) if m_sha.eq_ignore_ascii_case(expected_sha) => {}
                            _ => continue,
                        }
                    }
                    if m.source.total_bytes == 0 {
                        continue;
                    }
                    let empty_hash = empty_sha256_hex();
                    for seg in &mut m.segments {
                        let p = seg_file_path(&tdir, seg.index);
                        if !verify_segment_prefix_blocking(
                            &p,
                            seg.expected_len,
                            seg.verified_len,
                            &seg.verified_sha256,
                        ) {
                            let _ = std::fs::File::create(&p);
                            seg.verified_len = 0;
                            seg.verified_sha256 = empty_hash.clone();
                        }
                    }
                    m.state = ManifestState::Active;
                    return Some((ws_id, tdir, m));
                }
                None
            })
            .await
            .map_err(|e| BiliError::Other(format!("校验断点异常: {e}")))?;

        if let Some((ws_id, tdir, m)) = found {
            lease.set_workspace_id(Some(ws_id.clone()));
            self.save_manifest_checked_async(&tdir, &m).await?;
            return Ok(Some((ws_id, tdir, m)));
        }
        Ok(None)
    }

    async fn find_compatible_manifest(
        &self,
        lease: &Arc<WorkspaceLease>,
        transfer_digest: &str,
        identity: &MediaIdentity,
        source: &SourceEvidence,
        transport_mode: &str,
        ranges: &[(u64, u64)],
    ) -> Result<Option<(String, PathBuf, TransferManifest)>> {
        let lease_for_scan = lease.clone();
        let td = transfer_digest.to_string();
        let id_owned = identity.clone();
        let src_owned = source.clone();
        let mode_owned = transport_mode.to_string();
        let ranges_owned = ranges.to_vec();
        let found =
            tokio::task::spawn_blocking(move || -> Option<(String, PathBuf, TransferManifest)> {
                let candidate_ws: Vec<(String, PathBuf)> =
                    match lease_for_scan.current_workspace_id() {
                        Some(id) => vec![(id.clone(), lease_for_scan.workspace_dir(&id))],
                        None => lease_for_scan.list_candidate_workspaces(),
                    };

                for (ws_id, ws_path) in candidate_ws {
                    let tdir = ws_path.join(&td);
                    if !tdir.is_dir() {
                        continue;
                    }
                    let Some(mut m) = TransferManifest::load(&tdir) else {
                        continue;
                    };
                    if !m.validate_structure(&lease_for_scan.request_digest, &ws_id, &td) {
                        continue;
                    }
                    if m.can_resume_with(&id_owned, &src_owned, &mode_owned, &ranges_owned)
                        .is_err()
                    {
                        continue;
                    }
                    let empty_hash = empty_sha256_hex();
                    for seg in &mut m.segments {
                        let p = seg_file_path(&tdir, seg.index);
                        if !verify_segment_prefix_blocking(
                            &p,
                            seg.expected_len,
                            seg.verified_len,
                            &seg.verified_sha256,
                        ) {
                            let _ = std::fs::File::create(&p);
                            seg.verified_len = 0;
                            seg.verified_sha256 = empty_hash.clone();
                        }
                    }
                    m.state = ManifestState::Active;
                    return Some((ws_id, tdir, m));
                }
                None
            })
            .await
            .map_err(|e| BiliError::Other(format!("校验断点异常: {e}")))?;

        if let Some((ws_id, tdir, m)) = found {
            lease.set_workspace_id(Some(ws_id.clone()));
            self.save_manifest_checked_async(&tdir, &m).await?;
            return Ok(Some((ws_id, tdir, m)));
        }
        Ok(None)
    }

    async fn prepare_verified_manifest(
        &self,
        lease: &Arc<WorkspaceLease>,
        transfer_digest: &str,
        identity: &MediaIdentity,
        source: &SourceEvidence,
        transport_mode: &str,
        ranges: &[(u64, u64)],
    ) -> Result<(String, PathBuf, TransferManifest)> {
        // 1. Scan compatible existing workspaces and verify segment prefix SHA-256 off the Tokio worker thread.
        let lease_for_scan = lease.clone();
        let td = transfer_digest.to_string();
        let id_owned = identity.clone();
        let src_owned = source.clone();
        let mode_owned = transport_mode.to_string();
        let ranges_owned = ranges.to_vec();
        let found =
            tokio::task::spawn_blocking(move || -> Option<(String, PathBuf, TransferManifest)> {
                let candidate_ws: Vec<(String, PathBuf)> =
                    match lease_for_scan.current_workspace_id() {
                        Some(id) => vec![(id.clone(), lease_for_scan.workspace_dir(&id))],
                        None => lease_for_scan.list_candidate_workspaces(),
                    };

                for (ws_id, ws_path) in candidate_ws {
                    let tdir = ws_path.join(&td);
                    if !tdir.is_dir() {
                        continue;
                    }
                    let Some(mut m) = TransferManifest::load(&tdir) else {
                        tracing::info!(
                            "Ignoring transfer dir without readable manifest: {}",
                            tdir.display()
                        );
                        continue;
                    };
                    if !m.validate_structure(&lease_for_scan.request_digest, &ws_id, &td) {
                        tracing::info!("Ignoring invalid/corrupt manifest in {}", tdir.display());
                        continue;
                    }
                    if let Err(reason) =
                        m.can_resume_with(&id_owned, &src_owned, &mode_owned, &ranges_owned)
                    {
                        tracing::info!(
                            "Invalidating checkpoint in {} ({reason}); starting fresh",
                            tdir.display()
                        );
                        continue;
                    }

                    let empty_hash = empty_sha256_hex();
                    for seg in &mut m.segments {
                        let p = seg_file_path(&tdir, seg.index);
                        if !verify_segment_prefix_blocking(
                            &p,
                            seg.expected_len,
                            seg.verified_len,
                            &seg.verified_sha256,
                        ) {
                            tracing::warn!(
                                "Segment {} failed verification in {}; resetting segment",
                                seg.index,
                                tdir.display()
                            );
                            let _ = std::fs::File::create(&p);
                            seg.verified_len = 0;
                            seg.verified_sha256 = empty_hash.clone();
                        }
                    }
                    m.state = ManifestState::Active;
                    return Some((ws_id, tdir, m));
                }
                None
            })
            .await
            .map_err(|e| BiliError::Other(format!("校验断点异常: {e}")))?;

        if let Some((ws_id, tdir, m)) = found {
            lease.set_workspace_id(Some(ws_id.clone()));
            self.save_manifest_checked_async(&tdir, &m).await?;
            return Ok((ws_id, tdir, m));
        }

        // No compatible verified workspace found -> use current workspace_id (if already created for another track)
        // or allocate a brand-new workspace UUID (preserving any unknown/incompatible old directories intact!).
        let lease_for_ws = lease.clone();
        let transfer_digest_owned = transfer_digest.to_string();
        let (ws_id, tdir) = tokio::task::spawn_blocking(move || -> Result<(String, PathBuf)> {
            let ws_id = match lease_for_ws.current_workspace_id() {
                Some(id) => id,
                None => lease_for_ws.create_fresh_workspace()?.0,
            };
            let tdir = lease_for_ws
                .workspace_dir(&ws_id)
                .join(&transfer_digest_owned);
            reset_transfer_dir(&tdir)?;
            Ok((ws_id, tdir))
        })
        .await
        .map_err(|e| BiliError::Other(format!("重置临时目录任务异常: {e}")))??;
        let manifest = TransferManifest::new(
            lease.request_digest.clone(),
            ws_id.clone(),
            transfer_digest.to_string(),
            identity.clone(),
            source.clone(),
            transport_mode.to_string(),
            ranges,
        );
        self.save_manifest_checked_async(&tdir, &manifest).await?;
        Ok((ws_id, tdir, manifest))
    }

    fn save_manifest_checked(
        &self,
        transfer_dir: &Path,
        manifest: &TransferManifest,
    ) -> Result<()> {
        #[cfg(test)]
        if let Some(ref msg) = self.test_hooks.inject_manifest_write_error {
            return Err(BiliError::Other(format!("清单写入失败: {msg}")));
        }
        #[cfg(test)]
        if let Some(ref rem) = self.test_hooks.manifest_fail_after_n {
            let cur = rem.load(Ordering::SeqCst);
            if cur == 0 {
                return Err(BiliError::Other(
                    "清单写入失败: injected mid-write error".into(),
                ));
            }
            let _ = rem.compare_exchange(cur, cur - 1, Ordering::SeqCst, Ordering::SeqCst);
        }
        manifest.save_atomic(transfer_dir)
    }

    async fn save_manifest_checked_async(
        &self,
        transfer_dir: &Path,
        manifest: &TransferManifest,
    ) -> Result<()> {
        #[cfg(test)]
        if let Some(ref msg) = self.test_hooks.inject_manifest_write_error {
            return Err(BiliError::Other(format!("清单写入失败: {msg}")));
        }
        #[cfg(test)]
        if let Some(ref rem) = self.test_hooks.manifest_fail_after_n {
            let cur = rem.load(Ordering::SeqCst);
            if cur == 0 {
                return Err(BiliError::Other(
                    "清单写入失败: injected mid-write error".into(),
                ));
            }
            let _ = rem.compare_exchange(cur, cur - 1, Ordering::SeqCst, Ordering::SeqCst);
        }
        let tdir = transfer_dir.to_path_buf();
        let m = manifest.clone();
        tokio::task::spawn_blocking(move || m.save_atomic(&tdir))
            .await
            .map_err(|e| BiliError::Other(format!("清单写入任务异常: {e}")))?
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_multithread_transfer(
        &self,
        ctx: &TransferCtx<'_>,
        url: &str,
        label: &str,
        transfer_dir: &Path,
        manifest: &mut TransferManifest,
        total_bytes: u64,
        strong_etag: Option<&str>,
        trusted_sha256: Option<&str>,
    ) -> Result<(PathBuf, u64)> {
        // R2-06 defense-in-depth: refuse multi-thread transfer without strong version proof.
        if strong_etag.is_none() && trusted_sha256.is_none() {
            return Err(BiliError::Other(
                "Multi-thread transfer requires strong ETag or trusted SHA-256".into(),
            ));
        }
        let expected_source_digest = manifest.source.source_id_digest.clone();
        let has_trusted_sha = trusted_sha256.is_some();
        let seg_count = manifest.segments.len();
        let initial_done: u64 = manifest.segments.iter().map(|s| s.verified_len).sum();
        let shared_downloaded = Arc::new(AtomicU64::new(initial_done));

        let mt_label = format!("{label} ({seg_count}线程)");
        self.update_progress_if_running(&ctx.task_id, ctx.generation, ctx.signal, |t| {
            t.stage_label = mt_label.clone();
            t.downloaded_bytes = initial_done;
            t.total_bytes = total_bytes;
            t.progress = (initial_done as f64 / total_bytes as f64).min(1.0);
        })
        .await;

        // Progress reporter wakes immediately on signal.wake or reporter_wake
        let reporter_done = Arc::new(AtomicBool::new(false));
        let reporter_wake = Arc::new(Notify::new());
        let reporter_handle = {
            let mgr = self.clone();
            let tid = ctx.task_id.clone();
            let generation = ctx.generation;
            let counter = shared_downloaded.clone();
            let done_flag = reporter_done.clone();
            let wake_flag = reporter_wake.clone();
            let sig = ctx.signal.clone();
            let _rep_writer = ctx.writers.enter();
            tokio::spawn(async move {
                let _rep_writer = _rep_writer;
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
                    mgr.update_progress_if_running(&tid, generation, &sig, |t| {
                        t.downloaded_bytes = cur;
                        t.total_bytes = total_bytes;
                        t.speed_bytes_per_sec = speed;
                        t.progress = (cur as f64 / total_bytes as f64).min(1.0);
                    })
                    .await;
                }
            })
        };

        // Single-writer checkpoint channel: workers report confirmed checkpoints back to coordinator.
        let (ckpt_tx, mut ckpt_rx) = mpsc::channel::<(usize, u64, String)>(64);
        let stop = WorkerStop::new(ctx.signal.clone());
        // NEON-R1-04: Guarantee peer workers are signalled to stop if this future exits or panics early.
        let mut abort_guard = WorkerAbortGuard {
            stop: stop.clone(),
            armed: true,
        };
        let mut handles = Vec::with_capacity(seg_count);

        for seg in &manifest.segments {
            let client = self.client.clone();
            let url = url.to_string();
            let av_id = ctx.av_id.clone();
            let seg_path = seg_file_path(transfer_dir, seg.index);
            let idx = seg.index;
            let seg_start = seg.start;
            let seg_end = seg.end;
            let verified_len = seg.verified_len;
            let expected_etag = strong_etag.map(ToString::to_string);
            let expected_src = expected_source_digest.clone();
            let counter = shared_downloaded.clone();
            let worker_stop = stop.clone();
            let tx = ckpt_tx.clone();
            let _w_writer = ctx.writers.enter();
            handles.push(tokio::spawn(async move {
                let _w_writer = _w_writer;
                let outcome = download_segment_worker(
                    &client,
                    &url,
                    &av_id,
                    &seg_path,
                    idx,
                    seg_start,
                    seg_end,
                    total_bytes,
                    verified_len,
                    expected_etag.as_deref(),
                    &expected_src,
                    has_trusted_sha,
                    &counter,
                    &worker_stop,
                    tx,
                )
                .await;
                if outcome.err.is_some() {
                    worker_stop.abort_peers();
                }
                outcome
            }));
        }
        drop(ckpt_tx); // Coordinator closes its copy so `ckpt_rx` ends once all workers exit.

        #[cfg(test)]
        if let Some(ref flag) = self.test_hooks.panic_after_workers_spawned {
            if flag.swap(false, Ordering::SeqCst) {
                panic!("injected executor panic while workers active");
            }
        }

        // Drain incremental checkpoints while workers run (strictly single-writer for manifest.json!).
        let mut manifest_err: Option<BiliError> = None;
        while let Some((idx, vlen, vhash)) = ckpt_rx.recv().await {
            if let Some(seg) = manifest.segments.get_mut(idx) {
                if vlen > seg.verified_len && vlen <= seg.expected_len {
                    seg.verified_len = vlen;
                    seg.verified_sha256 = vhash;
                    if let Err(e) = self.save_manifest_checked(transfer_dir, manifest) {
                        manifest_err = Some(e);
                        stop.abort_peers();
                        break;
                    }
                }
            }
        }

        // ALWAYS await every worker handle AND reporter before touching or cleaning files!
        let mut worker_err: Option<BiliError> = manifest_err;
        let mut observed_etags: Vec<Option<String>> = Vec::with_capacity(seg_count);
        let mut observed_sources: Vec<Option<String>> = Vec::with_capacity(seg_count);
        for h in handles {
            match h.await {
                Ok(outcome) => {
                    observed_etags.push(outcome.observed_etag);
                    observed_sources.push(outcome.observed_source_digest);
                    if let Some(seg) = manifest.segments.get_mut(outcome.index) {
                        if outcome.protocol_invalidated {
                            // A03: Protocol violation rolls segment back to the last verified boundary
                            // (or 0 if invalidation wiped it); NEVER keep a larger poisoned count!
                            if outcome.verified_len <= seg.expected_len {
                                seg.verified_len = outcome.verified_len;
                                seg.verified_sha256 = outcome.verified_sha256;
                            } else {
                                seg.verified_len = 0;
                                seg.verified_sha256 = empty_sha256_hex();
                            }
                        } else if outcome.verified_len <= seg.expected_len
                            && outcome.verified_len >= seg.verified_len
                        {
                            seg.verified_len = outcome.verified_len;
                            seg.verified_sha256 = outcome.verified_sha256;
                        }
                    }
                    if let Some(e) = outcome.err {
                        let is_peer_abort = e
                            .to_string()
                            .contains("Aborted because another segment failed");
                        let cur_is_peer_abort = worker_err.as_ref().is_some_and(|w| {
                            w.to_string()
                                .contains("Aborted because another segment failed")
                        });
                        if matches!(e, BiliError::Cancelled | BiliError::Paused)
                            || worker_err.is_none()
                            || (cur_is_peer_abort && !is_peer_abort)
                        {
                            worker_err = Some(e);
                        }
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
        abort_guard.armed = false;

        // If cancelled, discard without saving paused checkpoint.
        if ctx.signal.is_cancelled() {
            return Err(BiliError::Cancelled);
        }

        // If paused, seal the verified manifest atomically before returning!
        if ctx.signal.is_paused() {
            manifest.state = ManifestState::Paused;
            self.save_manifest_checked(transfer_dir, manifest)?;
            return Err(BiliError::Paused);
        }

        if let Some(err) = worker_err {
            // Persist verified progress for clean retry/inspection unless manifest itself failed.
            if !err.to_string().contains("清单写入失败") {
                manifest.state = ManifestState::Paused;
                let _ = self.save_manifest_checked(transfer_dir, manifest);
            }
            return Err(err);
        }

        // R2-06 / R2-07: Cross-worker strong ETag and final-source consistency verification before assembly.
        if trusted_sha256.is_none() {
            let Some(exp_etag) = strong_etag else {
                return Err(BiliError::Other(
                    "Multi-thread transfer missing expected strong ETag before assembly".into(),
                ));
            };
            if observed_etags.len() != seg_count
                || observed_etags
                    .iter()
                    .any(|o| o.as_deref() != Some(exp_etag))
            {
                return Err(BiliError::Other(
                    "Multi-thread workers returned missing or conflicting strong ETag".into(),
                ));
            }
            if observed_sources.len() != seg_count
                || observed_sources
                    .iter()
                    .any(|s| s.as_deref() != Some(expected_source_digest.as_str()))
            {
                return Err(BiliError::Other(
                    "Multi-thread workers resolved to inconsistent redirected sources".into(),
                ));
            }
        }

        // Verify every segment reached its exact expected length before assembling.
        for seg in &manifest.segments {
            if seg.verified_len != seg.expected_len {
                return Err(BiliError::Other(format!(
                    "Segment {} incomplete: {} of {} bytes",
                    seg.index, seg.verified_len, seg.expected_len
                )));
            }
        }

        self.assemble_and_verify_segments(ctx, transfer_dir, manifest, total_bytes, trusted_sha256)
            .await
    }

    async fn assemble_and_verify_segments(
        &self,
        ctx: &TransferCtx<'_>,
        transfer_dir: &Path,
        manifest: &mut TransferManifest,
        total_bytes: u64,
        trusted_sha256: Option<&str>,
    ) -> Result<(PathBuf, u64)> {
        let assemble_path = transfer_dir.join(format!("assemble-{}.part", Uuid::new_v4().simple()));

        // Re-verify each segment file length & SHA-256 and stream-copy sequentially in 64 KiB chunks.
        let mut out = tokio::fs::File::create(&assemble_path).await?;
        let mut total_copied: u64 = 0;
        let mut full_hasher = Sha256::new();
        let mut buf = vec![0u8; ASSEMBLY_BUF_SIZE];

        let copy_res: Result<()> = async {
            for seg in &manifest.segments {
                let seg_path = seg_file_path(transfer_dir, seg.index);
                let meta = tokio::fs::metadata(&seg_path).await?;
                if meta.len() != seg.expected_len {
                    return Err(BiliError::Other(format!(
                        "Segment {} length mismatch during assembly: got {}, expected {}",
                        seg.index,
                        meta.len(),
                        seg.expected_len
                    )));
                }
                let mut seg_file = tokio::fs::File::open(&seg_path).await?;
                let mut seg_hasher = Sha256::new();
                let mut seg_copied: u64 = 0;
                loop {
                    #[cfg(test)]
                    if let Some(ref hook) = self.test_hooks.during_assembly {
                        hook().await;
                    }
                    ctx.signal.check()?;
                    let n = ctx.signal.race(seg_file.read(&mut buf)).await??;
                    if n == 0 {
                        break;
                    }
                    out.write_all(&buf[..n]).await?;
                    seg_hasher.update(&buf[..n]);
                    full_hasher.update(&buf[..n]);
                    seg_copied += n as u64;
                    total_copied += n as u64;
                }
                if seg_copied != seg.expected_len {
                    return Err(BiliError::Other(format!(
                        "Segment {} short read during assembly: got {seg_copied}, expected {}",
                        seg.index, seg.expected_len
                    )));
                }
                let actual_seg_hash = hex::encode(seg_hasher.finalize());
                if !actual_seg_hash.eq_ignore_ascii_case(&seg.verified_sha256) {
                    return Err(BiliError::Other(format!(
                        "Segment {} SHA-256 mismatch during assembly",
                        seg.index
                    )));
                }
            }
            out.flush().await?;
            out.sync_all().await?;
            Ok(())
        }
        .await;

        drop(out);

        if let Err(e) = copy_res {
            let _ = tokio::fs::remove_file(&assemble_path).await;
            if matches!(e, BiliError::Paused) {
                manifest.state = ManifestState::Paused;
                self.save_manifest_checked(transfer_dir, manifest)?;
            }
            return Err(e);
        }

        if total_copied != total_bytes {
            let _ = tokio::fs::remove_file(&assemble_path).await;
            return Err(BiliError::Other(format!(
                "Assembled file length mismatch: got {total_copied}, expected {total_bytes}"
            )));
        }

        if let Some(expected_sha) = trusted_sha256 {
            let actual_sha = hex::encode(full_hasher.finalize());
            if !actual_sha.eq_ignore_ascii_case(expected_sha) {
                let _ = tokio::fs::remove_file(&assemble_path).await;
                return Err(BiliError::Other(
                    "Assembled file SHA-256 mismatch against trusted digest".into(),
                ));
            }
        }

        ctx.signal.check()?;

        // Atomically mark manifest as assembled (retaining segments until final commit succeeds!).
        manifest.state = ManifestState::Assembled;
        self.save_manifest_checked(transfer_dir, manifest)?;

        self.update_progress_if_running(&ctx.task_id, ctx.generation, ctx.signal, |t| {
            t.downloaded_bytes = total_bytes;
            t.total_bytes = total_bytes;
            t.progress = 1.0;
        })
        .await;

        Ok((assemble_path, total_bytes))
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_single_or_chunked_transfer(
        &self,
        ctx: &TransferCtx<'_>,
        url: &str,
        label: &str,
        transfer_dir: &Path,
        identity: &MediaIdentity,
        source: SourceEvidence,
        manifest: &mut TransferManifest,
        supports_range: bool,
        strong_etag: Option<&str>,
        trusted_sha256: Option<&str>,
    ) -> Result<(PathBuf, u64)> {
        let seg_path = seg_file_path(transfer_dir, 0);
        let mut total_bytes = source.total_bytes;
        let known_total_at_start = total_bytes;
        let has_manifest = !manifest.segments.is_empty() && total_bytes > 0;
        let mut cursor: u64 = if has_manifest {
            manifest.segments[0].verified_len
        } else {
            0
        };
        let mut expected_etag: Option<String> = strong_etag.map(ToString::to_string);
        let mut expected_source_digest: String = source.source_id_digest.clone();

        // Seed incremental SHA-256 hasher strictly from already verified prefix.
        let mut hasher = if cursor > 0 && has_manifest {
            let sp = seg_path.clone();
            let c = cursor;
            tokio::task::spawn_blocking(move || seed_hasher_from_prefix(&sp, c))
                .await
                .map_err(|e| BiliError::Other(format!("Hash seed error: {e}")))??
        } else {
            Sha256::new()
        };

        let mut file_opt: Option<tokio::fs::File> = None;
        let mut last_tick = Instant::now();
        let mut bytes_since_tick: u64 = 0;

        self.update_progress_if_running(&ctx.task_id, ctx.generation, ctx.signal, |t| {
            t.stage_label = label.to_string();
            t.downloaded_bytes = cursor;
            t.total_bytes = total_bytes;
            t.progress = if total_bytes > 0 {
                (cursor as f64 / total_bytes as f64).min(1.0)
            } else {
                0.0
            };
        })
        .await;

        let mut single_200_complete = false;

        loop {
            if ctx.signal.is_cancelled() {
                return Err(BiliError::Cancelled);
            }
            if ctx.signal.is_paused() {
                if let Some(mut f) = file_opt.take() {
                    f.flush().await?;
                    f.sync_all().await?;
                }
                if has_manifest {
                    manifest.segments[0].verified_len = cursor;
                    manifest.segments[0].verified_sha256 = hex::encode(hasher.finalize());
                    manifest.state = ManifestState::Paused;
                    self.save_manifest_checked(transfer_dir, manifest)?;
                }
                return Err(BiliError::Paused);
            }

            let mut headers = self.client.build_media_headers(&ctx.av_id).await;
            headers.insert(
                ACCEPT_ENCODING,
                reqwest::header::HeaderValue::from_static("identity"),
            );
            if supports_range || cursor > 0 {
                let range_hdr = format!("bytes={cursor}-");
                if let Ok(v) = reqwest::header::HeaderValue::from_str(&range_hdr) {
                    headers.insert(RANGE, v);
                }
                if cursor > 0 {
                    if let Some(ref etag) = expected_etag {
                        if let Ok(v) = reqwest::header::HeaderValue::from_str(etag) {
                            headers.insert(IF_RANGE, v);
                        }
                    }
                }
            }

            let resp = match ctx
                .signal
                .race(self.client.media_http().get(url).headers(headers).send())
                .await
            {
                Ok(r) => r?,
                Err(BiliError::Paused) => {
                    if let Some(mut f) = file_opt.take() {
                        f.flush().await?;
                        f.sync_all().await?;
                    }
                    if has_manifest {
                        manifest.segments[0].verified_len = cursor;
                        manifest.segments[0].verified_sha256 = hex::encode(hasher.finalize());
                        manifest.state = ManifestState::Paused;
                        self.save_manifest_checked(transfer_dir, manifest)?;
                    }
                    return Err(BiliError::Paused);
                }
                Err(e) => return Err(e),
            };

            let status = resp.status();

            // Strict HTTP 416 handling (A02):
            // ONLY accept if bytes */N, N > 0, cursor == verified_len == manifest_total == known_total == N,
            // AND strong ETag matches probe + manifest + optional 416 ETag header!
            if status == StatusCode::RANGE_NOT_SATISFIABLE {
                let manifest_total = if has_manifest {
                    manifest.source.total_bytes
                } else {
                    0
                };
                let manifest_etag = if has_manifest {
                    manifest.source.strong_etag.as_deref()
                } else {
                    None
                };
                let ok_416 = (trusted_sha256.is_some()
                    || source_id_digest(resp.url().as_str()) == expected_source_digest)
                    && is_416_verified_complete(
                        resp.headers(),
                        has_manifest,
                        manifest_total,
                        total_bytes,
                        cursor,
                        manifest
                            .segments
                            .first()
                            .map(|s| s.verified_len)
                            .unwrap_or(0),
                        manifest_etag,
                        expected_etag.as_deref(),
                    );
                if ok_416 {
                    let sp = seg_path.clone();
                    let n = total_bytes;
                    let expected_hash = manifest.segments[0].verified_sha256.clone();
                    let disk_ok = tokio::task::spawn_blocking(move || {
                        verify_segment_prefix_blocking(&sp, n, n, &expected_hash)
                    })
                    .await
                    .unwrap_or(false);
                    if disk_ok {
                        manifest.state = ManifestState::Assembled;
                        self.save_manifest_checked(transfer_dir, manifest)?;
                        return Ok((seg_path, n));
                    }
                }
                return Err(BiliError::Other(format!(
                    "HTTP 416 Range Not Satisfiable could not be verified (cursor={cursor}, total={total_bytes}, ok_416={ok_416})"
                )));
            }

            // Akamai / PCDN rejects open-ended Range with 403 -> fall back to bounded 4 MiB chunks!
            if status == StatusCode::FORBIDDEN {
                drop(file_opt.take());
                let exp_src = Some(expected_source_digest.clone());
                return self
                    .execute_bounded_chunked_transfer(
                        ctx,
                        url,
                        label,
                        transfer_dir,
                        identity,
                        source,
                        if has_manifest { Some(manifest) } else { None },
                        exp_src,
                        trusted_sha256,
                    )
                    .await;
            }

            // A02: Explicitly validate HTTP status (rejects 302 w/o Location, 204, etc.) & Content-Encoding!
            validate_media_http_status(status, true)?;
            validate_content_encoding(resp.headers())?;

            let resp_src_digest = source_id_digest(resp.url().as_str());
            let is_partial = status == StatusCode::PARTIAL_CONTENT;
            let (start_offset, resp_end_opt, expected_resp_len) = if is_partial {
                let (s, e, t, declared_len) = validate_206_response(
                    resp.headers(),
                    cursor,
                    None,
                    if total_bytes > 0 {
                        Some(total_bytes)
                    } else {
                        None
                    },
                )?;
                // R2-07: Reject redirected final source change before writing ANY bytes.
                if trusted_sha256.is_none() && resp_src_digest != expected_source_digest {
                    return Err(BiliError::Other(
                        "Redirected final source changed during single-stream 206 transfer".into(),
                    ));
                }
                // A01 / NEON-R1-01 / R2-06: Verify actual 206 response ETag BEFORE writing ANY bytes!
                let got_etag =
                    verify_response_etag(resp.headers(), expected_etag.as_deref(), true)?;
                let covers_all = s == 0 && t > 0 && e.saturating_add(1) == t;
                if trusted_sha256.is_none() {
                    if cursor > 0 && expected_etag.is_none() {
                        return Err(BiliError::Other(
                            "Cannot resume non-zero 206 range without strong ETag or trusted SHA-256"
                                .into(),
                        ));
                    }
                    if cursor == 0 && !covers_all && got_etag.is_none() {
                        return Err(BiliError::Other(
                            "Short 206 response without strong ETag cannot be safely continued"
                                .into(),
                        ));
                    }
                }
                if expected_etag.is_none() && got_etag.is_some() {
                    expected_etag = got_etag.clone();
                    if has_manifest {
                        manifest.source.strong_etag = got_etag;
                        self.save_manifest_checked(transfer_dir, manifest)?;
                    }
                }
                total_bytes = t;
                (s, Some(e), Some(declared_len))
            } else {
                // 200 OK: NEVER append to a non-zero prefix, NEVER silently shrink a known total,
                // and ALWAYS replace expected/manifest strong ETag & final source digest (weak or
                // missing becomes None) on ANY 200 replacement — including when cursor == 0 (NEON-R1-01 / R2-07)!
                let cl = parse_content_length_strict(resp.headers())?;
                if let Some(len) = cl {
                    if known_total_at_start > 0 && len != known_total_at_start {
                        return Err(BiliError::Other(format!(
                            "HTTP 200 Content-Length {len} conflicts with known total {known_total_at_start}"
                        )));
                    }
                    total_bytes = len;
                }
                let resp_etag = parse_strong_etag(resp.headers())?;
                expected_etag = resp_etag.clone();
                expected_source_digest = resp_src_digest.clone();
                if has_manifest {
                    manifest.source.strong_etag = resp_etag;
                    manifest.source.source_id_digest = resp_src_digest;
                }
                drop(file_opt.take());
                cursor = 0;
                hasher = Sha256::new();
                if has_manifest {
                    manifest.segments[0].verified_len = 0;
                    manifest.segments[0].verified_sha256 = empty_sha256_hex();
                    self.save_manifest_checked(transfer_dir, manifest)?;
                }
                (0, None, cl)
            };

            if file_opt.is_none() {
                file_opt = Some(if start_offset > 0 && has_manifest {
                    let mut f = tokio::fs::OpenOptions::new()
                        .write(true)
                        .open(&seg_path)
                        .await?;
                    f.seek(SeekFrom::Start(start_offset)).await?;
                    f
                } else {
                    tokio::fs::File::create(&seg_path).await?
                });
            }
            let file = file_opt.as_mut().unwrap();

            let mut stream = resp.bytes_stream();
            let mut received_this_resp: u64 = 0;
            let checkpoint_cursor = cursor;
            let checkpoint_hasher = hasher.clone();

            loop {
                let next_chunk = match ctx.signal.race(stream.next()).await {
                    Ok(c) => c,
                    Err(BiliError::Paused) => {
                        file.flush().await?;
                        file.sync_all().await?;
                        if has_manifest {
                            manifest.segments[0].verified_len = cursor;
                            manifest.segments[0].verified_sha256 = hex::encode(hasher.finalize());
                            manifest.state = ManifestState::Paused;
                            self.save_manifest_checked_async(transfer_dir, manifest)
                                .await?;
                        }
                        return Err(BiliError::Paused);
                    }
                    Err(e) => {
                        if !matches!(e, BiliError::Cancelled) {
                            let rb_res = rollback_file(file, checkpoint_cursor).await;
                            if has_manifest {
                                manifest.segments[0].verified_len = checkpoint_cursor;
                                manifest.segments[0].verified_sha256 =
                                    hex::encode(checkpoint_hasher.finalize());
                                manifest.state = ManifestState::Paused;
                                let _ = self
                                    .save_manifest_checked_async(transfer_dir, manifest)
                                    .await;
                            }
                            rb_res?;
                        }
                        return Err(e);
                    }
                };
                let Some(chunk) = next_chunk else {
                    break;
                };
                let bytes = match chunk {
                    Ok(b) => b,
                    Err(e) => {
                        let rb_res = rollback_file(file, checkpoint_cursor).await;
                        if has_manifest {
                            manifest.segments[0].verified_len = checkpoint_cursor;
                            manifest.segments[0].verified_sha256 =
                                hex::encode(checkpoint_hasher.finalize());
                            manifest.state = ManifestState::Paused;
                            let _ = self
                                .save_manifest_checked_async(transfer_dir, manifest)
                                .await;
                        }
                        rb_res?;
                        return Err(e.into());
                    }
                };
                let n = bytes.len() as u64;
                if let Some(exp) = expected_resp_len {
                    if received_this_resp + n > exp {
                        // A03: Roll back unverified bytes from this violating response!
                        file.set_len(checkpoint_cursor).await?;
                        file.seek(SeekFrom::Start(checkpoint_cursor)).await?;
                        file.sync_all().await?;
                        if has_manifest {
                            manifest.segments[0].verified_len = checkpoint_cursor;
                            manifest.segments[0].verified_sha256 =
                                hex::encode(checkpoint_hasher.finalize());
                            manifest.state = ManifestState::Paused;
                            let _ = self
                                .save_manifest_checked_async(transfer_dir, manifest)
                                .await;
                        }
                        return Err(BiliError::Other(format!(
                            "Response body exceeded declared length ({} > {exp})",
                            received_this_resp + n
                        )));
                    }
                }
                if let Err(io_err) = file.write_all(&bytes).await {
                    let _ = rollback_file(file, checkpoint_cursor).await;
                    return Err(io_err.into());
                }
                hasher.update(&bytes);
                received_this_resp += n;
                cursor += n;
                bytes_since_tick += n;

                let elapsed = last_tick.elapsed();
                if elapsed.as_millis() >= 250 {
                    let speed = (bytes_since_tick as f64 / elapsed.as_secs_f64()) as u64;
                    let progress = if total_bytes > 0 {
                        (cursor as f64 / total_bytes as f64).min(1.0)
                    } else {
                        0.0
                    };
                    self.update_progress_if_running(
                        &ctx.task_id,
                        ctx.generation,
                        ctx.signal,
                        |t| {
                            t.downloaded_bytes = cursor;
                            t.total_bytes = total_bytes;
                            t.speed_bytes_per_sec = speed;
                            t.progress = progress;
                        },
                    )
                    .await;
                    last_tick = Instant::now();
                    bytes_since_tick = 0;
                }
            }

            file.flush().await?;
            file.sync_all().await?;

            if let Some(exp) = expected_resp_len {
                if received_this_resp != exp {
                    file.set_len(checkpoint_cursor).await?;
                    file.seek(SeekFrom::Start(checkpoint_cursor)).await?;
                    file.sync_all().await?;
                    if has_manifest {
                        manifest.segments[0].verified_len = checkpoint_cursor;
                        manifest.segments[0].verified_sha256 =
                            hex::encode(checkpoint_hasher.finalize());
                        manifest.state = ManifestState::Paused;
                        let _ = self
                            .save_manifest_checked_async(transfer_dir, manifest)
                            .await;
                    }
                    return Err(BiliError::Other(format!(
                        "Incomplete response body: received {received_this_resp} of {exp} bytes"
                    )));
                }
            }

            // A06: Persist verified progress after each completed legal 206 span and continue if short!
            if is_partial {
                let resp_end = resp_end_opt.unwrap_or(0);
                if received_this_resp == 0 || resp_end < checkpoint_cursor {
                    return Err(BiliError::Other(
                        "Range 206 response made zero progress".into(),
                    ));
                }
                if has_manifest {
                    manifest.segments[0].verified_len = cursor;
                    manifest.segments[0].verified_sha256 = hex::encode(hasher.clone().finalize());
                    self.save_manifest_checked(transfer_dir, manifest)?;
                }
                if total_bytes > 0 && cursor >= total_bytes {
                    break;
                }
                continue;
            }

            single_200_complete = true;
            break;
        }

        if let Some(mut f) = file_opt.take() {
            f.flush().await?;
            f.sync_all().await?;
        }

        if cursor == 0 {
            return Err(BiliError::Other("Received empty media response".into()));
        }
        if known_total_at_start > 0 && single_200_complete && cursor != known_total_at_start {
            return Err(BiliError::Other(format!(
                "HTTP 200 body length {cursor} conflicts with known total {known_total_at_start}"
            )));
        }
        if total_bytes > 0 && cursor != total_bytes {
            return Err(BiliError::Other(format!(
                "Incomplete stream download: got {cursor} of {total_bytes} bytes"
            )));
        }
        let final_hash = hex::encode(hasher.finalize());
        if let Some(expected_sha) = trusted_sha256 {
            if !final_hash.eq_ignore_ascii_case(expected_sha) {
                return Err(BiliError::Other(
                    "Stream SHA-256 mismatch against trusted digest".into(),
                ));
            }
        }

        if has_manifest {
            manifest.segments[0].verified_len = cursor;
            manifest.segments[0].verified_sha256 = final_hash;
            manifest.state = ManifestState::Assembled;
            self.save_manifest_checked(transfer_dir, manifest)?;
        }

        self.update_progress_if_running(&ctx.task_id, ctx.generation, ctx.signal, |t| {
            t.downloaded_bytes = cursor;
            t.total_bytes = total_bytes.max(cursor);
            t.progress = 1.0;
        })
        .await;
        Ok((seg_path, cursor))
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_bounded_chunked_transfer(
        &self,
        ctx: &TransferCtx<'_>,
        url: &str,
        label: &str,
        transfer_dir: &Path,
        identity: &MediaIdentity,
        mut source: SourceEvidence,
        existing_manifest: Option<&mut TransferManifest>,
        mut expected_source_digest: Option<String>,
        trusted_sha256: Option<&str>,
    ) -> Result<(PathBuf, u64)> {
        let seg_path = seg_file_path(transfer_dir, 0);
        let mut total_bytes: u64 = source.total_bytes;
        let known_total_at_start = total_bytes;
        let mut expected_etag: Option<String> = source.strong_etag.clone();
        let mut last_tick = Instant::now();
        let mut bytes_since_tick: u64 = 0;

        // A06: Reuse existing compatible `chunked_4m` manifest without resetting!
        let mut manifest_opt: Option<TransferManifest> = match existing_manifest {
            Some(m) if m.transport_mode == "chunked_4m" && !m.segments.is_empty() => {
                total_bytes = m.source.total_bytes;
                expected_etag = m.source.strong_etag.clone().or(expected_etag);
                if expected_source_digest.is_none() {
                    expected_source_digest = Some(m.source.source_id_digest.clone());
                }
                Some(m.clone())
            }
            _ => {
                let tdir_reset = transfer_dir.to_path_buf();
                tokio::task::spawn_blocking(move || reset_transfer_dir(&tdir_reset))
                    .await
                    .map_err(|e| BiliError::Other(format!("重置临时目录任务异常: {e}")))??;
                if total_bytes > 0 {
                    let ws_id = ctx.lease.current_workspace_id().unwrap_or_default();
                    let td = identity.transfer_digest(&ctx.lease.request_digest);
                    let m = TransferManifest::new(
                        ctx.lease.request_digest.clone(),
                        ws_id,
                        td,
                        identity.clone(),
                        source.clone(),
                        "chunked_4m".into(),
                        &[(0, total_bytes - 1)],
                    );
                    self.save_manifest_checked_async(transfer_dir, &m).await?;
                    Some(m)
                } else {
                    None
                }
            }
        };

        let mut offset: u64 = manifest_opt
            .as_ref()
            .and_then(|m| m.segments.first())
            .map(|s| s.verified_len)
            .unwrap_or(0);

        let mut hasher = if offset > 0 {
            let sp = seg_path.clone();
            let off = offset;
            tokio::task::spawn_blocking(move || seed_hasher_from_prefix(&sp, off))
                .await
                .map_err(|e| BiliError::Other(format!("Hash seed error: {e}")))??
        } else {
            Sha256::new()
        };

        let mut file = if offset > 0 {
            let mut f = tokio::fs::OpenOptions::new()
                .write(true)
                .open(&seg_path)
                .await?;
            f.seek(SeekFrom::Start(offset)).await?;
            f
        } else {
            tokio::fs::File::create(&seg_path).await?
        };

        self.update_progress_if_running(&ctx.task_id, ctx.generation, ctx.signal, |t| {
            t.stage_label = label.to_string();
            t.downloaded_bytes = offset;
            t.total_bytes = total_bytes;
            t.progress = if total_bytes > 0 {
                (offset as f64 / total_bytes as f64).min(1.0)
            } else {
                0.0
            };
        })
        .await;

        loop {
            if ctx.signal.is_cancelled() {
                return Err(BiliError::Cancelled);
            }
            if ctx.signal.is_paused() {
                file.flush().await?;
                file.sync_all().await?;
                if let Some(m) = manifest_opt.as_mut() {
                    m.segments[0].verified_len = offset;
                    m.segments[0].verified_sha256 = hex::encode(hasher.finalize());
                    m.state = ManifestState::Paused;
                    self.save_manifest_checked_async(transfer_dir, m).await?;
                }
                return Err(BiliError::Paused);
            }

            let end = if total_bytes > 0 {
                if offset >= total_bytes {
                    break;
                }
                (offset + SUB_CHUNK_BYTES - 1).min(total_bytes - 1)
            } else {
                offset + SUB_CHUNK_BYTES - 1
            };

            let mut headers = self.client.build_media_headers(&ctx.av_id).await;
            let range_val = format!("bytes={offset}-{end}");
            if let Ok(v) = reqwest::header::HeaderValue::from_str(&range_val) {
                headers.insert(RANGE, v);
            }
            headers.insert(
                ACCEPT_ENCODING,
                reqwest::header::HeaderValue::from_static("identity"),
            );
            if let Some(ref etag) = expected_etag {
                if let Ok(v) = reqwest::header::HeaderValue::from_str(etag) {
                    headers.insert(IF_RANGE, v);
                }
            }

            let resp = match ctx
                .signal
                .race(self.client.media_http().get(url).headers(headers).send())
                .await
            {
                Ok(r) => r?,
                Err(BiliError::Paused) => {
                    file.flush().await?;
                    file.sync_all().await?;
                    if let Some(m) = manifest_opt.as_mut() {
                        m.segments[0].verified_len = offset;
                        m.segments[0].verified_sha256 = hex::encode(hasher.finalize());
                        m.state = ManifestState::Paused;
                        self.save_manifest_checked_async(transfer_dir, m).await?;
                    }
                    return Err(BiliError::Paused);
                }
                Err(e) => return Err(e),
            };

            if resp.status() == StatusCode::RANGE_NOT_SATISFIABLE {
                let (has_m, m_total, m_ver, m_etag) = match manifest_opt.as_ref() {
                    Some(m) => (
                        true,
                        m.source.total_bytes,
                        m.segments.first().map(|s| s.verified_len).unwrap_or(0),
                        m.source.strong_etag.as_deref(),
                    ),
                    None => (false, 0, 0, None),
                };
                let resp_src_416 = source_id_digest(resp.url().as_str());
                let src_ok = trusted_sha256.is_some()
                    || expected_source_digest.as_deref() == Some(resp_src_416.as_str());
                let ok_416 = src_ok
                    && is_416_verified_complete(
                        resp.headers(),
                        has_m,
                        m_total,
                        total_bytes,
                        offset,
                        m_ver,
                        m_etag,
                        expected_etag.as_deref(),
                    );
                if ok_416 {
                    break;
                }
                return Err(BiliError::Other(format!(
                    "Chunked HTTP 416 could not be verified (offset={offset}, total={total_bytes}, ok_416={ok_416})"
                )));
            }

            validate_media_http_status(resp.status(), true)?;
            validate_content_encoding(resp.headers())?;

            let resp_src_digest = source_id_digest(resp.url().as_str());
            let is_partial = resp.status() == StatusCode::PARTIAL_CONTENT;
            if is_partial {
                let (_s, resp_end, t, declared_len) = validate_206_response(
                    resp.headers(),
                    offset,
                    Some(end),
                    if total_bytes > 0 {
                        Some(total_bytes)
                    } else {
                        None
                    },
                )?;
                // R2-07: Bind on first response after probe_403; reject any subsequent redirected source change.
                match expected_source_digest.as_deref() {
                    None => {
                        expected_source_digest = Some(resp_src_digest.clone());
                        source.source_id_digest = resp_src_digest.clone();
                    }
                    Some(exp_src) if trusted_sha256.is_none() && exp_src != resp_src_digest => {
                        return Err(BiliError::Other(
                            "Redirected final source changed during chunked 206 transfer".into(),
                        ));
                    }
                    _ => {}
                }
                // NEON-R1-01 / R2-06: Require matching strong ETag on EVERY 206 (including offset 0!)
                let chunk_etag =
                    verify_response_etag(resp.headers(), expected_etag.as_deref(), true)?;
                let covers_all = offset == 0 && t > 0 && resp_end.saturating_add(1) == t;
                if trusted_sha256.is_none() {
                    if offset > 0 && expected_etag.is_none() {
                        return Err(BiliError::Other(
                            "Cannot continue chunked 206 without strong ETag or trusted SHA-256"
                                .into(),
                        ));
                    }
                    if offset == 0 && !covers_all && chunk_etag.is_none() {
                        return Err(BiliError::Other(
                            "Short chunked 206 response without strong ETag cannot be safely continued"
                                .into(),
                        ));
                    }
                }
                let mut bound_new_etag = false;
                if expected_etag.is_none() && chunk_etag.is_some() {
                    expected_etag = chunk_etag.clone();
                    source.strong_etag = chunk_etag;
                    bound_new_etag = true;
                }
                if total_bytes == 0 || manifest_opt.is_none() {
                    total_bytes = t;
                    source.total_bytes = t;
                    source.strong_etag = expected_etag.clone();
                    source.source_id_digest = resp_src_digest;
                    let ws_id = ctx.lease.current_workspace_id().unwrap_or_default();
                    let td = identity.transfer_digest(&ctx.lease.request_digest);
                    let m = TransferManifest::new(
                        ctx.lease.request_digest.clone(),
                        ws_id,
                        td,
                        identity.clone(),
                        source.clone(),
                        "chunked_4m".into(),
                        &[(0, t - 1)],
                    );
                    self.save_manifest_checked_async(transfer_dir, &m).await?;
                    manifest_opt = Some(m);
                } else if bound_new_etag {
                    if let Some(m) = manifest_opt.as_mut() {
                        m.source.strong_etag = expected_etag.clone();
                        self.save_manifest_checked_async(transfer_dir, m).await?;
                    }
                }

                let checkpoint_offset = offset;
                let checkpoint_hasher = hasher.clone();
                let mut stream = resp.bytes_stream();
                let stream_res = self
                    .write_bounded_chunk_stream(
                        ctx,
                        &mut file,
                        &mut stream,
                        &mut hasher,
                        &mut offset,
                        total_bytes,
                        Some(declared_len),
                        &mut last_tick,
                        &mut bytes_since_tick,
                        "Chunked 206 body",
                    )
                    .await;
                let written_chunk = offset.saturating_sub(checkpoint_offset);
                match stream_res {
                    Ok(()) => {}
                    Err(BiliError::Paused) => {
                        file.flush().await?;
                        file.sync_all().await?;
                        if let Some(m) = manifest_opt.as_mut() {
                            m.segments[0].verified_len = offset;
                            m.segments[0].verified_sha256 = hex::encode(hasher.finalize());
                            m.state = ManifestState::Paused;
                            self.save_manifest_checked_async(transfer_dir, m).await?;
                        }
                        return Err(BiliError::Paused);
                    }
                    Err(BiliError::Cancelled) => {
                        return Err(BiliError::Cancelled);
                    }
                    Err(e) => {
                        let rb_res = rollback_file(&mut file, checkpoint_offset).await;
                        if let Some(m) = manifest_opt.as_mut() {
                            m.segments[0].verified_len = checkpoint_offset;
                            m.segments[0].verified_sha256 =
                                hex::encode(checkpoint_hasher.finalize());
                            m.state = ManifestState::Paused;
                            let _ = self.save_manifest_checked_async(transfer_dir, m).await;
                        }
                        rb_res?;
                        return Err(e);
                    }
                }
                if written_chunk != declared_len || resp_end < checkpoint_offset {
                    file.set_len(checkpoint_offset).await?;
                    file.seek(SeekFrom::Start(checkpoint_offset)).await?;
                    file.sync_all().await?;
                    if let Some(m) = manifest_opt.as_mut() {
                        m.segments[0].verified_len = checkpoint_offset;
                        m.segments[0].verified_sha256 = hex::encode(checkpoint_hasher.finalize());
                        m.state = ManifestState::Paused;
                        let _ = self.save_manifest_checked_async(transfer_dir, m).await;
                    }
                    return Err(BiliError::Other(format!(
                        "Truncated chunked 206 body: got {written_chunk} of {declared_len} bytes"
                    )));
                }
                file.flush().await?;
                file.sync_all().await?;
                if let Some(m) = manifest_opt.as_mut() {
                    m.segments[0].verified_len = offset;
                    m.segments[0].verified_sha256 = hex::encode(hasher.clone().finalize());
                    self.save_manifest_checked_async(transfer_dir, m).await?;
                }
                if offset >= total_bytes {
                    break;
                }
            } else if offset == 0 {
                // Full 200 OK at offset 0 is acceptable only with clear completion boundary and non-shrinking length.
                let cl = parse_content_length_strict(resp.headers())?;
                if let Some(len) = cl {
                    if known_total_at_start > 0 && len != known_total_at_start {
                        return Err(BiliError::Other(format!(
                            "HTTP 200 Content-Length {len} conflicts with known total {known_total_at_start}"
                        )));
                    }
                    total_bytes = len;
                }
                // NEON-R1-01 / R2-07 / R2-09: Replace manifest strong ETag & final source digest unconditionally on 200 OK.
                let resp_etag = parse_strong_etag(resp.headers())?;
                source.strong_etag = resp_etag.clone();
                source.source_id_digest = resp_src_digest.clone();
                if let Some(m) = manifest_opt.as_mut() {
                    m.source.strong_etag = resp_etag;
                    m.source.source_id_digest = resp_src_digest;
                    m.segments[0].verified_len = 0;
                    m.segments[0].verified_sha256 = empty_sha256_hex();
                    self.save_manifest_checked_async(transfer_dir, m).await?;
                }
                hasher = Sha256::new();
                let mut stream = resp.bytes_stream();
                let stream_res = self
                    .write_bounded_chunk_stream(
                        ctx,
                        &mut file,
                        &mut stream,
                        &mut hasher,
                        &mut offset,
                        total_bytes,
                        cl,
                        &mut last_tick,
                        &mut bytes_since_tick,
                        "HTTP 200 body",
                    )
                    .await;
                match stream_res {
                    Ok(()) => {}
                    Err(BiliError::Paused) => {
                        file.flush().await?;
                        file.sync_all().await?;
                        if let Some(m) = manifest_opt.as_mut() {
                            m.segments[0].verified_len = offset;
                            m.segments[0].verified_sha256 = hex::encode(hasher.finalize());
                            m.state = ManifestState::Paused;
                            self.save_manifest_checked_async(transfer_dir, m).await?;
                        }
                        return Err(BiliError::Paused);
                    }
                    Err(BiliError::Cancelled) => {
                        return Err(BiliError::Cancelled);
                    }
                    Err(e) => {
                        let rb_res = rollback_file(&mut file, 0).await;
                        if let Some(m) = manifest_opt.as_mut() {
                            m.segments[0].verified_len = 0;
                            m.segments[0].verified_sha256 = empty_sha256_hex();
                            m.state = ManifestState::Paused;
                            let _ = self.save_manifest_checked_async(transfer_dir, m).await;
                        }
                        rb_res?;
                        return Err(e);
                    }
                }
                if let Some(exp) = cl {
                    if offset != exp {
                        rollback_file(&mut file, 0).await?;
                        return Err(BiliError::Other(format!(
                            "Incomplete 200 OK body in chunked fallback: {offset}/{exp}"
                        )));
                    }
                }
                break;
            } else {
                return Err(BiliError::Other(format!(
                    "Server returned HTTP {} instead of 206 Partial Content at offset {offset}",
                    resp.status()
                )));
            }
        }

        file.flush().await?;
        file.sync_all().await?;
        drop(file);

        if offset == 0 || (total_bytes > 0 && offset != total_bytes) {
            return Err(BiliError::Other(format!(
                "Incomplete chunked download: got {offset} of {total_bytes} bytes"
            )));
        }
        let final_hash = hex::encode(hasher.finalize());
        if let Some(expected_sha) = trusted_sha256 {
            if !final_hash.eq_ignore_ascii_case(expected_sha) {
                return Err(BiliError::Other(
                    "Chunked file SHA-256 mismatch against trusted digest".into(),
                ));
            }
        }
        if let Some(mut m) = manifest_opt {
            m.segments[0].verified_len = offset;
            m.segments[0].verified_sha256 = final_hash;
            m.state = ManifestState::Assembled;
            self.save_manifest_checked_async(transfer_dir, &m).await?;
        }

        self.update_progress_if_running(&ctx.task_id, ctx.generation, ctx.signal, |t| {
            t.downloaded_bytes = offset;
            t.total_bytes = total_bytes.max(offset);
            t.progress = 1.0;
        })
        .await;
        Ok((seg_path, offset))
    }

    async fn find_existing_downloaded_file(
        &self,
        clip: &ClipInfo,
        qn: u32,
        mode: DownloadMode,
        cfg: &AppConfig,
    ) -> Option<(String, Option<String>)> {
        let matches = self.history.read().await.find_matching(
            &clip.av_id,
            clip.page,
            qn,
            cfg.repo_definition_strict_mode,
        );
        if !matches.is_empty() {
            for entry in &matches {
                if clip.cid > 0 && entry.cid > 0 && entry.cid != clip.cid {
                    continue;
                }
                let p = Path::new(&entry.output_path);
                if history_entry_matches_download_mode(
                    entry,
                    p,
                    clip,
                    qn,
                    mode,
                    &cfg.suffix_for_audio_only,
                ) && self
                    .platform
                    .output_exists(entry.output_path.clone(), entry.content_uri.clone())
                    .await
                {
                    return Some((entry.output_path.clone(), entry.content_uri.clone()));
                }
            }
            return None;
        }

        // Without any history entry we cannot tell whether an existing plain `.mp4` on disk
        // was produced by `All` (with audio) or `VideoOnly` (silent), so never guess-skip
        // normal video resources for those modes. Special resources and AudioOnly keep using
        // the extension-based disk fallback.
        let is_special_resource = clip.av_id.starts_with("cv")
            || clip.av_id.starts_with("opus")
            || clip.av_id.starts_with("au")
            || qn == 800
            || qn == 801;
        if !is_special_resource && matches!(mode, DownloadMode::All | DownloadMode::VideoOnly) {
            return None;
        }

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
            let candidate_str = candidate.to_string_lossy().to_string();
            if self
                .platform
                .output_exists(candidate_str.clone(), None)
                .await
            {
                return Some((candidate_str, None));
            }
        }
        None
    }

    async fn store_lease_if_active(
        &self,
        task_id: &str,
        generation: Generation,
        lease: Arc<WorkspaceLease>,
    ) {
        let mut q = self.queue.write().await;
        if let Some(entry) = q.entries.get_mut(task_id) {
            if entry.generation == generation && entry.phase != TaskPhase::Settled {
                entry.workspace = Some(lease);
            }
        }
    }

    async fn record_published_main(
        &self,
        task_id: &str,
        generation: Generation,
        signal: &TaskSignal,
        checkpoint: PublishedMainCheckpoint,
    ) {
        if task_id.is_empty() {
            return;
        }
        let mut q = self.queue.write().await;
        if let Some(entry) = q.entries.get_mut(task_id) {
            if entry.generation == generation
                && entry.phase == TaskPhase::Committing
                && entry.control.signal.same_instance(signal)
            {
                entry.published_main = Some(checkpoint);
            }
        }
    }

    async fn get_published_main(
        &self,
        task_id: &str,
        generation: Generation,
    ) -> Option<PublishedMainCheckpoint> {
        if task_id.is_empty() {
            return None;
        }
        let q = self.queue.read().await;
        let entry = q.entries.get(task_id)?;
        if entry.generation == generation {
            entry.published_main.clone()
        } else {
            None
        }
    }

    async fn clear_published_main(&self, task_id: &str, generation: Generation) {
        if task_id.is_empty() {
            return;
        }
        let mut q = self.queue.write().await;
        if let Some(entry) = q.entries.get_mut(task_id) {
            if entry.generation == generation {
                entry.published_main = None;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn write_bounded_chunk_stream<S, B>(
        &self,
        ctx: &TransferCtx<'_>,
        file: &mut tokio::fs::File,
        stream: &mut S,
        hasher: &mut Sha256,
        offset: &mut u64,
        total_bytes: u64,
        declared_len: Option<u64>,
        last_tick: &mut Instant,
        bytes_since_tick: &mut u64,
        body_label: &str,
    ) -> Result<()>
    where
        S: futures_util::Stream<Item = std::result::Result<B, reqwest::Error>> + Unpin,
        B: AsRef<[u8]>,
    {
        let mut written_this_resp: u64 = 0;
        while let Some(part) = ctx.signal.race(stream.next()).await? {
            let bytes = part?;
            let slice = bytes.as_ref();
            let n = slice.len() as u64;
            if let Some(max_len) = declared_len {
                if written_this_resp.saturating_add(n) > max_len {
                    return Err(BiliError::Other(format!(
                        "{body_label} exceeded declared length ({} > {max_len})",
                        written_this_resp.saturating_add(n)
                    )));
                }
            }
            file.write_all(slice).await?;
            hasher.update(slice);
            *offset = offset.saturating_add(n);
            written_this_resp = written_this_resp.saturating_add(n);
            *bytes_since_tick = bytes_since_tick.saturating_add(n);

            let elapsed = last_tick.elapsed();
            if elapsed.as_millis() >= 250 {
                let speed = (*bytes_since_tick as f64 / elapsed.as_secs_f64()) as u64;
                let progress = if total_bytes > 0 {
                    (*offset as f64 / total_bytes as f64).min(1.0)
                } else {
                    0.0
                };
                let cur_offset = *offset;
                self.update_progress_if_running(&ctx.task_id, ctx.generation, ctx.signal, |t| {
                    t.downloaded_bytes = cur_offset;
                    t.total_bytes = total_bytes;
                    t.speed_bytes_per_sec = speed;
                    t.progress = progress;
                })
                .await;
                *last_tick = Instant::now();
                *bytes_since_tick = 0;
            }
        }
        Ok(())
    }

    async fn is_in_committing(&self, task_id: &str, generation: Generation) -> bool {
        if task_id.is_empty() {
            return false;
        }
        let q = self.queue.read().await;
        q.entries
            .get(task_id)
            .is_some_and(|e| e.generation == generation && e.phase == TaskPhase::Committing)
    }

    async fn try_enter_committing(
        &self,
        task_id: &str,
        generation: Generation,
        signal: &TaskSignal,
    ) -> bool {
        let mut q = self.queue.write().await;
        let Some(entry) = q.entries.get_mut(task_id) else {
            return false;
        };
        if entry.generation != generation
            || entry.phase != TaskPhase::Running
            || !entry.control.signal.same_instance(signal)
            || signal.is_paused()
            || signal.is_cancelled()
        {
            return false;
        }
        entry.phase = TaskPhase::Committing;
        entry.snapshot.stage_label = "正在提交成品...".into();
        entry.snapshot.speed_bytes_per_sec = 0;
        let snap = entry.snapshot.clone();
        QueueState::emit(&self.events_tx, &snap);
        true
    }

    async fn update_committing_stage(
        &self,
        task_id: &str,
        generation: Generation,
        signal: &TaskSignal,
        label: &'static str,
    ) {
        if task_id.is_empty() {
            return;
        }
        let mut q = self.queue.write().await;
        if let Some(entry) = q.entries.get_mut(task_id) {
            if entry.generation == generation
                && entry.phase == TaskPhase::Committing
                && entry.control.signal.same_instance(signal)
            {
                entry.snapshot.stage_label = label.into();
                let snap = entry.snapshot.clone();
                QueueState::emit(&self.events_tx, &snap);
            }
        }
    }

    async fn update_progress_if_running<F>(
        &self,
        task_id: &str,
        generation: Generation,
        signal: &TaskSignal,
        f: F,
    ) where
        F: FnOnce(&mut DownloadTaskSnapshot),
    {
        if task_id.is_empty() || signal.is_paused() || signal.is_cancelled() {
            return;
        }
        let updated = {
            let mut q = self.queue.write().await;
            if let Some(entry) = q.entries.get_mut(task_id) {
                if entry.generation == generation
                    && entry.phase == TaskPhase::Running
                    && entry.control.signal.same_instance(signal)
                    && entry.snapshot.status == TaskStatus::Downloading
                {
                    f(&mut entry.snapshot);
                    let snap = entry.snapshot.clone();
                    QueueState::emit(&self.events_tx, &snap);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if updated {
            self.persist_queue_throttled().await;
        }
    }

    async fn update_entry_if_running<F>(
        &self,
        task_id: &str,
        generation: Generation,
        signal: &TaskSignal,
        f: F,
    ) where
        F: FnOnce(&mut DownloadTaskSnapshot),
    {
        if task_id.is_empty() || signal.is_paused() || signal.is_cancelled() {
            return;
        }
        let mut q = self.queue.write().await;
        if let Some(entry) = q.entries.get_mut(task_id) {
            if entry.generation == generation
                && entry.phase == TaskPhase::Running
                && entry.control.signal.same_instance(signal)
            {
                f(&mut entry.snapshot);
                let snap = entry.snapshot.clone();
                QueueState::emit(&self.events_tx, &snap);
            }
        }
    }

    async fn settle_skipped(
        &self,
        task_id: &str,
        generation: Generation,
        existing_path: String,
        content_uri: Option<String>,
    ) {
        let notify = {
            let mut q = self.queue.write().await;
            let mut notify = None;
            if let Some(entry) = q.entries.get_mut(task_id) {
                if entry.generation == generation && entry.phase == TaskPhase::Committing {
                    entry.phase = TaskPhase::Settled;
                    entry.has_executor = false;
                    entry.workspace = None;
                    entry.published_main = None;
                    entry.snapshot.status = TaskStatus::Skipped;
                    entry.snapshot.stage_label = "本地文件已存在，已跳过".into();
                    entry.snapshot.output_path = Some(existing_path);
                    entry.snapshot.content_uri = content_uri;
                    entry.snapshot.progress = 1.0;
                    entry.snapshot.speed_bytes_per_sec = 0;
                    let snap = entry.snapshot.clone();
                    let ctrl = entry.control.clone();
                    q.release_owner(task_id);
                    QueueState::emit(&self.events_tx, &snap);
                    notify = Some((ctrl, snap));
                }
            }
            notify
        };
        if notify.is_some() {
            self.persist_queue_now().await;
        }
        if let Some((ctrl, snap)) = notify {
            ctrl.notify_settled(snap);
        }
    }

    async fn settle_completed(
        &self,
        task_id: &str,
        generation: Generation,
        real_qn: u32,
        output_path: String,
        content_uri: Option<String>,
        sidecar_notice: Option<String>,
    ) {
        let notify = {
            let mut q = self.queue.write().await;
            let mut notify = None;
            if let Some(entry) = q.entries.get_mut(task_id) {
                if entry.generation == generation && entry.phase == TaskPhase::Committing {
                    entry.phase = TaskPhase::Settled;
                    entry.has_executor = false;
                    entry.workspace = None;
                    entry.published_main = None;
                    entry.snapshot.status = TaskStatus::Completed;
                    entry.snapshot.real_qn = real_qn;
                    entry.snapshot.stage_label = "已完成".into();
                    entry.snapshot.progress = 1.0;
                    entry.snapshot.speed_bytes_per_sec = 0;
                    entry.snapshot.output_path = Some(output_path);
                    entry.snapshot.content_uri = content_uri;
                    entry.snapshot.error = None;
                    if let Some(sn) = sidecar_notice {
                        entry.snapshot.notice = match entry.snapshot.notice.take() {
                            Some(prev) => Some(format!("{prev}；{sn}")),
                            None => Some(sn),
                        };
                    }
                    let snap = entry.snapshot.clone();
                    let ctrl = entry.control.clone();
                    q.release_owner(task_id);
                    QueueState::emit(&self.events_tx, &snap);
                    notify = Some((ctrl, snap));
                }
            }
            notify
        };
        if notify.is_some() {
            self.persist_queue_now().await;
        }
        if let Some((ctrl, snap)) = notify {
            ctrl.notify_settled(snap);
        }
    }

    /// NEON-R1-02: Atomically arbitrate failure vs accepted pause/cancel under QueueState write lock.
    /// Guarantees an already-accepted pause/cancel (including during lock contention, lock I/O error,
    /// or retry exhaustion) can NEVER be overwritten by `Failed`.
    #[allow(clippy::too_many_arguments)]
    async fn settle_failure_or_stop(
        &self,
        task_id: &str,
        generation: Generation,
        signal: &TaskSignal,
        permit: &mut Option<ConcurrencyPermit>,
        lease: &mut Option<Arc<WorkspaceLease>>,
        active_lease: &Arc<std::sync::Mutex<Option<Arc<WorkspaceLease>>>>,
        error: Option<String>,
    ) {
        enum Action {
            Done,
            Cancel,
            Pause,
        }
        let mut done_notify: Option<(ActiveControl, DownloadTaskSnapshot)> = None;
        let action = {
            let mut q = self.queue.write().await;
            let Some(entry) = q.entries.get_mut(task_id) else {
                *active_lease.lock().unwrap_or_else(|e| e.into_inner()) = None;
                drop(lease.take());
                drop(permit.take());
                return;
            };
            if entry.generation != generation
                || !entry.control.signal.same_instance(signal)
                || entry.phase == TaskPhase::Settled
            {
                Action::Done
            } else if entry.phase == TaskPhase::Committing {
                // Once Committing, new pause/cancel requests are rejected; commit failure settles Failed.
                *active_lease.lock().unwrap_or_else(|e| e.into_inner()) = None;
                drop(lease.take());
                drop(permit.take());
                entry.phase = TaskPhase::Settled;
                entry.has_executor = false;
                entry.workspace = None;
                entry.snapshot.status = TaskStatus::Failed;
                entry.snapshot.stage_label = "下载失败".into();
                entry.snapshot.speed_bytes_per_sec = 0;
                entry.snapshot.error = error;
                let snap = entry.snapshot.clone();
                let ctrl = entry.control.clone();
                q.release_owner(task_id);
                QueueState::emit(&self.events_tx, &snap);
                done_notify = Some((ctrl, snap));
                Action::Done
            } else if entry.phase == TaskPhase::Cancelling || signal.is_cancelled() {
                Action::Cancel
            } else if entry.phase == TaskPhase::Pausing || signal.is_paused() {
                Action::Pause
            } else {
                // Still Running with no accepted stop: settle Failed and release resources atomically.
                *active_lease.lock().unwrap_or_else(|e| e.into_inner()) = None;
                drop(lease.take());
                drop(permit.take());
                entry.phase = TaskPhase::Settled;
                entry.has_executor = false;
                entry.workspace = None;
                entry.snapshot.status = TaskStatus::Failed;
                entry.snapshot.stage_label = "下载失败".into();
                entry.snapshot.speed_bytes_per_sec = 0;
                entry.snapshot.error = error;
                let snap = entry.snapshot.clone();
                let ctrl = entry.control.clone();
                q.release_owner(task_id);
                QueueState::emit(&self.events_tx, &snap);
                done_notify = Some((ctrl, snap));
                Action::Done
            }
        };
        match action {
            Action::Done => {
                *active_lease.lock().unwrap_or_else(|e| e.into_inner()) = None;
                drop(lease.take());
                drop(permit.take());
                if done_notify.is_some() {
                    self.persist_queue_now().await;
                }
                if let Some((ctrl, snap)) = done_notify {
                    ctrl.notify_settled(snap);
                }
            }
            Action::Cancel => {
                self.finish_cancel_and_cleanup(
                    task_id,
                    generation,
                    signal,
                    permit,
                    lease,
                    active_lease,
                )
                .await;
            }
            Action::Pause => {
                self.finish_or_upgrade_pause(
                    task_id,
                    generation,
                    signal,
                    permit,
                    lease,
                    active_lease,
                )
                .await;
            }
        }
    }

    async fn settle_terminal(
        &self,
        task_id: &str,
        generation: Generation,
        status: TaskStatus,
        stage_label: &str,
        output_path: Option<String>,
        error: Option<String>,
    ) {
        let notify = {
            let mut q = self.queue.write().await;
            let mut notify = None;
            if let Some(entry) = q.entries.get_mut(task_id) {
                if entry.generation == generation && entry.phase != TaskPhase::Settled {
                    entry.phase = TaskPhase::Settled;
                    entry.has_executor = false;
                    entry.workspace = None;
                    entry.snapshot.status = status;
                    entry.snapshot.stage_label = stage_label.into();
                    entry.snapshot.speed_bytes_per_sec = 0;
                    if output_path.is_some() {
                        entry.snapshot.output_path = output_path;
                    }
                    entry.snapshot.error = error;
                    let snap = entry.snapshot.clone();
                    let ctrl = entry.control.clone();
                    q.release_owner(task_id);
                    QueueState::emit(&self.events_tx, &snap);
                    notify = Some((ctrl, snap));
                }
            }
            notify
        };
        if notify.is_some() {
            self.persist_queue_now().await;
        }
        if let Some((ctrl, snap)) = notify {
            ctrl.notify_settled(snap);
        }
    }
}

/// Tracks active detached writer tasks (workers + progress reporter) for a task run so
/// `ExecutorDropGuard` waits for EVERY writer to exit before releasing `WorkspaceLease`
/// and `owners` (R2-02 / A07).
#[derive(Clone)]
struct ActiveWriters {
    tx: Arc<watch::Sender<usize>>,
    rx: watch::Receiver<usize>,
}

impl ActiveWriters {
    fn new() -> Self {
        let (tx, rx) = watch::channel(0usize);
        Self {
            tx: Arc::new(tx),
            rx,
        }
    }

    fn enter(&self) -> ActiveWriterGuard {
        self.tx.send_modify(|c| *c += 1);
        ActiveWriterGuard {
            tx: self.tx.clone(),
        }
    }

    async fn wait_all_exited(&self) {
        let mut rx = self.rx.clone();
        let _ = rx.wait_for(|&c| c == 0).await;
    }
}

struct ActiveWriterGuard {
    tx: Arc<watch::Sender<usize>>,
}

impl Drop for ActiveWriterGuard {
    fn drop(&mut self) {
        self.tx.send_modify(|c| *c = c.saturating_sub(1));
    }
}

/// Ensures an unexpected panic inside `run_task` never leaves an entry permanently stuck
/// in `Running` / `Pausing` / `Cancelling` or leaking its `owners` reservation, AND
/// waits for all active workers/reporters to exit before releasing `WorkspaceLease` / `owners`.
struct ExecutorDropGuard {
    manager: DownloadManager,
    task_id: String,
    generation: Generation,
    signal: TaskSignal,
    writers: ActiveWriters,
    active_lease: Arc<std::sync::Mutex<Option<Arc<WorkspaceLease>>>>,
    armed: bool,
}

impl Drop for ExecutorDropGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // A07 / R2-02: Immediately signal all child workers/FFmpeg to stop, then wait for
        // EVERY active writer to exit BEFORE dropping WorkspaceLease or releasing `owners`!
        self.signal.cancel();
        let mgr = self.manager.clone();
        let tid = self.task_id.clone();
        let gen = self.generation;
        let writers = self.writers.clone();
        let held_lease = self
            .active_lease
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        tokio::spawn(async move {
            writers.wait_all_exited().await;
            drop(held_lease);
            mgr.settle_terminal(
                &tid,
                gen,
                TaskStatus::Failed,
                "执行器异常终止",
                None,
                Some("下载执行器异常退出，已触发停止并释放资源占用".into()),
            )
            .await;
        });
    }
}

struct PausedCancelDropGuard {
    manager: DownloadManager,
    task_id: String,
    generation: Generation,
    workspace: Arc<std::sync::Mutex<Option<Arc<WorkspaceLease>>>>,
    control: ActiveControl,
    armed: bool,
}

impl Drop for PausedCancelDropGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mgr = self.manager.clone();
        let tid = self.task_id.clone();
        let gen = self.generation;
        let lease = self
            .workspace
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let control = self.control.clone();
        tokio::spawn(async move {
            drop(lease);
            let snap_opt = {
                let mut q = mgr.queue.write().await;
                if let Some(entry) = q.entries.get_mut(&tid) {
                    if entry.generation == gen {
                        entry.phase = TaskPhase::Settled;
                        entry.has_executor = false;
                        entry.workspace = None;
                        entry.snapshot.speed_bytes_per_sec = 0;
                        entry.snapshot.status = TaskStatus::Failed;
                        entry.snapshot.stage_label = "取消清理异常终止".into();
                        entry.snapshot.error = Some("取消清理任务异常退出，已释放资源占用".into());
                        let snap = entry.snapshot.clone();
                        q.release_owner(&tid);
                        QueueState::emit(&mgr.events_tx, &snap);
                        Some(snap)
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            if let Some(snap) = snap_opt {
                control.notify_settled(snap);
            }
        });
    }
}

struct WorkerAbortGuard {
    stop: WorkerStop,
    armed: bool,
}

impl Drop for WorkerAbortGuard {
    fn drop(&mut self) {
        if self.armed {
            self.stop.abort_peers();
        }
    }
}

fn permit_none() -> Option<ConcurrencyPermit> {
    None
}

struct TransferCtx<'a> {
    task_id: String,
    generation: Generation,
    av_id: String,
    stage_label: String,
    cfg: &'a AppConfig,
    signal: &'a TaskSignal,
    lease: &'a Arc<WorkspaceLease>,
    writers: &'a ActiveWriters,
}

struct CommittedOutcome {
    output_path: String,
    file_size: u64,
    content_uri: Option<String>,
    real_qn: u32,
    sidecar_notice: Option<String>,
}

struct SegmentOutcome {
    index: usize,
    verified_len: u64,
    verified_sha256: String,
    observed_etag: Option<String>,
    observed_source_digest: Option<String>,
    err: Option<BiliError>,
    protocol_invalidated: bool,
}

#[allow(clippy::too_many_arguments)]
async fn download_segment_worker(
    client: &BiliClient,
    url: &str,
    av_id: &str,
    seg_path: &Path,
    index: usize,
    seg_start: u64,
    seg_end: u64,
    total_bytes: u64,
    initial_verified_len: u64,
    expected_etag: Option<&str>,
    expected_source_digest: &str,
    has_trusted_sha: bool,
    shared_downloaded: &Arc<AtomicU64>,
    stop: &WorkerStop,
    ckpt_tx: mpsc::Sender<(usize, u64, String)>,
) -> SegmentOutcome {
    let expected_len = seg_end - seg_start + 1;
    let mut checkpoint_len = initial_verified_len.min(expected_len);

    // Seed incremental SHA-256 hasher strictly from already verified prefix.
    let mut checkpoint_hasher = if checkpoint_len > 0 {
        let sp = seg_path.to_path_buf();
        let vl = checkpoint_len;
        match tokio::task::spawn_blocking(move || seed_hasher_from_prefix(&sp, vl)).await {
            Ok(Ok(h)) => h,
            Ok(Err(e)) => {
                return SegmentOutcome {
                    index,
                    verified_len: 0,
                    verified_sha256: empty_sha256_hex(),
                    observed_etag: None,
                    observed_source_digest: None,
                    err: Some(e),
                    protocol_invalidated: true,
                };
            }
            Err(e) => {
                return SegmentOutcome {
                    index,
                    verified_len: 0,
                    verified_sha256: empty_sha256_hex(),
                    observed_etag: None,
                    observed_source_digest: None,
                    err: Some(BiliError::Other(format!("Segment hash seed panic: {e}"))),
                    protocol_invalidated: true,
                };
            }
        }
    } else {
        Sha256::new()
    };

    if checkpoint_len == expected_len {
        let hash_hex = hex::encode(checkpoint_hasher.finalize());
        return SegmentOutcome {
            index,
            verified_len: checkpoint_len,
            verified_sha256: hash_hex,
            observed_etag: expected_etag.map(ToString::to_string),
            observed_source_digest: Some(expected_source_digest.to_string()),
            err: None,
            protocol_invalidated: false,
        };
    }

    let file_res = if checkpoint_len > 0 {
        tokio::fs::OpenOptions::new()
            .write(true)
            .open(seg_path)
            .await
    } else {
        tokio::fs::File::create(seg_path).await
    };
    let mut file = match file_res {
        Ok(mut f) => {
            if checkpoint_len > 0 {
                if let Err(e) = f.seek(SeekFrom::Start(checkpoint_len)).await {
                    return SegmentOutcome {
                        index,
                        verified_len: checkpoint_len,
                        verified_sha256: hex::encode(checkpoint_hasher.finalize()),
                        observed_etag: None,
                        observed_source_digest: None,
                        err: Some(BiliError::Io(e)),
                        protocol_invalidated: false,
                    };
                }
            }
            f
        }
        Err(e) => {
            return SegmentOutcome {
                index,
                verified_len: checkpoint_len,
                verified_sha256: hex::encode(checkpoint_hasher.finalize()),
                observed_etag: None,
                observed_source_digest: None,
                err: Some(BiliError::Io(e)),
                protocol_invalidated: false,
            };
        }
    };

    let mut cursor = seg_start + checkpoint_len;
    let mut final_err: Option<BiliError> = None;
    let mut protocol_invalidated = false;
    let mut observed_etag: Option<String> = expected_etag
        .filter(|_| checkpoint_len > 0)
        .map(ToString::to_string);
    let mut observed_source_digest: Option<String> = if checkpoint_len > 0 {
        Some(expected_source_digest.to_string())
    } else {
        None
    };

    while cursor <= seg_end {
        if let Err(e) = stop.check() {
            final_err = Some(e);
            break;
        }

        let sub_end = (cursor + SUB_CHUNK_BYTES - 1).min(seg_end);
        let mut last_err: Option<BiliError> = None;

        for attempt in 0..MAX_SUB_CHUNK_ATTEMPTS {
            let mut headers = client.build_media_headers(av_id).await;
            let range_val = format!("bytes={cursor}-{sub_end}");
            if let Ok(v) = reqwest::header::HeaderValue::from_str(&range_val) {
                headers.insert(RANGE, v);
            }
            headers.insert(
                ACCEPT_ENCODING,
                reqwest::header::HeaderValue::from_static("identity"),
            );
            if let Some(etag) = expected_etag {
                if let Ok(v) = reqwest::header::HeaderValue::from_str(etag) {
                    headers.insert(IF_RANGE, v);
                }
            }

            let send_res = stop
                .race(client.media_http().get(url).headers(headers).send())
                .await;
            let resp = match send_res {
                Ok(Ok(r)) => {
                    if r.status().is_success() || r.status() == StatusCode::PARTIAL_CONTENT {
                        r
                    } else {
                        last_err = Some(BiliError::Other(format!(
                            "Segment server returned HTTP {}",
                            r.status().as_u16()
                        )));
                        if attempt + 1 < MAX_SUB_CHUNK_ATTEMPTS {
                            let delay = Duration::from_millis(500 * (1u64 << attempt));
                            if let Err(se) = stop.race(tokio::time::sleep(delay)).await {
                                last_err = Some(se);
                                break;
                            }
                            continue;
                        }
                        break;
                    }
                }
                Ok(Err(e)) => {
                    last_err = Some(BiliError::Http(e));
                    if attempt + 1 < MAX_SUB_CHUNK_ATTEMPTS {
                        let delay = Duration::from_millis(500 * (1u64 << attempt));
                        if let Err(se) = stop.race(tokio::time::sleep(delay)).await {
                            last_err = Some(se);
                            break;
                        }
                        continue;
                    }
                    break;
                }
                Err(e) => {
                    last_err = Some(e);
                    break;
                }
            };

            // Strictly reject 200 OK or any non-206 response on a segment worker (NEVER append!).
            if resp.status() != StatusCode::PARTIAL_CONTENT {
                protocol_invalidated = true;
                last_err = Some(BiliError::Other(format!(
                    "Segment server returned HTTP {} instead of 206 Partial Content",
                    resp.status()
                )));
                break;
            }

            // Strictly validate Content-Range start/end/total, Content-Length, and Content-Encoding.
            let (_s, resp_end, _total, declared_len) = match validate_206_response(
                resp.headers(),
                cursor,
                Some(sub_end),
                Some(total_bytes),
            ) {
                Ok(v) => v,
                Err(e) => {
                    protocol_invalidated = true;
                    last_err = Some(e);
                    break;
                }
            };

            // R2-07: Verify redirected final source matches probe source before writing ANY bytes.
            let resp_src_digest = source_id_digest(resp.url().as_str());
            if !has_trusted_sha && resp_src_digest != expected_source_digest {
                protocol_invalidated = true;
                last_err = Some(BiliError::Other(
                    "Redirected final source changed on segment worker response".into(),
                ));
                break;
            }

            // Verify strong ETag hasn't rotated mid-transfer (A01 / A03 / NEON-R1-01 / R2-06: including first 206!).
            let got_etag = match verify_response_etag(resp.headers(), expected_etag, true) {
                Ok(e) => e,
                Err(e) => {
                    protocol_invalidated = true;
                    last_err = Some(e);
                    break;
                }
            };
            if !has_trusted_sha && got_etag.is_none() {
                protocol_invalidated = true;
                last_err = Some(BiliError::Other(
                    "Segment worker response missing strong ETag".into(),
                ));
                break;
            }
            observed_etag = got_etag;
            observed_source_digest = Some(resp_src_digest);

            // A03: Track in-flight received bytes SEPARATELY from `checkpoint_len` / `checkpoint_hasher`!
            let mut in_flight_hasher = checkpoint_hasher.clone();
            let mut in_flight_cursor = cursor;
            let mut written_this_resp: u64 = 0;
            let mut stream = resp.bytes_stream();
            let mut sub_err: Option<BiliError> = None;

            loop {
                let next_part = match stop.race(stream.next()).await {
                    Ok(p) => p,
                    Err(e) => {
                        sub_err = Some(e);
                        break;
                    }
                };
                let Some(part) = next_part else {
                    break;
                };
                match part {
                    Ok(bytes) => {
                        let n = bytes.len() as u64;
                        // NEVER truncate excess bytes to mask a protocol violation (A03)!
                        if written_this_resp + n > declared_len {
                            sub_err = Some(BiliError::Other(format!(
                                "Segment response body exceeded declared length ({} > {declared_len})",
                                written_this_resp + n
                            )));
                            break;
                        }
                        if let Err(e) = file.write_all(&bytes).await {
                            sub_err = Some(BiliError::Io(e));
                            break;
                        }
                        in_flight_hasher.update(&bytes);
                        in_flight_cursor += n;
                        written_this_resp += n;
                        shared_downloaded.fetch_add(n, Ordering::Relaxed);
                    }
                    Err(e) => {
                        sub_err = Some(BiliError::Http(e));
                        break;
                    }
                }
            }

            // Flush before advancing ANY checkpoint state!
            if let Err(e) = file.flush().await {
                subtract_atomic_saturating(shared_downloaded, written_this_resp);
                let rollback_ok = file.set_len(checkpoint_len).await.is_ok()
                    && file.seek(SeekFrom::Start(checkpoint_len)).await.is_ok()
                    && file.sync_all().await.is_ok();
                if !rollback_ok {
                    subtract_atomic_saturating(shared_downloaded, checkpoint_len);
                    checkpoint_len = 0;
                    checkpoint_hasher = Sha256::new();
                    cursor = seg_start;
                    let _ = file.set_len(0).await;
                    let _ = file.seek(SeekFrom::Start(0)).await;
                    let _ = file.sync_all().await;
                }
                protocol_invalidated = true;
                last_err = Some(BiliError::Io(e));
                break;
            }

            // On clean Pause mid-response (no protocol violation), seal continuous verified bytes.
            if matches!(sub_err, Some(BiliError::Paused)) {
                if let Err(e) = file.sync_all().await {
                    subtract_atomic_saturating(shared_downloaded, written_this_resp);
                    let rollback_ok = file.set_len(checkpoint_len).await.is_ok()
                        && file.seek(SeekFrom::Start(checkpoint_len)).await.is_ok();
                    if !rollback_ok {
                        subtract_atomic_saturating(shared_downloaded, checkpoint_len);
                        checkpoint_len = 0;
                        checkpoint_hasher = Sha256::new();
                        cursor = seg_start;
                        let _ = file.set_len(0).await;
                        let _ = file.seek(SeekFrom::Start(0)).await;
                    }
                    protocol_invalidated = true;
                    last_err = Some(BiliError::Io(e));
                } else {
                    checkpoint_len += written_this_resp;
                    checkpoint_hasher = in_flight_hasher;
                    cursor = in_flight_cursor;
                    last_err = sub_err;
                }
                break;
            }

            if matches!(sub_err, Some(BiliError::Cancelled)) {
                last_err = sub_err;
                break;
            }

            if sub_err.is_none() && written_this_resp == declared_len && resp_end >= cursor {
                // Response completely verified -> promote in-flight progress to durable checkpoint!
                if let Err(e) = file.sync_all().await {
                    subtract_atomic_saturating(shared_downloaded, written_this_resp);
                    let rollback_ok = file.set_len(checkpoint_len).await.is_ok()
                        && file.seek(SeekFrom::Start(checkpoint_len)).await.is_ok();
                    if !rollback_ok {
                        subtract_atomic_saturating(shared_downloaded, checkpoint_len);
                        checkpoint_len = 0;
                        checkpoint_hasher = Sha256::new();
                        cursor = seg_start;
                        let _ = file.set_len(0).await;
                        let _ = file.seek(SeekFrom::Start(0)).await;
                    }
                    protocol_invalidated = true;
                    last_err = Some(BiliError::Io(e));
                    break;
                }
                checkpoint_len += written_this_resp;
                checkpoint_hasher = in_flight_hasher;
                cursor = in_flight_cursor;
                debug_assert_eq!(cursor, resp_end + 1);
                let _ = ckpt_tx.try_send((
                    index,
                    checkpoint_len,
                    hex::encode(checkpoint_hasher.clone().finalize()),
                ));
                last_err = None;
                break;
            }

            // A03: Any protocol violation (overrun, clean EOF truncation, IO error) MUST roll back
            // the file AND cursor to `checkpoint_len`, and deduct in-flight bytes from progress,
            // so poisoned bytes can NEVER survive into the next retry!
            subtract_atomic_saturating(shared_downloaded, written_this_resp);
            let rollback_ok = file.set_len(checkpoint_len).await.is_ok()
                && file.seek(SeekFrom::Start(checkpoint_len)).await.is_ok()
                && file.sync_all().await.is_ok();
            if !rollback_ok {
                subtract_atomic_saturating(shared_downloaded, checkpoint_len);
                checkpoint_len = 0;
                checkpoint_hasher = Sha256::new();
                cursor = seg_start;
                let _ = file.set_len(0).await;
                let _ = file.seek(SeekFrom::Start(0)).await;
                let _ = file.sync_all().await;
                protocol_invalidated = true;
                last_err = sub_err.or_else(|| {
                    Some(BiliError::Other(
                        "Segment rollback failed after protocol or I/O error".into(),
                    ))
                });
                break;
            }
            protocol_invalidated = true;

            last_err = sub_err.or_else(|| {
                Some(BiliError::Other(format!(
                    "Truncated segment 206 body: received {written_this_resp} of {declared_len} bytes"
                )))
            });
            // Non-retryable strict protocol mismatch must fail fast without retrying corrupted data.
            if last_err
                .as_ref()
                .map(|e| {
                    let s = e.to_string();
                    s.contains("exceeded declared length")
                        || s.contains("Truncated segment 206 body")
                })
                .unwrap_or(false)
            {
                break;
            }
            if attempt + 1 < MAX_SUB_CHUNK_ATTEMPTS {
                let delay = Duration::from_millis(500 * (1u64 << attempt));
                if let Err(se) = stop.race(tokio::time::sleep(delay)).await {
                    last_err = Some(se);
                    break;
                }
            }
        }

        if let Some(err) = last_err {
            final_err = Some(err);
            break;
        }
    }

    let _ = file.flush().await;
    let _ = file.sync_all().await;
    drop(file);

    SegmentOutcome {
        index,
        verified_len: checkpoint_len,
        verified_sha256: hex::encode(checkpoint_hasher.finalize()),
        observed_etag,
        observed_source_digest,
        err: final_err,
        protocol_invalidated,
    }
}

async fn copy_file_cancellable(src: &Path, dst: &Path, signal: &TaskSignal) -> Result<u64> {
    let mut reader = tokio::fs::File::open(src).await?;
    let mut writer = tokio::fs::File::create(dst).await?;
    let mut buf = vec![0u8; ASSEMBLY_BUF_SIZE];
    let mut copied = 0u64;
    loop {
        signal.check()?;
        let n = signal.race(reader.read(&mut buf)).await??;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n]).await?;
        copied += n as u64;
    }
    writer.flush().await?;
    writer.sync_all().await?;
    drop(writer);
    let _ = sha256_file_blocking;
    Ok(copied)
}

async fn wait_settled(
    rx: &mut watch::Receiver<Option<DownloadTaskSnapshot>>,
) -> DownloadTaskSnapshot {
    let _ = rx.wait_for(|v| v.is_some()).await;
    rx.borrow().clone().expect("settled snapshot present")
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

fn history_entry_matches_download_mode(
    entry: &DownloadHistoryEntry,
    path: &Path,
    clip: &ClipInfo,
    qn: u32,
    mode: DownloadMode,
    audio_suffix: &str,
) -> bool {
    let is_special_resource = clip.av_id.starts_with("cv")
        || clip.av_id.starts_with("opus")
        || clip.av_id.starts_with("au")
        || qn == 800
        || qn == 801;
    if is_special_resource {
        return path_matches_download_mode(path, clip, mode, audio_suffix);
    }
    match mode {
        DownloadMode::All | DownloadMode::VideoOnly => {
            entry.mode == Some(mode) && path_matches_download_mode(path, clip, mode, audio_suffix)
        }
        DownloadMode::AudioOnly => {
            let mode_ok = match entry.mode {
                Some(m) => m == DownloadMode::AudioOnly,
                None => path_matches_download_mode(path, clip, mode, audio_suffix),
            };
            mode_ok && path_matches_download_mode(path, clip, mode, audio_suffix)
        }
    }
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

/// Explicit non-retryable errors (FFmpeg/native mux failures, overwrite refusals,
/// zero-byte outputs, etc.) must fail fast instead of burning retry attempts.
fn is_retryable_download_error(err: &BiliError) -> bool {
    if matches!(
        err,
        BiliError::Ffmpeg(_)
            | BiliError::NoSubtitle(_)
            | BiliError::Config(_)
            | BiliError::UnsupportedInput(_)
    ) {
        return false;
    }
    let msg = err.to_string();
    !(msg.contains("目标文件已存在")
        || msg.contains("已拒绝覆盖")
        || msg.contains("无覆盖")
        || msg.contains("零字节")
        || msg.contains("避免生成无声视频")
        || msg.contains("暂无兼容编码流")
        || msg.contains("No compatible video codec"))
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod p0_whitebox_tests {
    use super::*;
    use crate::model::{ClipInfo, DownloadMode, DownloadRequest, TaskStatus};
    use crate::parsers::StreamTrackMeta;
    use crate::platform::{
        BoxFuture, DesktopPlatform, DownloadPlatform, MuxKind, PublishRequest, PublishedOutput,
        StreamPolicy,
    };
    use std::collections::BTreeMap;
    use std::sync::{Mutex, OnceLock};
    use tokio::net::TcpListener;

    fn mk_temp_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("{prefix}_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn seed_fp(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join("fingerprint.config"),
            "i-wanna-go-back=-1; buvid3=TEST-BUVID3; buvid4=TEST-BUVID4; b_lsid=TEST_0; _uuid=00000000-0000-0000-0000-000000000000infoc",
        )
        .unwrap();
    }

    fn synth_bytes(len: usize, version: u8) -> Vec<u8> {
        (0..len)
            .map(|i| {
                let mix = (i as u32)
                    .wrapping_mul(37)
                    .wrapping_add((i >> 8) as u32 * 17)
                    .wrapping_add((i >> 16) as u32 * 13)
                    .wrapping_add(version as u32 * 73);
                (mix & 0xFF) as u8
            })
            .collect()
    }

    /// Test-only desktop platform wrapper preserving the historical ffmpeg timeout hook.
    struct TimeoutDesktopPlatform(Duration);

    impl DownloadPlatform for TimeoutDesktopPlatform {
        fn stream_policy(&self) -> StreamPolicy {
            DesktopPlatform.stream_policy()
        }

        fn mux_stage_label(&self, kind: MuxKind) -> &'static str {
            DesktopPlatform.mux_stage_label(kind)
        }

        fn publish_stage_label(&self) -> Option<&'static str> {
            DesktopPlatform.publish_stage_label()
        }

        fn mux_video_audio(
            &self,
            ffmpeg_path: String,
            video_path: PathBuf,
            audio_path: PathBuf,
            output_path: PathBuf,
            signal: TaskSignal,
            on_drop_guard: Box<dyn Send + 'static>,
        ) -> BoxFuture<'static, Result<()>> {
            let timeout = self.0;
            Box::pin(async move {
                crate::ffmpeg::mux_video_audio_with_cancel(
                    &ffmpeg_path,
                    &video_path,
                    &audio_path,
                    &output_path,
                    timeout,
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
            let timeout = self.0;
            Box::pin(async move {
                crate::ffmpeg::remux_single_with_cancel(
                    &ffmpeg_path,
                    &input_path,
                    &output_path,
                    audio_only,
                    timeout,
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
            let timeout = self.0;
            Box::pin(async move {
                crate::ffmpeg::concat_segments_with_cancel(
                    &ffmpeg_path,
                    &segment_paths,
                    &output_path,
                    timeout,
                    signal.wait_cancelled(),
                    Some(on_drop_guard),
                )
                .await
            })
        }

        fn publish_output(
            &self,
            req: PublishRequest,
            signal: TaskSignal,
        ) -> BoxFuture<'static, Result<PublishedOutput>> {
            Box::pin(async move { DesktopPlatform.publish_output(req, signal).await })
        }

        fn output_exists(
            &self,
            output_path: String,
            content_uri: Option<String>,
        ) -> BoxFuture<'static, bool> {
            Box::pin(async move {
                DesktopPlatform
                    .output_exists(output_path, content_uri)
                    .await
            })
        }
    }

    #[derive(Clone, Default)]
    struct MockPlatformState {
        pending_uris: Arc<Mutex<std::collections::HashSet<String>>>,
        existing_uris: Arc<Mutex<std::collections::HashSet<String>>>,
        pending_outputs: Arc<Mutex<std::collections::HashMap<String, PublishedOutput>>>,
        finalized_outputs: Arc<Mutex<std::collections::HashMap<String, PublishedOutput>>>,
        prepare_count: Arc<AtomicU64>,
        finalize_count: Arc<AtomicU64>,
        discard_count: Arc<AtomicU64>,
        publish_count: Arc<AtomicU64>,
        main_publish_count: Arc<AtomicU64>,
        sidecar_publish_count: Arc<AtomicU64>,
        published_names: Arc<Mutex<std::collections::HashSet<String>>>,
        reject_duplicate_main_without_autonumber: bool,
        two_phase_enabled: bool,
        fail_finalize_once_before_publish: Arc<AtomicBool>,
        return_none_once_after_publish: Arc<AtomicBool>,
    }

    #[derive(Clone, Default)]
    struct MockPlatform {
        state: MockPlatformState,
    }

    impl DownloadPlatform for MockPlatform {
        fn stream_policy(&self) -> StreamPolicy {
            StreamPolicy::android_media_muxer()
        }

        fn publish_stage_label(&self) -> Option<&'static str> {
            Some("正在导出到 Download/BilibiliDown")
        }

        fn mux_video_audio(
            &self,
            _ffmpeg_path: String,
            _video_path: PathBuf,
            _audio_path: PathBuf,
            _output_path: PathBuf,
            _signal: TaskSignal,
            _on_drop_guard: Box<dyn Send + 'static>,
        ) -> BoxFuture<'static, Result<()>> {
            Box::pin(async { Ok(()) })
        }

        fn remux_single(
            &self,
            _ffmpeg_path: String,
            _input_path: PathBuf,
            _output_path: PathBuf,
            _audio_only: bool,
            _signal: TaskSignal,
            _on_drop_guard: Box<dyn Send + 'static>,
        ) -> BoxFuture<'static, Result<()>> {
            Box::pin(async { Ok(()) })
        }

        fn concat_segments(
            &self,
            _ffmpeg_path: String,
            _segment_paths: Vec<PathBuf>,
            _output_path: PathBuf,
            _signal: TaskSignal,
            _on_drop_guard: Box<dyn Send + 'static>,
        ) -> BoxFuture<'static, Result<()>> {
            Box::pin(async { Ok(()) })
        }

        fn publish_output(
            &self,
            req: PublishRequest,
            _signal: TaskSignal,
        ) -> BoxFuture<'static, Result<PublishedOutput>> {
            let state = self.state.clone();
            Box::pin(async move {
                let bytes = std::fs::read(&req.staging_path).unwrap_or_default();
                let ext = if req.extension.is_empty() || req.extension.starts_with('.') {
                    req.extension.clone()
                } else {
                    format!(".{}", req.extension)
                };
                let display_name = format!("{}{}", req.stem, ext);
                if !req.is_sidecar
                    && state.reject_duplicate_main_without_autonumber
                    && !req.auto_number_when_exists
                {
                    let names = state
                        .published_names
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if names.contains(&display_name) {
                        return Err(BiliError::Other(format!(
                            "目标文件已存在，已拒绝覆盖: {display_name}"
                        )));
                    }
                }
                let seq = state.publish_count.fetch_add(1, Ordering::SeqCst) + 1;
                if req.is_sidecar {
                    state.sidecar_publish_count.fetch_add(1, Ordering::SeqCst);
                } else {
                    state.main_publish_count.fetch_add(1, Ordering::SeqCst);
                }
                let output_path = format!("Download/BilibiliDown/{display_name}");
                let uri = format!("content://media/external/downloads/{seq}");
                state
                    .published_names
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(display_name.clone());
                state
                    .existing_uris
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(uri.clone());
                Ok(PublishedOutput {
                    output_path,
                    file_size: bytes.len() as u64,
                    content_uri: Some(uri),
                    display_name: Some(display_name),
                })
            })
        }

        fn prepare_publish_output(
            &self,
            req: PublishRequest,
            _signal: TaskSignal,
        ) -> BoxFuture<'static, Result<Option<PublishedOutput>>> {
            let state = self.state.clone();
            Box::pin(async move {
                if !state.two_phase_enabled {
                    return Ok(None);
                }
                let bytes = std::fs::read(&req.staging_path).unwrap_or_default();
                let ext = if req.extension.is_empty() || req.extension.starts_with('.') {
                    req.extension.clone()
                } else {
                    format!(".{}", req.extension)
                };
                let display_name = format!("{}{}", req.stem, ext);
                if !req.is_sidecar
                    && state.reject_duplicate_main_without_autonumber
                    && !req.auto_number_when_exists
                {
                    let names = state
                        .published_names
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if names.contains(&display_name) {
                        return Err(BiliError::Other(format!(
                            "目标文件已存在，已拒绝覆盖: {display_name}"
                        )));
                    }
                }
                let seq = state.publish_count.fetch_add(1, Ordering::SeqCst) + 1;
                state.prepare_count.fetch_add(1, Ordering::SeqCst);
                let output_path = format!("Download/BilibiliDown/{display_name}");
                let uri = format!("content://media/external/downloads/{seq}");
                let output = PublishedOutput {
                    output_path,
                    file_size: bytes.len() as u64,
                    content_uri: Some(uri.clone()),
                    display_name: Some(display_name),
                };
                state
                    .pending_uris
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(uri.clone());
                state
                    .pending_outputs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(uri, output.clone());
                Ok(Some(output))
            })
        }

        fn finalize_prepared_output(
            &self,
            output_path: String,
            content_uri: Option<String>,
            _signal: TaskSignal,
        ) -> BoxFuture<'static, Result<Option<PublishedOutput>>> {
            let state = self.state.clone();
            Box::pin(async move {
                if !state.two_phase_enabled {
                    return Ok(None);
                }
                let Some(uri) = content_uri else {
                    return Ok(None);
                };
                if state
                    .fail_finalize_once_before_publish
                    .swap(false, Ordering::SeqCst)
                {
                    state.finalize_count.fetch_add(1, Ordering::SeqCst);
                    return Err(BiliError::Other(
                        "simulated MediaStore update failure".into(),
                    ));
                }
                if state
                    .return_none_once_after_publish
                    .swap(false, Ordering::SeqCst)
                {
                    state.finalize_count.fetch_add(1, Ordering::SeqCst);
                    state
                        .pending_uris
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&uri);
                    let stored = state
                        .pending_outputs
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&uri);
                    let finalized = stored.unwrap_or_else(|| PublishedOutput {
                        display_name: Path::new(&output_path)
                            .file_name()
                            .and_then(|n| n.to_str())
                            .map(ToString::to_string),
                        output_path,
                        file_size: 0,
                        content_uri: Some(uri.clone()),
                    });
                    state
                        .existing_uris
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(uri.clone());
                    if let Some(ref name) = finalized.display_name {
                        state
                            .published_names
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(name.clone());
                    }
                    state
                        .finalized_outputs
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(uri, finalized);
                    state.main_publish_count.fetch_add(1, Ordering::SeqCst);
                    return Ok(None);
                }
                state.finalize_count.fetch_add(1, Ordering::SeqCst);
                let was_pending = state
                    .pending_uris
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&uri);
                if was_pending {
                    let stored = state
                        .pending_outputs
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&uri);
                    let finalized = stored.unwrap_or_else(|| PublishedOutput {
                        display_name: Path::new(&output_path)
                            .file_name()
                            .and_then(|n| n.to_str())
                            .map(ToString::to_string),
                        output_path,
                        file_size: 0,
                        content_uri: Some(uri.clone()),
                    });
                    state
                        .existing_uris
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(uri.clone());
                    if let Some(ref name) = finalized.display_name {
                        state
                            .published_names
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(name.clone());
                    }
                    state
                        .finalized_outputs
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(uri, finalized.clone());
                    state.main_publish_count.fetch_add(1, Ordering::SeqCst);
                    Ok(Some(finalized))
                } else {
                    let already = state
                        .finalized_outputs
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(&uri)
                        .cloned();
                    if let Some(existing) = already {
                        Ok(Some(existing))
                    } else if state
                        .existing_uris
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .contains(&uri)
                    {
                        Ok(Some(PublishedOutput {
                            display_name: Path::new(&output_path)
                                .file_name()
                                .and_then(|n| n.to_str())
                                .map(ToString::to_string),
                            output_path,
                            file_size: 0,
                            content_uri: Some(uri),
                        }))
                    } else {
                        Ok(None)
                    }
                }
            })
        }

        fn discard_prepared_output(&self, content_uri: String) -> BoxFuture<'static, ()> {
            let state = self.state.clone();
            Box::pin(async move {
                state.discard_count.fetch_add(1, Ordering::SeqCst);
                state
                    .pending_uris
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&content_uri);
                state
                    .pending_outputs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&content_uri);
            })
        }

        fn output_exists(
            &self,
            output_path: String,
            content_uri: Option<String>,
        ) -> BoxFuture<'static, bool> {
            let state = self.state.clone();
            Box::pin(async move {
                if let Some(uri) = content_uri {
                    state
                        .existing_uris
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .contains(&uri)
                } else {
                    Path::new(&output_path).is_file()
                }
            })
        }
    }

    async fn make_manager(
        dir: &Path,
        max_concurrent: usize,
        hooks: TestHooks,
    ) -> (DownloadManager, Arc<RwLock<AppConfig>>) {
        let platform: Arc<dyn DownloadPlatform> = match hooks.ffmpeg_timeout_override {
            Some(timeout) => Arc::new(TimeoutDesktopPlatform(timeout)),
            None => Arc::new(DesktopPlatform),
        };
        make_manager_with_platform(dir, max_concurrent, hooks, platform).await
    }

    async fn make_manager_with_platform(
        dir: &Path,
        max_concurrent: usize,
        hooks: TestHooks,
        platform: Arc<dyn DownloadPlatform>,
    ) -> (DownloadManager, Arc<RwLock<AppConfig>>) {
        seed_fp(dir);
        let cfg = AppConfig {
            config_dir: dir.to_string_lossy().to_string(),
            save_path: dir.join("downloads").to_string_lossy().to_string(),
            max_concurrent_downloads: max_concurrent,
            max_fail_retry: 0,
            use_repo: false,
            save_to_repo: false,
            ..AppConfig::default()
        };
        std::fs::create_dir_all(&cfg.save_path).unwrap();
        let cfg_arc = Arc::new(RwLock::new(cfg.clone()));
        let client = BiliClient::new(cfg_arc.clone(), &cfg).unwrap();
        let repo = Arc::new(RwLock::new(
            DownloadRepo::open(dir.join("repo.config"), cfg.repo_definition_strict_mode).unwrap(),
        ));
        let history = Arc::new(RwLock::new(
            DownloadHistory::open(dir.join("history.json")).unwrap(),
        ));
        let mgr = DownloadManager::new_with_platform(
            client,
            cfg_arc.clone(),
            repo,
            history,
            max_concurrent,
            platform,
        )
        .with_test_hooks(hooks);
        (mgr, cfg_arc)
    }

    fn sample_clip(av_id: &str, cid: u64, title: &str, url: &str) -> ClipInfo {
        let mut links = BTreeMap::new();
        links.insert(0, url.to_string());
        ClipInfo {
            av_id: av_id.to_string(),
            cid,
            av_title: title.to_string(),
            title: "P1".to_string(),
            page: 1,
            remark: 1,
            pic_preview: url.to_string(),
            up_name: "Tester".to_string(),
            up_id: "1".to_string(),
            list_name: None,
            list_owner_name: None,
            list_owner_id: None,
            fav_time_ms: None,
            ctime_ms: None,
            duration_sec: None,
            available_qualities: vec![],
            links,
        }
    }

    fn sample_req(clip: ClipInfo, qn: u32, mode: DownloadMode) -> DownloadRequest {
        DownloadRequest {
            clip,
            qn,
            format: Some(DownloadFormat::Dash),
            mode: Some(mode),
            download_danmaku: false,
            download_subtitle: false,
            download_cover: false,
        }
    }

    async fn read_req_headers(sock: &mut tokio::net::TcpStream) -> String {
        let mut buf = Vec::with_capacity(1024);
        let mut tmp = [0u8; 1024];
        loop {
            let n = sock.read(&mut tmp).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        String::from_utf8_lossy(&buf).to_string()
    }

    fn parse_hdr(req: &str, name: &str) -> Option<String> {
        for line in req.lines().skip(1) {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case(name) {
                    return Some(v.trim().to_string());
                }
            }
        }
        None
    }

    fn parse_range_hdr(req: &str) -> Option<(u64, Option<u64>)> {
        let raw = parse_hdr(req, "range")?;
        let spec = raw.strip_prefix("bytes=")?;
        let (s, e) = spec.split_once('-')?;
        let start = s.trim().parse::<u64>().ok()?;
        let end = if e.trim().is_empty() {
            None
        } else {
            Some(e.trim().parse::<u64>().ok()?)
        };
        Some((start, end))
    }

    fn fake_ffmpeg_bin(mode: &str) -> PathBuf {
        static BASE: OnceLock<PathBuf> = OnceLock::new();
        let base_exe = BASE.get_or_init(|| {
            let dir = std::env::temp_dir().join("bili_fake_ffmpeg_v041_r2");
            std::fs::create_dir_all(&dir).unwrap();
            let src = dir.join("fake_ffmpeg.rs");
            let exe_name = if cfg!(windows) {
                "fake_ffmpeg_base.exe"
            } else {
                "fake_ffmpeg_base"
            };
            let exe = dir.join(exe_name);
            let code = r#"
use std::io::Write;
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let exe_name = args.first().cloned().unwrap_or_default().to_lowercase();
    let out = args.last().cloned().unwrap_or_default();
    if exe_name.contains("fail_partial") {
        let mut f = std::fs::File::create(&out).unwrap();
        f.write_all(b"partial-corrupt-ffmpeg-output").unwrap();
        f.flush().unwrap();
        eprintln!("simulated ffmpeg failure");
        std::process::exit(23);
    } else if exe_name.contains("sleep_hold_pid") {
        let mut f = std::fs::File::create(&out).unwrap();
        f.write_all(b"in-progress-ffmpeg-pid").unwrap();
        f.flush().unwrap();
        if let Some(parent) = std::path::Path::new(&out).parent() {
            let pid_file = parent.join("fake_ffmpeg.pid");
            let mut pf = std::fs::File::create(pid_file).unwrap();
            writeln!(pf, "{}", std::process::id()).unwrap();
            writeln!(pf, "{out}").unwrap();
            pf.flush().unwrap();
        }
        std::thread::sleep(std::time::Duration::from_secs(30));
        std::process::exit(0);
    } else if exe_name.contains("sleep_hold") {
        let mut f = std::fs::File::create(&out).unwrap();
        f.write_all(b"in-progress-ffmpeg").unwrap();
        f.flush().unwrap();
        std::thread::sleep(std::time::Duration::from_secs(30));
        std::process::exit(0);
    } else {
        let is_concat = args.windows(2).any(|w| w[0] == "-f" && w[1] == "concat");
        let mut buf = Vec::new();
        for i in 0..args.len() {
            if args[i] == "-i" {
                if let Some(p) = args.get(i + 1) {
                    if is_concat {
                        let txt = std::fs::read_to_string(p).unwrap_or_default();
                        for line in txt.lines() {
                            let t = line.trim();
                            if let Some(rest) = t.strip_prefix("file ") {
                                let raw = rest.trim();
                                let inner = if let Some(s) = raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
                                    s.replace("'\\''", "'")
                                } else {
                                    raw.trim_matches('"').to_string()
                                };
                                let d = std::fs::read(&inner).unwrap_or_else(|e| {
                                    eprintln!("concat missing input {inner}: {e}");
                                    std::process::exit(24);
                                });
                                buf.extend_from_slice(&d);
                            }
                        }
                    } else if let Ok(d) = std::fs::read(p) {
                        buf.extend_from_slice(&d);
                    }
                }
            }
        }
        if buf.is_empty() {
            buf.extend_from_slice(b"FAKE-FFMPEG-OK");
        }
        std::fs::write(&out, &buf).unwrap();
        std::process::exit(0);
    }
}
"#;
            std::fs::write(&src, code).unwrap();
            let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
            let status = std::process::Command::new(rustc)
                .arg("--edition=2021")
                .arg("-O")
                .arg(&src)
                .arg("-o")
                .arg(&exe)
                .status()
                .expect("compile fake_ffmpeg helper");
            assert!(status.success(), "fake_ffmpeg compilation failed");
            exe
        });
        static COPY_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        let _guard = COPY_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let target_name = if cfg!(windows) {
            format!("fake_ffmpeg_{mode}.exe")
        } else {
            format!("fake_ffmpeg_{mode}")
        };
        let target = base_exe.parent().unwrap().join(target_name);
        if !target.exists() {
            let tmp = target.with_extension("copying");
            std::fs::copy(base_exe, &tmp).expect("copy fake_ffmpeg helper");
            let _ = std::fs::rename(&tmp, &target);
        }
        target
    }

    async fn spawn_simple_data_server(
        data: Arc<Vec<u8>>,
        etag: Option<&'static str>,
        delay_per_chunk_ms: u64,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let d = data.clone();
                tokio::spawn(async move {
                    let req = read_req_headers(&mut sock).await;
                    let total = d.len() as u64;
                    let etag_hdr = etag.map(|e| format!("ETag: {e}\r\n")).unwrap_or_default();
                    if let Some((start, end_opt)) = parse_range_hdr(&req) {
                        if start >= total {
                            let h = format!(
                                "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            );
                            let _ = sock.write_all(h.as_bytes()).await;
                            return;
                        }
                        let end = end_opt.unwrap_or(total - 1).min(total - 1);
                        let slice = &d[start as usize..=end as usize];
                        let h = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\n{etag_hdr}Connection: close\r\n\r\n",
                            slice.len()
                        );
                        let _ = sock.write_all(h.as_bytes()).await;
                        if delay_per_chunk_ms == 0 {
                            let _ = sock.write_all(slice).await;
                        } else {
                            for chunk in slice.chunks(512) {
                                if sock.write_all(chunk).await.is_err() {
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(delay_per_chunk_ms)).await;
                            }
                        }
                    } else {
                        let h = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\n{etag_hdr}Connection: close\r\n\r\n"
                        );
                        let _ = sock.write_all(h.as_bytes()).await;
                        if delay_per_chunk_ms == 0 {
                            let _ = sock.write_all(&d).await;
                        } else {
                            for chunk in d.chunks(512) {
                                if sock.write_all(chunk).await.is_err() {
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(delay_per_chunk_ms)).await;
                            }
                        }
                    }
                });
            }
        });
        (format!("http://{addr}"), handle)
    }

    async fn wait_for_status(
        mgr: &DownloadManager,
        id: &str,
        pred: impl Fn(TaskStatus) -> bool,
    ) -> DownloadTaskSnapshot {
        for _ in 0..400 {
            if let Some(s) = mgr.list_tasks().await.into_iter().find(|t| t.id == id) {
                if pred(s.status) {
                    return s;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!(
            "timeout waiting for status on task {id}: {:?}",
            mgr.list_tasks().await
        );
    }

    #[tokio::test]
    async fn p0_q02_clear_finished_only_removes_terminal_settled() {
        let dir = mk_temp_dir("p0_q02");
        let (mgr, _) = make_manager(&dir, 4, TestHooks::default()).await;
        let base_cfg = mgr.config.read().await.clone();

        let make_entry = |id: &str, phase: TaskPhase, status: TaskStatus, has_owner: bool| {
            let clip = sample_clip(id, 1, id, "http://127.0.0.1:1/x");
            let req = sample_req(clip, 80, DownloadMode::All);
            let frozen = FrozenRequestParams::from_request(&req, &base_cfg);
            let snap = DownloadTaskSnapshot {
                id: id.into(),
                av_id: id.into(),
                cid: 1,
                page: 1,
                title: id.into(),
                requested_qn: 80,
                real_qn: 80,
                mode: DownloadMode::All,
                status,
                stage_label: "".into(),
                downloaded_bytes: 0,
                total_bytes: 0,
                speed_bytes_per_sec: 0,
                progress: 0.0,
                output_path: None,
                content_uri: None,
                notice: None,
                error: None,
            };
            let owner_key = if has_owner {
                Some(frozen.owners_key.clone())
            } else {
                None
            };
            TaskEntry {
                snapshot: snap.clone(),
                request: req,
                frozen,
                generation: 1,
                phase,
                control: if phase == TaskPhase::Settled {
                    ActiveControl::new_settled(snap)
                } else {
                    ActiveControl::new(TaskSignal::new())
                },
                workspace: None,
                owner_key,
                has_executor: phase != TaskPhase::Settled,
                published_main: None,
            }
        };

        {
            let mut q = mgr.queue.write().await;
            let specs = [
                ("queued", TaskPhase::Running, TaskStatus::Queued, true),
                ("running", TaskPhase::Running, TaskStatus::Downloading, true),
                ("pausing", TaskPhase::Pausing, TaskStatus::Downloading, true),
                (
                    "cancelling",
                    TaskPhase::Cancelling,
                    TaskStatus::Downloading,
                    true,
                ),
                (
                    "committing",
                    TaskPhase::Committing,
                    TaskStatus::Muxing,
                    true,
                ),
                ("paused", TaskPhase::Settled, TaskStatus::Paused, true),
                (
                    "completed",
                    TaskPhase::Settled,
                    TaskStatus::Completed,
                    false,
                ),
                ("skipped", TaskPhase::Settled, TaskStatus::Skipped, false),
                ("failed", TaskPhase::Settled, TaskStatus::Failed, false),
                (
                    "cancelled",
                    TaskPhase::Settled,
                    TaskStatus::Cancelled,
                    false,
                ),
            ];
            for (id, phase, status, owns) in specs {
                let entry = make_entry(id, phase, status, owns);
                if let Some(ref k) = entry.owner_key {
                    q.owners.insert(k.clone(), id.to_string());
                }
                q.order.push(id.to_string());
                q.entries.insert(id.to_string(), entry);
            }
            q.assert_invariants();
        }

        mgr.clear_finished().await;

        let remaining: Vec<String> = mgr.list_tasks().await.into_iter().map(|t| t.id).collect();
        assert_eq!(
            remaining,
            vec![
                "queued",
                "running",
                "pausing",
                "cancelling",
                "committing",
                "paused"
            ]
        );
        mgr.queue.read().await.assert_invariants();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn p0_q03_stale_generation_updates_rejected_and_not_broadcast() {
        let dir = mk_temp_dir("p0_q03");
        let (srv, srv_handle) =
            spawn_simple_data_server(Arc::new(synth_bytes(32_768, 1)), Some("\"v1\""), 20).await;

        for _round in 0..20 {
            let (mgr, cfg_arc) = make_manager(&dir, 2, TestHooks::default()).await;
            {
                let mut c = cfg_arc.write().await;
                c.multi_thread_count = 1;
                c.multi_thread_min_file_size_mb = 0;
            }
            let url = format!("{srv}/item.jpg");
            let clip = sample_clip(
                &format!("opus{}", Uuid::new_v4().simple()),
                1,
                "GenTest",
                &url,
            );
            let req = sample_req(clip, 80, DownloadMode::All);
            let initial = mgr.enqueue(req).await;
            let tid = initial.id.clone();

            wait_for_status(&mgr, &tid, |s| s == TaskStatus::Downloading).await;
            let (old_gen, old_sig) = {
                let q = mgr.queue.read().await;
                let e = q.entries.get(&tid).unwrap();
                (e.generation, e.control.signal.clone())
            };

            assert!(mgr.pause_task(&tid).await);
            assert!(mgr.resume_or_retry_task(&tid).await);

            let (new_gen, new_sig) = {
                let q = mgr.queue.read().await;
                let e = q.entries.get(&tid).unwrap();
                (e.generation, e.control.signal.clone())
            };
            assert!(new_gen > old_gen);
            assert!(!old_sig.same_instance(&new_sig));

            let mut rx = mgr.subscribe();
            let before = mgr
                .list_tasks()
                .await
                .into_iter()
                .find(|t| t.id == tid)
                .unwrap();

            let mut permit_none_local: Option<ConcurrencyPermit> = None;
            let mut lease_none_local: Option<Arc<WorkspaceLease>> = None;
            // Test BOTH actual old signal AND spoofed fresh signal with stale generation!
            let spoof_sig = TaskSignal::new();
            let active_lease_none = Arc::new(std::sync::Mutex::new(None));
            for sig in [&old_sig, &spoof_sig] {
                mgr.update_entry_if_running(&tid, old_gen, sig, |t| {
                    t.stage_label = "STALE_CORRUPT".into();
                    t.progress = 0.99;
                    t.error = Some("STALE_ERR".into());
                })
                .await;
                mgr.update_progress_if_running(&tid, old_gen, sig, |t| {
                    t.downloaded_bytes = 999_999;
                })
                .await;
                mgr.finish_or_upgrade_pause(
                    &tid,
                    old_gen,
                    sig,
                    &mut permit_none_local,
                    &mut lease_none_local,
                    &active_lease_none,
                )
                .await;
            }
            mgr.settle_terminal(
                &tid,
                old_gen,
                TaskStatus::Failed,
                "STALE_FAIL",
                None,
                Some("stale".into()),
            )
            .await;
            mgr.settle_completed(&tid, old_gen, 16, "stale.mp4".into(), None, None)
                .await;

            // Check no stale event was broadcast
            while let Ok(ev) = rx.try_recv() {
                if ev.id == tid {
                    assert_ne!(ev.stage_label, "STALE_CORRUPT");
                    assert_ne!(ev.stage_label, "STALE_FAIL");
                    assert_ne!(ev.error.as_deref(), Some("STALE_ERR"));
                    assert_ne!(ev.downloaded_bytes, 999_999);
                    assert_ne!(ev.output_path.as_deref(), Some("stale.mp4"));
                }
            }
            let after = mgr
                .list_tasks()
                .await
                .into_iter()
                .find(|t| t.id == tid)
                .unwrap();
            assert_ne!(after.stage_label, "STALE_CORRUPT");
            assert_ne!(after.status, TaskStatus::Failed);
            assert_eq!(after.error, before.error);
            assert_eq!(after.id, before.id);
            {
                let q = mgr.queue.read().await;
                let e = q.entries.get(&tid).unwrap();
                assert_eq!(e.generation, new_gen);
                assert!(e.owner_key.is_some());
            }

            assert!(mgr.cancel_task(&tid).await);
            mgr.queue.read().await.assert_invariants();
        }

        srv_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn p0_q05_dynamic_concurrency_and_paused_queued_release_permits() {
        let dir = mk_temp_dir("p0_q05");
        let (gate_entered_tx, mut gate_entered_rx) = watch::channel(false);
        let (gate_release_tx, gate_release_rx) = watch::channel(false);
        let hits = Arc::new(Mutex::new(BTreeMap::<String, usize>::new()));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hs = hits.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let ge = gate_entered_tx.clone();
                let mut gr = gate_release_rx.clone();
                let hs = hs.clone();
                tokio::spawn(async move {
                    let req = read_req_headers(&mut sock).await;
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_string();
                    *hs.lock().unwrap().entry(path.clone()).or_insert(0) += 1;
                    if path == "/hold" {
                        let _ = ge.send(true);
                        let _ = gr.wait_for(|&v| v).await;
                    }
                    let body = b"ok-data";
                    let h = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(h.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                });
            }
        });

        let (mgr, _) = make_manager(&dir, 1, TestHooks::default()).await;
        let t1 = mgr
            .enqueue(sample_req(
                sample_clip("opus1", 1, "Hold1", &format!("http://{addr}/hold")),
                80,
                DownloadMode::All,
            ))
            .await;
        tokio::time::timeout(Duration::from_secs(5), gate_entered_rx.wait_for(|&v| v))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(mgr.limiter.active_count(), 1);

        let t2 = mgr
            .enqueue(sample_req(
                sample_clip("opus2", 2, "QueuedPause", &format!("http://{addr}/t2")),
                80,
                DownloadMode::All,
            ))
            .await;
        let t3 = mgr
            .enqueue(sample_req(
                sample_clip("opus3", 3, "QueuedCancel", &format!("http://{addr}/t3")),
                80,
                DownloadMode::All,
            ))
            .await;
        let t4 = mgr
            .enqueue(sample_req(
                sample_clip("opus4", 4, "QueuedRun", &format!("http://{addr}/t4")),
                80,
                DownloadMode::All,
            ))
            .await;

        assert!(mgr.pause_task(&t2.id).await);
        assert!(mgr.cancel_task(&t3.id).await);
        // Raising limit dynamically unblocks t4 even while t1 is still held!
        mgr.set_max_concurrent(2);
        wait_for_status(&mgr, &t4.id, |s| s == TaskStatus::Completed).await;

        let _ = gate_release_tx.send(true);
        wait_for_status(&mgr, &t1.id, |s| s == TaskStatus::Completed).await;
        assert_eq!(mgr.limiter.active_count(), 0);

        let hit_map = hits.lock().unwrap().clone();
        assert_eq!(
            hit_map.get("/t2").copied().unwrap_or(0),
            0,
            "paused queued t2 must never hit network: {hit_map:?}"
        );
        assert_eq!(
            hit_map.get("/t3").copied().unwrap_or(0),
            0,
            "cancelled queued t3 must never hit network: {hit_map:?}"
        );
        assert_eq!(hit_map.get("/t4").copied().unwrap_or(0), 1);

        let t2_snap = mgr
            .list_tasks()
            .await
            .into_iter()
            .find(|t| t.id == t2.id)
            .unwrap();
        let t3_snap = mgr
            .list_tasks()
            .await
            .into_iter()
            .find(|t| t.id == t3.id)
            .unwrap();
        assert_eq!(t2_snap.status, TaskStatus::Paused);
        assert_eq!(t3_snap.status, TaskStatus::Cancelled);

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn p0_q06_pause_cancel_upgrade_and_immediate_restart_lifecycle() {
        let dir = mk_temp_dir("p0_q06");
        let (srv, srv_handle) =
            spawn_simple_data_server(Arc::new(synth_bytes(48_000, 2)), Some("\"v2\""), 15).await;

        for round in 0..20 {
            let (mgr, cfg_arc) = make_manager(&dir, 2, TestHooks::default()).await;
            {
                let mut c = cfg_arc.write().await;
                c.multi_thread_count = 1;
                c.multi_thread_min_file_size_mb = 0;
            }
            let url = format!("{srv}/item.jpg");
            let clip = sample_clip(
                &format!("opusq6_{round}"),
                round as u64 + 1,
                &format!("Q6_{round}"),
                &url,
            );
            let t = mgr.enqueue(sample_req(clip, 80, DownloadMode::All)).await;
            wait_for_status(&mgr, &t.id, |s| s == TaskStatus::Downloading).await;

            // Race pause + cancel concurrently; cancel must win and settle as Cancelled.
            let m_p = mgr.clone();
            let id_p = t.id.clone();
            let m_c = mgr.clone();
            let id_c = t.id.clone();
            let p_fut = tokio::spawn(async move { m_p.pause_task(&id_p).await });
            let c_fut = tokio::spawn(async move { m_c.cancel_task(&id_c).await });
            let _ = p_fut.await.unwrap();
            assert!(c_fut.await.unwrap());

            let settled = mgr
                .list_tasks()
                .await
                .into_iter()
                .find(|x| x.id == t.id)
                .unwrap();
            assert_eq!(
                settled.status,
                TaskStatus::Cancelled,
                "cancel must upgrade pause"
            );

            // Immediate restart right after cancel settles must succeed!
            assert!(mgr.resume_or_retry_task(&t.id).await);
            assert!(mgr.cancel_task(&t.id).await);
            mgr.queue.read().await.assert_invariants();
        }
        // Deterministically hold the executor inside `before_commit` so Pausing -> Cancelling
        // stopping-phase guards (premature restart rejection & clear_finished retention) are
        // verified without any TOCTOU window against task settlement.
        {
            let (entered_tx, mut entered_rx) = watch::channel(false);
            let (release_tx, release_rx) = watch::channel(false);
            let hooks = TestHooks {
                before_commit: Some(Arc::new(move || {
                    let etx = entered_tx.clone();
                    let mut rrx = release_rx.clone();
                    Box::pin(async move {
                        let _ = etx.send(true);
                        let _ = rrx.wait_for(|&v| v).await;
                    })
                })),
                ..TestHooks::default()
            };
            let (mgr_det, _) = make_manager(&dir.join("det"), 2, hooks).await;
            let clip = sample_clip("opusq6_det", 999, "Q6Det", &format!("{srv}/item.jpg"));
            let t = mgr_det
                .enqueue(sample_req(clip, 80, DownloadMode::All))
                .await;
            tokio::time::timeout(Duration::from_secs(5), entered_rx.wait_for(|&v| v))
                .await
                .expect("det task did not reach before_commit")
                .unwrap();

            let mut pause_rx = mgr_det
                .begin_pause_one(&t.id, None)
                .await
                .expect("pause must be accepted while parked before_commit");
            assert!(
                !mgr_det.resume_or_retry_task(&t.id).await,
                "premature restart while Pausing must return false"
            );
            mgr_det.clear_finished().await;
            assert!(
                mgr_det.queue.read().await.entries.contains_key(&t.id),
                "clear_finished must not remove Pausing task"
            );

            let mut cancel_rx = mgr_det
                .begin_cancel_one(&t.id, None)
                .await
                .expect("cancel upgrade from Pausing must be accepted");
            assert!(
                !mgr_det.resume_or_retry_task(&t.id).await,
                "premature restart while Cancelling must return false"
            );
            mgr_det.clear_finished().await;
            assert!(
                mgr_det.queue.read().await.entries.contains_key(&t.id),
                "clear_finished must not remove Cancelling task"
            );

            let _ = release_tx.send(true);
            tokio::time::timeout(Duration::from_secs(5), wait_settled(&mut pause_rx))
                .await
                .expect("pause waiter did not settle after release");
            tokio::time::timeout(Duration::from_secs(5), wait_settled(&mut cancel_rx))
                .await
                .expect("cancel waiter did not settle after release");

            let settled = mgr_det
                .list_tasks()
                .await
                .into_iter()
                .find(|x| x.id == t.id)
                .unwrap();
            assert_eq!(settled.status, TaskStatus::Cancelled);
            assert!(mgr_det.resume_or_retry_task(&t.id).await);
            assert!(mgr_det.cancel_task(&t.id).await);
            mgr_det.queue.read().await.assert_invariants();
        }

        srv_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn p0_q07_download_and_wait_isolated_from_broadcast_lag_and_clear() {
        let dir = mk_temp_dir("p0_q07");
        let (srv, srv_handle) =
            spawn_simple_data_server(Arc::new(b"lag-ok".to_vec()), Some("\"lag1\""), 0).await;
        let (entered_tx, mut entered_rx) = watch::channel(false);
        let (release_tx, release_rx) = watch::channel(false);
        let hooks = TestHooks {
            before_commit: Some(Arc::new(move || {
                let etx = entered_tx.clone();
                let mut rrx = release_rx.clone();
                Box::pin(async move {
                    let _ = etx.send(true);
                    let _ = rrx.wait_for(|&v| v).await;
                })
            })),
            ..TestHooks::default()
        };
        let (mgr, _) = make_manager(&dir, 4, hooks).await;
        let mut lagged_rx = mgr.subscribe();

        let clip = sample_clip("opuslag1", 1, "LagIsolation", &format!("{srv}/lag.jpg"));
        let req = sample_req(clip, 80, DownloadMode::All);
        let mgr_wait = mgr.clone();
        let wait_fut = tokio::spawn(async move { mgr_wait.download_and_wait(req).await });
        tokio::time::timeout(Duration::from_secs(5), entered_rx.wait_for(|&v| v))
            .await
            .unwrap()
            .unwrap();

        // Inject real broadcast lag (>512 events) WHILE download_and_wait is actively waiting!
        for i in 0..600 {
            QueueState::emit(
                &mgr.events_tx,
                &DownloadTaskSnapshot {
                    id: format!("noise_{i}"),
                    av_id: "noise".into(),
                    cid: 0,
                    page: 1,
                    title: "noise".into(),
                    requested_qn: 80,
                    real_qn: 80,
                    mode: DownloadMode::All,
                    status: TaskStatus::Downloading,
                    stage_label: "".into(),
                    downloaded_bytes: i,
                    total_bytes: 1000,
                    speed_bytes_per_sec: 0,
                    progress: 0.1,
                    output_path: None,
                    content_uri: None,
                    notice: None,
                    error: None,
                },
            );
        }
        assert!(matches!(
            lagged_rx.try_recv(),
            Err(broadcast::error::TryRecvError::Lagged(_))
        ));

        let mgr_clear = mgr.clone();
        let clear_task = tokio::spawn(async move {
            for _ in 0..20 {
                mgr_clear.clear_finished().await;
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        });
        let _ = release_tx.send(true);
        let snap = tokio::time::timeout(Duration::from_secs(5), wait_fut)
            .await
            .expect("download_and_wait must not hang on broadcast lag/clear")
            .unwrap()
            .unwrap();
        let _ = clear_task.await;
        assert_eq!(snap.status, TaskStatus::Completed);
        assert!(PathBuf::from(snap.output_path.unwrap()).is_file());

        // Finished entry cleared by clear_finished must never resurrect.
        mgr.clear_finished().await;
        assert!(mgr.list_tasks().await.is_empty());

        srv_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn p0_q01_queue_invariants_stress_20_rounds() {
        let dir = mk_temp_dir("p0_q01_inv");
        let (srv, srv_handle) =
            spawn_simple_data_server(Arc::new(b"q01-inv".to_vec()), Some("\"q01i\""), 2).await;
        let (mgr, _) = make_manager(&dir, 3, TestHooks::default()).await;

        for round in 0..20 {
            let mut handles = Vec::new();
            for worker in 0..6 {
                let m = mgr.clone();
                let u = format!("{srv}/r{round}_w{worker}.jpg");
                handles.push(tokio::spawn(async move {
                    for op in 0..10 {
                        match (worker + op) % 6 {
                            0 => {
                                let _ = m
                                    .enqueue(sample_req(
                                        sample_clip(
                                            &format!("opusqi_{round}_{worker}_{op}"),
                                            (round * 100 + worker * 10 + op) as u64,
                                            "QI",
                                            &u,
                                        ),
                                        80,
                                        DownloadMode::All,
                                    ))
                                    .await;
                            }
                            1 => {
                                let _ = m.list_tasks().await;
                            }
                            2 => {
                                let _ = m.clear_finished().await;
                            }
                            3 => {
                                let _ = m.pause_all_tasks().await;
                            }
                            4 => {
                                let _ = m.resume_or_retry_all_tasks().await;
                            }
                            _ => {
                                let _ = m.cancel_all_tasks().await;
                            }
                        }
                        m.queue.read().await.assert_invariants();
                    }
                }));
            }
            tokio::time::timeout(Duration::from_secs(10), async {
                for h in handles {
                    h.await.unwrap();
                }
            })
            .await
            .unwrap_or_else(|_| panic!("Q01 invariants round {round} timed out"));
            let _ = mgr.cancel_all_tasks().await;
            mgr.queue.read().await.assert_invariants();
        }
        srv_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn p0_b03_dash_track_id_and_codec_change_invalidates_resume() {
        let base = MediaIdentity {
            av_id: "BV1B03Dash".into(),
            cid: 123,
            page: 1,
            real_qn: 80,
            mode: DownloadMode::All,
            stream_kind: "video".into(),
            track_id: Some("80".into()),
            codec: Some("avc1".into()),
            segment_index: 0,
            total_segments: 1,
        };
        let mut diff_track = base.clone();
        diff_track.track_id = Some("64".into());
        let mut diff_codec = base.clone();
        diff_codec.codec = Some("hev1".into());
        let d_base = base.transfer_digest("req");
        assert_ne!(d_base, diff_track.transfer_digest("req"));
        assert_ne!(d_base, diff_codec.transfer_digest("req"));
        assert_ne!(
            diff_track.transfer_digest("req"),
            diff_codec.transfer_digest("req")
        );
    }

    #[tokio::test]
    async fn p0_b09_dash_partial_track_and_direct_multisegment_resume() {
        let dir = mk_temp_dir("p0_b09");
        let video_data = Arc::new(synth_bytes(32_768, 11));
        let audio_data = Arc::new(synth_bytes(16_384, 22));
        let seg1_data = Arc::new(synth_bytes(24_576, 33));
        let seg2_data = Arc::new(synth_bytes(24_576, 44));

        let hit_counts = Arc::new(Mutex::new(BTreeMap::<String, u64>::new()));
        let allow_audio_full = Arc::new(AtomicBool::new(false));
        let allow_seg2_full = Arc::new(AtomicBool::new(false));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let hc = hit_counts.clone();
        let vd = video_data.clone();
        let ad = audio_data.clone();
        let s1 = seg1_data.clone();
        let s2 = seg2_data.clone();
        let aaf = allow_audio_full.clone();
        let as2 = allow_seg2_full.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let hc = hc.clone();
                let vd = vd.clone();
                let ad = ad.clone();
                let s1 = s1.clone();
                let s2 = s2.clone();
                let aaf = aaf.clone();
                let as2 = as2.clone();
                tokio::spawn(async move {
                    let req = read_req_headers(&mut sock).await;
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_string();
                    *hc.lock().unwrap().entry(path.clone()).or_insert(0) += 1;
                    let (data, etag, slow) = match path.as_str() {
                        "/v.m4s" => (&vd, "\"v-etag\"", false),
                        "/a.m4s" => (&ad, "\"a-etag\"", !aaf.load(Ordering::SeqCst)),
                        "/seg1.flv" => (&s1, "\"s1-etag\"", false),
                        "/seg2.flv" => (&s2, "\"s2-etag\"", !as2.load(Ordering::SeqCst)),
                        _ => return,
                    };
                    let total = data.len() as u64;
                    if let Some((start, end_opt)) = parse_range_hdr(&req) {
                        let end = end_opt.unwrap_or(total - 1).min(total - 1);
                        let slice = &data[start as usize..=end as usize];
                        let h = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nETag: {etag}\r\nConnection: close\r\n\r\n",
                            slice.len()
                        );
                        let _ = sock.write_all(h.as_bytes()).await;
                        if slow {
                            for chunk in slice.chunks(256) {
                                if sock.write_all(chunk).await.is_err() {
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(20)).await;
                            }
                        } else {
                            let _ = sock.write_all(slice).await;
                        }
                    }
                });
            }
        });

        let fake_ff = fake_ffmpeg_bin("ok_copy_inputs");
        // 1) DASH: video complete, audio paused mid-stream, resume reuses complete video!
        let v_url = format!("http://{addr}/v.m4s");
        let a_url = format!("http://{addr}/a.m4s");
        let hooks_dash = TestHooks {
            resolve_override: Some(Arc::new(move |_clip, _qn, _fmt, _mode| {
                let v = v_url.clone();
                let a = a_url.clone();
                Box::pin(async move {
                    Ok(ResolvedMediaWithMeta {
                        media: ResolvedMedia::Dash {
                            video_urls: vec![v],
                            audio_urls: vec![a],
                            real_qn: 80,
                        },
                        video_meta: StreamTrackMeta {
                            track_id: Some("80".into()),
                            codec: Some("avc".into()),
                        },
                        audio_meta: StreamTrackMeta {
                            track_id: Some("30280".into()),
                            codec: Some("mp4a".into()),
                        },
                    })
                })
            })),
            ..TestHooks::default()
        };
        let (mgr, cfg_arc) = make_manager(&dir, 2, hooks_dash).await;
        {
            let mut c = cfg_arc.write().await;
            c.multi_thread_count = 2;
            c.multi_thread_min_file_size_mb = 0;
            c.ffmpeg_path = fake_ff.to_string_lossy().to_string();
        }

        let t_dash = mgr
            .enqueue(sample_req(
                sample_clip("BV1B09Dash", 10, "DashResume", "http://127.0.0.1:1/x"),
                80,
                DownloadMode::All,
            ))
            .await;
        for _ in 0..200 {
            if hit_counts
                .lock()
                .unwrap()
                .get("/a.m4s")
                .copied()
                .unwrap_or(0)
                >= 2
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(mgr.pause_task(&t_dash.id).await);
        let v_hits_before_resume = hit_counts
            .lock()
            .unwrap()
            .get("/v.m4s")
            .copied()
            .unwrap_or(0);
        allow_audio_full.store(true, Ordering::SeqCst);
        assert!(mgr.resume_or_retry_task(&t_dash.id).await);
        let done = wait_for_status(&mgr, &t_dash.id, |s| s == TaskStatus::Completed).await;
        let out_bytes = std::fs::read(done.output_path.unwrap()).unwrap();
        let mut expected_dash = Vec::new();
        expected_dash.extend_from_slice(&video_data);
        expected_dash.extend_from_slice(&audio_data);
        assert_eq!(out_bytes, expected_dash);
        // Video only needed 1 probe request on resume (zero segment re-download)!
        let v_hits_after_resume = hit_counts
            .lock()
            .unwrap()
            .get("/v.m4s")
            .copied()
            .unwrap_or(0);
        assert_eq!(v_hits_after_resume - v_hits_before_resume, 1);

        // 2) Direct multi-segment: seg1 complete, seg2 paused mid-stream, seg1 & seg2 concatenated in order!
        let s1_url = format!("http://{addr}/seg1.flv");
        let s2_url = format!("http://{addr}/seg2.flv");
        let hooks_dir = TestHooks {
            resolve_override: Some(Arc::new(move |_clip, _qn, _fmt, _mode| {
                let s1 = s1_url.clone();
                let s2 = s2_url.clone();
                Box::pin(async move {
                    Ok(ResolvedMediaWithMeta::plain(ResolvedMedia::Direct {
                        urls: vec![s1, s2],
                        extension: ".mp4".into(),
                        real_qn: 80,
                    }))
                })
            })),
            ..TestHooks::default()
        };
        let (mgr2, cfg_arc2) = make_manager(&dir.join("m2"), 2, hooks_dir).await;
        {
            let mut c = cfg_arc2.write().await;
            c.multi_thread_count = 2;
            c.multi_thread_min_file_size_mb = 0;
            c.ffmpeg_path = fake_ff.to_string_lossy().to_string();
        }
        let t_seg = mgr2
            .enqueue(sample_req(
                sample_clip("BV1B09Seg", 20, "SegResume", "http://127.0.0.1:1/x"),
                80,
                DownloadMode::All,
            ))
            .await;
        for _ in 0..200 {
            if hit_counts
                .lock()
                .unwrap()
                .get("/seg2.flv")
                .copied()
                .unwrap_or(0)
                >= 2
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(mgr2.pause_task(&t_seg.id).await);
        allow_seg2_full.store(true, Ordering::SeqCst);
        assert!(mgr2.resume_or_retry_task(&t_seg.id).await);
        let done_seg = wait_for_status(&mgr2, &t_seg.id, |s| s == TaskStatus::Completed).await;
        let out_seg_bytes = std::fs::read(done_seg.output_path.unwrap()).unwrap();
        let mut expected_seg = Vec::new();
        expected_seg.extend_from_slice(&seg1_data);
        expected_seg.extend_from_slice(&seg2_data);
        assert_eq!(
            out_seg_bytes, expected_seg,
            "B09 concat output must match seg1 ++ seg2 in exact order"
        );

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn p0_b10_cancel_during_assembly_and_manifest_write_failure() {
        let dir = mk_temp_dir("p0_b10");
        let payload = Arc::new(synth_bytes(256_000, 5));
        let (srv, srv_handle) = spawn_simple_data_server(payload, Some("\"b10\""), 0).await;

        // 1) Cancel while assembling
        let (entered_assembly_tx, mut entered_assembly_rx) = watch::channel(false);
        let hooks_cancel = TestHooks {
            during_assembly: Some(Arc::new(move || {
                let ea = entered_assembly_tx.clone();
                Box::pin(async move {
                    let _ = ea.send(true);
                    tokio::time::sleep(Duration::from_millis(30)).await;
                })
            })),
            ..TestHooks::default()
        };
        let (mgr, cfg_arc) = make_manager(&dir, 2, hooks_cancel).await;
        {
            let mut c = cfg_arc.write().await;
            c.multi_thread_count = 4;
            c.multi_thread_min_file_size_mb = 0;
        }
        let dst = dir.join("downloads").join("b10_cancel.mp4");
        let sig = TaskSignal::new();
        let sig_c = sig.clone();
        let killer = tokio::spawn(async move {
            let _ =
                tokio::time::timeout(Duration::from_secs(5), entered_assembly_rx.wait_for(|&v| v))
                    .await;
            sig_c.cancel();
        });
        let res = mgr
            .download_direct_urls(&[format!("{srv}/file.m4s")], "BV1B10", &dst, &sig)
            .await;
        let _ = killer.await;
        assert!(matches!(res, Err(BiliError::Cancelled)));
        assert!(!dst.exists());

        // 2) Manifest write failure on initial save must fail cleanly and never commit
        let hooks_fail = TestHooks {
            inject_manifest_write_error: Some("disk full".into()),
            ..TestHooks::default()
        };
        let (mgr2, cfg_arc2) = make_manager(&dir.join("m2"), 2, hooks_fail).await;
        {
            let mut c = cfg_arc2.write().await;
            c.multi_thread_count = 4;
            c.multi_thread_min_file_size_mb = 0;
        }
        let dst2 = dir
            .join("m2")
            .join("downloads")
            .join("b10_manifest_err.mp4");
        let res2 = mgr2
            .download_direct_urls(
                &[format!("{srv}/file.m4s")],
                "BV1B10M",
                &dst2,
                &TaskSignal::new(),
            )
            .await;
        assert!(res2.is_err());
        assert!(!dst2.exists());

        // 3) R2-02: Active-worker mid-write manifest failure (initial save succeeds, checkpoint save #2 fails!)
        let short_data = Arc::new(synth_bytes(65_536, 99));
        let listener_mw = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_mw = listener_mw.local_addr().unwrap();
        let sd_mw = short_data.clone();
        let srv_mw = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener_mw.accept().await else {
                    break;
                };
                let d = sd_mw.clone();
                tokio::spawn(async move {
                    let req = read_req_headers(&mut sock).await;
                    let total = d.len() as u64;
                    if let Some((start, end_opt)) = parse_range_hdr(&req) {
                        let end = end_opt.unwrap_or(total - 1).min(total - 1);
                        let se = if start == 0 && end_opt == Some(0) {
                            0
                        } else {
                            (start + 4095).min(end)
                        };
                        let slice = &d[start as usize..=se as usize];
                        let h = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{se}/{total}\r\nContent-Length: {}\r\nETag: \"b10mw\"\r\nConnection: close\r\n\r\n",
                            slice.len()
                        );
                        let _ = sock.write_all(h.as_bytes()).await;
                        let _ = sock.write_all(slice).await;
                    }
                });
            }
        });
        let hooks_mw = TestHooks {
            manifest_fail_after_n: Some(Arc::new(std::sync::atomic::AtomicUsize::new(1))),
            ..TestHooks::default()
        };
        let (mgr3, cfg_arc3) = make_manager(&dir.join("m3"), 2, hooks_mw).await;
        {
            let mut c = cfg_arc3.write().await;
            c.multi_thread_count = 4;
            c.multi_thread_min_file_size_mb = 0;
        }
        let dst3 = dir.join("m3").join("downloads").join("b10_midwrite.mp4");
        let res3 = mgr3
            .download_direct_urls(
                &[format!("http://{addr_mw}/file.m4s")],
                "BV1B10MW",
                &dst3,
                &TaskSignal::new(),
            )
            .await;
        assert!(
            res3.as_ref()
                .is_err_and(|e| e.to_string().contains("清单写入失败")),
            "expected mid-write manifest error, got {res3:?}"
        );
        assert!(!dst3.exists());
        assert_eq!(mgr3.limiter.active_count(), 0);
        srv_mw.abort();

        srv_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn p0_f02_distinct_download_modes_run_in_parallel_and_cancel_independently() {
        let dir = mk_temp_dir("p0_f02");
        let barrier = Arc::new(tokio::sync::Barrier::new(3));
        let (srv, srv_handle) =
            spawn_simple_data_server(Arc::new(synth_bytes(16_384, 7)), Some("\"f02\""), 0).await;
        let fake_ff = fake_ffmpeg_bin("ok_copy_inputs");

        let slow_url = format!("{srv}/slow.m4s");
        let fast_url = format!("{srv}/fast.m4s");
        let b_clone = barrier.clone();
        let hooks = TestHooks {
            resolve_override: Some(Arc::new(move |_clip, _qn, _fmt, mode| {
                let b = b_clone.clone();
                let f = fast_url.clone();
                let s = slow_url.clone();
                Box::pin(async move {
                    // Prove ALL 3 modes overlap inside resolve concurrently (non-blocking async barrier)!
                    b.wait().await;
                    match mode {
                        DownloadMode::All => {
                            Ok(ResolvedMediaWithMeta::plain(ResolvedMedia::Dash {
                                video_urls: vec![f.clone()],
                                audio_urls: vec![f],
                                real_qn: 80,
                            }))
                        }
                        DownloadMode::VideoOnly => {
                            Ok(ResolvedMediaWithMeta::plain(ResolvedMedia::Dash {
                                video_urls: vec![f],
                                audio_urls: vec![],
                                real_qn: 80,
                            }))
                        }
                        DownloadMode::AudioOnly => {
                            Ok(ResolvedMediaWithMeta::plain(ResolvedMedia::Dash {
                                video_urls: vec![],
                                audio_urls: vec![s],
                                real_qn: 80,
                            }))
                        }
                    }
                })
            })),
            ..TestHooks::default()
        };
        let (mgr, cfg_arc) = make_manager(&dir, 4, hooks).await;
        {
            let mut c = cfg_arc.write().await;
            c.ffmpeg_path = fake_ff.to_string_lossy().to_string();
        }
        let clip = sample_clip("BV1F02Same", 100, "ModeParallel", &format!("{srv}/x"));
        let t_all = mgr
            .enqueue(sample_req(clip.clone(), 80, DownloadMode::All))
            .await;
        let t_vid = mgr
            .enqueue(sample_req(clip.clone(), 80, DownloadMode::VideoOnly))
            .await;
        let t_aud = mgr
            .enqueue(sample_req(clip, 80, DownloadMode::AudioOnly))
            .await;

        let (s_all, s_vid, s_aud) = tokio::time::timeout(Duration::from_secs(10), async {
            (
                wait_for_status(&mgr, &t_all.id, |s| s == TaskStatus::Completed).await,
                wait_for_status(&mgr, &t_vid.id, |s| s == TaskStatus::Completed).await,
                wait_for_status(&mgr, &t_aud.id, |s| s == TaskStatus::Completed).await,
            )
        })
        .await
        .expect("p0_f02 timed out waiting for 3 parallel modes");

        let p_all = s_all.output_path.unwrap();
        let p_vid = s_vid.output_path.unwrap();
        let p_aud = s_aud.output_path.unwrap();
        assert!(p_all.ends_with(".mp4"));
        assert!(p_vid.ends_with(".mp4"));
        assert!(p_aud.ends_with(".m4a"));
        assert_ne!(p_all, p_vid);
        assert_ne!(p_all, p_aud);
        assert_ne!(p_vid, p_aud);

        // NEON-R1-05 / R2-03: Distinct video/audio bytes, real transfer overlap, and cancel AudioOnly mid-transfer!
        let (entered_audio_tx, mut entered_audio_rx) = watch::channel(false);
        let (hold_audio_tx, hold_audio_rx) = watch::channel(false);
        let video_bytes = Arc::new(vec![b'V'; 16_384]);
        let audio_bytes = Arc::new(vec![b'A'; 12_288]);
        let vb_srv = video_bytes.clone();
        let ab_srv = audio_bytes.clone();
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let srv2_handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener2.accept().await else {
                    break;
                };
                let vb = vb_srv.clone();
                let ab = ab_srv.clone();
                let eatx = entered_audio_tx.clone();
                let mut harx = hold_audio_rx.clone();
                tokio::spawn(async move {
                    let req = read_req_headers(&mut sock).await;
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (buf, etag, hold) = match path {
                        "/v.m4s" => (&vb, "\"fv\"", false),
                        "/a.m4s" => (&ab, "\"fa\"", false),
                        "/a_slow.m4s" => (&ab, "\"fa\"", true),
                        _ => return,
                    };
                    let total = buf.len() as u64;
                    if let Some((start, end_opt)) = parse_range_hdr(&req) {
                        let end = end_opt.unwrap_or(total - 1).min(total - 1);
                        let slice = &buf[start as usize..=end as usize];
                        let h = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nETag: {etag}\r\nConnection: close\r\n\r\n",
                            slice.len()
                        );
                        let _ = sock.write_all(h.as_bytes()).await;
                        if hold && end > start {
                            let _ = eatx.send(true);
                            let _ = harx.wait_for(|&v| v).await;
                        }
                        let _ = sock.write_all(slice).await;
                    }
                });
            }
        });
        let v2 = format!("http://{addr2}/v.m4s");
        let a2 = format!("http://{addr2}/a.m4s");
        let a2_slow = format!("http://{addr2}/a_slow.m4s");
        let hooks2 = TestHooks {
            resolve_override: Some(Arc::new(move |_clip, _qn, _fmt, mode| {
                let v = v2.clone();
                let a = a2.clone();
                let aslow = a2_slow.clone();
                Box::pin(async move {
                    match mode {
                        DownloadMode::All => {
                            Ok(ResolvedMediaWithMeta::plain(ResolvedMedia::Dash {
                                video_urls: vec![v],
                                audio_urls: vec![a],
                                real_qn: 80,
                            }))
                        }
                        DownloadMode::VideoOnly => {
                            Ok(ResolvedMediaWithMeta::plain(ResolvedMedia::Dash {
                                video_urls: vec![v],
                                audio_urls: vec![],
                                real_qn: 80,
                            }))
                        }
                        DownloadMode::AudioOnly => {
                            Ok(ResolvedMediaWithMeta::plain(ResolvedMedia::Dash {
                                video_urls: vec![],
                                audio_urls: vec![aslow],
                                real_qn: 80,
                            }))
                        }
                    }
                })
            })),
            ..TestHooks::default()
        };
        let (mgr2, cfg_arc2) = make_manager(&dir.join("m2"), 4, hooks2).await;
        {
            let mut c = cfg_arc2.write().await;
            c.ffmpeg_path = fake_ff.to_string_lossy().to_string();
        }
        let clip2 = sample_clip(
            "BV1F02Cancel",
            101,
            "ModeCancel",
            &format!("http://{addr2}/x"),
        );
        let c_all = mgr2
            .enqueue(sample_req(clip2.clone(), 80, DownloadMode::All))
            .await;
        let c_vid = mgr2
            .enqueue(sample_req(clip2.clone(), 80, DownloadMode::VideoOnly))
            .await;
        let c_aud = mgr2
            .enqueue(sample_req(clip2, 80, DownloadMode::AudioOnly))
            .await;
        tokio::time::timeout(Duration::from_secs(5), entered_audio_rx.wait_for(|&v| v))
            .await
            .unwrap()
            .unwrap();
        assert!(mgr2.cancel_task(&c_aud.id).await);
        let _ = hold_audio_tx.send(true);
        let cs_aud = wait_for_status(&mgr2, &c_aud.id, |s| s == TaskStatus::Cancelled).await;
        let cs_all = wait_for_status(&mgr2, &c_all.id, |s| s == TaskStatus::Completed).await;
        let cs_vid = wait_for_status(&mgr2, &c_vid.id, |s| s == TaskStatus::Completed).await;
        assert_eq!(cs_aud.status, TaskStatus::Cancelled);
        let mut expected_all = Vec::new();
        expected_all.extend_from_slice(&video_bytes);
        expected_all.extend_from_slice(&audio_bytes);
        assert_eq!(
            std::fs::read(cs_all.output_path.unwrap()).unwrap(),
            expected_all
        );
        assert_eq!(
            std::fs::read(cs_vid.output_path.unwrap()).unwrap(),
            *video_bytes
        );
        srv2_handle.abort();

        srv_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn p0_f03_different_resources_same_template_commit_without_overwrite() {
        let dir = mk_temp_dir("p0_f03");
        let (srv, srv_handle) =
            spawn_simple_data_server(Arc::new(b"NEW-DATA".to_vec()), Some("\"f03\""), 0).await;

        for round in 0..20 {
            let rdir = dir.join(format!("r{round}"));
            let (mgr, cfg_arc) = make_manager(&rdir, 4, TestHooks::default()).await;
            {
                let mut c = cfg_arc.write().await;
                c.name_format = "SameName".into();
                c.auto_number_when_exists = round % 2 == 0;
            }
            let pre_existing = rdir.join("downloads").join("SameName.jpg");
            std::fs::write(&pre_existing, b"EXISTING-PROTECTED").unwrap();

            let mut futs = Vec::new();
            for i in 0..4 {
                let m = mgr.clone();
                let clip = sample_clip(
                    &format!("opus_f03_{i}"),
                    i + 1,
                    "SameName",
                    &format!("{srv}/p.jpg"),
                );
                let req = sample_req(clip, 80, DownloadMode::All);
                futs.push(tokio::spawn(async move { m.download_and_wait(req).await }));
            }
            let mut oks = 0usize;
            let mut errs = 0usize;
            let mut paths = std::collections::HashSet::new();
            for f in futs {
                match f.await.unwrap() {
                    Ok(s) => {
                        oks += 1;
                        paths.insert(s.output_path.unwrap());
                    }
                    Err(e) => {
                        assert!(e.to_string().contains("已存在"), "unexpected error: {e}");
                        errs += 1;
                    }
                }
            }
            assert_eq!(std::fs::read(&pre_existing).unwrap(), b"EXISTING-PROTECTED");
            if round % 2 == 0 {
                assert_eq!(oks, 4);
                assert_eq!(errs, 0);
                assert_eq!(paths.len(), 4);
            } else {
                assert_eq!(oks, 0);
                assert_eq!(errs, 4);
            }
        }

        // R2-03: Empty-target A/B synchronized commit race (auto_number off AND on)!
        let listener_ab = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_ab = listener_ab.local_addr().unwrap();
        let srv_ab = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener_ab.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let req = read_req_headers(&mut sock).await;
                    let body: &[u8] = if req.contains("/a.jpg") {
                        b"AAA-WINNER"
                    } else {
                        b"BBB-WINNER"
                    };
                    let h = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(h.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                });
            }
        });
        for auto_num in [false, true] {
            let edir = dir.join(format!("empty_auto_{auto_num}"));
            let commit_bar = Arc::new(tokio::sync::Barrier::new(2));
            let cb = commit_bar.clone();
            let hooks_ab = TestHooks {
                before_commit: Some(Arc::new(move || {
                    let b = cb.clone();
                    Box::pin(async move {
                        b.wait().await;
                    })
                })),
                ..TestHooks::default()
            };
            let (mgr_ab, cfg_ab) = make_manager(&edir, 4, hooks_ab).await;
            {
                let mut c = cfg_ab.write().await;
                c.name_format = "EmptyRace".into();
                c.auto_number_when_exists = auto_num;
            }
            let m1 = mgr_ab.clone();
            let m2 = mgr_ab.clone();
            let ua = format!("http://{addr_ab}/a.jpg");
            let ub = format!("http://{addr_ab}/b.jpg");
            let fa = tokio::spawn(async move {
                m1.download_and_wait(sample_req(
                    sample_clip("opus_f03_a", 1, "EmptyRace", &ua),
                    80,
                    DownloadMode::All,
                ))
                .await
            });
            let fb = tokio::spawn(async move {
                m2.download_and_wait(sample_req(
                    sample_clip("opus_f03_b", 2, "EmptyRace", &ub),
                    80,
                    DownloadMode::All,
                ))
                .await
            });
            let (ra, rb) = (fa.await.unwrap(), fb.await.unwrap());
            if auto_num {
                let pa = PathBuf::from(ra.unwrap().output_path.unwrap());
                let pb = PathBuf::from(rb.unwrap().output_path.unwrap());
                assert_ne!(pa, pb);
                assert_eq!(std::fs::read(&pa).unwrap(), b"AAA-WINNER");
                assert_eq!(std::fs::read(&pb).unwrap(), b"BBB-WINNER");
            } else {
                let wins = usize::from(ra.is_ok()) + usize::from(rb.is_ok());
                assert_eq!(wins, 1, "auto_number=false must have exactly 1 winner");
                let (win_path, expect) = if let Ok(sa) = ra {
                    assert!(rb.unwrap_err().to_string().contains("已存在"));
                    (
                        PathBuf::from(sa.output_path.unwrap()),
                        b"AAA-WINNER".as_slice(),
                    )
                } else {
                    assert!(ra.unwrap_err().to_string().contains("已存在"));
                    (
                        PathBuf::from(rb.unwrap().output_path.unwrap()),
                        b"BBB-WINNER".as_slice(),
                    )
                };
                assert_eq!(std::fs::read(&win_path).unwrap(), expect);
            }
        }
        srv_ab.abort();

        srv_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn p0_f07_ffmpeg_child_failure_timeout_cancel_and_success_commit() {
        let dir = mk_temp_dir("p0_f07");
        let (srv, srv_handle) =
            spawn_simple_data_server(Arc::new(b"VIDEO-BYTES".to_vec()), Some("\"f07\""), 0).await;
        let fake_ff_fail = fake_ffmpeg_bin("fail_partial");
        let fake_ff_hold = fake_ffmpeg_bin("sleep_hold");
        let fake_ff_ok = fake_ffmpeg_bin("ok_copy_inputs");
        let make_hooks = || TestHooks {
            resolve_override: Some(Arc::new({
                let u = format!("{srv}/v.m4s");
                move |_c, _q, _f, _m| {
                    let u2 = u.clone();
                    Box::pin(async move {
                        Ok(ResolvedMediaWithMeta::plain(ResolvedMedia::Dash {
                            video_urls: vec![u2],
                            audio_urls: vec![],
                            real_qn: 80,
                        }))
                    })
                }
            })),
            ..TestHooks::default()
        };

        // 1) Failure with partial write
        let (mgr_fail, cfg_fail) = make_manager(&dir.join("fail"), 2, make_hooks()).await;
        cfg_fail.write().await.ffmpeg_path = fake_ff_fail.to_string_lossy().to_string();
        let res = mgr_fail
            .download_and_wait(sample_req(
                sample_clip("BV1F07Fail", 1, "F07Fail", "http://127.0.0.1:1/x"),
                80,
                DownloadMode::VideoOnly,
            ))
            .await;
        assert!(res.is_err());
        let left_fail: Vec<_> = std::fs::read_dir(dir.join("fail").join("downloads"))
            .unwrap()
            .flatten()
            .filter(|e| e.path().is_file())
            .collect();
        assert!(
            left_fail.is_empty(),
            "partial staging must be removed on failure: {left_fail:?}"
        );

        // 2) Timeout kill+wait
        let mut h_timeout = make_hooks();
        h_timeout.ffmpeg_timeout_override = Some(Duration::from_millis(200));
        let (mgr_to, cfg_to) = make_manager(&dir.join("timeout"), 2, h_timeout).await;
        cfg_to.write().await.ffmpeg_path = fake_ff_hold.to_string_lossy().to_string();
        let res_to = mgr_to
            .download_and_wait(sample_req(
                sample_clip("BV1F07To", 2, "F07To", "http://127.0.0.1:1/x"),
                80,
                DownloadMode::VideoOnly,
            ))
            .await;
        assert!(res_to.is_err());
        let left_to: Vec<_> = std::fs::read_dir(dir.join("timeout").join("downloads"))
            .unwrap()
            .flatten()
            .filter(|e| e.path().is_file())
            .collect();
        assert!(
            left_to.is_empty(),
            "staging must be removed after timeout kill+wait: {left_to:?}"
        );

        // 3) Cancel kill+wait
        let (mgr_can, cfg_can) = make_manager(&dir.join("cancel"), 2, make_hooks()).await;
        cfg_can.write().await.ffmpeg_path = fake_ff_hold.to_string_lossy().to_string();
        let t_can = mgr_can
            .enqueue(sample_req(
                sample_clip("BV1F07Can", 3, "F07Can", "http://127.0.0.1:1/x"),
                80,
                DownloadMode::VideoOnly,
            ))
            .await;
        let can_dl_dir = dir.join("cancel").join("downloads");
        for _ in 0..300 {
            let started = std::fs::read_dir(&can_dl_dir)
                .ok()
                .map(|rd| {
                    rd.flatten().any(|e| {
                        std::fs::read(e.path())
                            .map(|b| b.starts_with(b"in-progress-ffmpeg"))
                            .unwrap_or(false)
                    })
                })
                .unwrap_or(false);
            if started {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(mgr_can.cancel_task(&t_can.id).await);
        let left_can: Vec<_> = std::fs::read_dir(&can_dl_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().is_file())
            .collect();
        assert!(
            left_can.is_empty(),
            "staging must be removed after cancel kill+wait: {left_can:?}"
        );

        // 4) Success commit
        let (mgr_ok, cfg_ok) = make_manager(&dir.join("ok"), 2, make_hooks()).await;
        cfg_ok.write().await.ffmpeg_path = fake_ff_ok.to_string_lossy().to_string();
        let ok = mgr_ok
            .download_and_wait(sample_req(
                sample_clip("BV1F07Ok", 4, "F07Ok", "http://127.0.0.1:1/x"),
                80,
                DownloadMode::VideoOnly,
            ))
            .await
            .unwrap();
        let out_p = PathBuf::from(ok.output_path.unwrap());
        assert_eq!(out_p.extension().and_then(|e| e.to_str()), Some("mp4"));
        assert_eq!(std::fs::read(&out_p).unwrap(), b"VIDEO-BYTES");

        srv_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn p0_f08_commit_boundary_race_and_sidecar_no_overwrite() {
        let dir = mk_temp_dir("p0_f08");
        let (srv, srv_handle) =
            spawn_simple_data_server(Arc::new(b"FINAL-OK".to_vec()), Some("\"f08\""), 0).await;

        for round in 0..20 {
            let rdir = dir.join(format!("stop_{round}"));
            let (entered_tx, mut entered_rx) = watch::channel(false);
            let (proceed_tx, proceed_rx) = watch::channel(false);
            let counter = Arc::new(AtomicU64::new(0));
            let hooks = TestHooks {
                before_commit: Some(Arc::new(move || {
                    let e = entered_tx.clone();
                    let mut p = proceed_rx.clone();
                    Box::pin(async move {
                        let _ = e.send(true);
                        let _ = p.wait_for(|&v| v).await;
                    })
                })),
                side_effect_counter: Some(counter.clone()),
                ..TestHooks::default()
            };
            let (mgr, _) = make_manager(&rdir, 2, hooks).await;
            let t = mgr
                .enqueue(sample_req(
                    sample_clip(
                        &format!("opus_f08s_{round}"),
                        round as u64 + 1,
                        "StopFirst",
                        &format!("{srv}/a.jpg"),
                    ),
                    80,
                    DownloadMode::All,
                ))
                .await;
            tokio::time::timeout(Duration::from_secs(5), entered_rx.wait_for(|&v| v))
                .await
                .unwrap_or_else(|_| panic!("F08 round {round}: before_commit timeout"))
                .unwrap();
            let m_c = mgr.clone();
            let tid = t.id.clone();
            let c_task = tokio::spawn(async move { m_c.cancel_task(&tid).await });
            // NEON-R1-03: Wait until cancel_task has ACTUALLY registered TaskPhase::Cancelling
            // under QueueState before releasing `proceed` (never rely on yield_now!).
            let registered = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if mgr
                        .queue
                        .read()
                        .await
                        .entries
                        .get(&t.id)
                        .is_some_and(|e| e.phase == TaskPhase::Cancelling)
                    {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await;
            assert!(
                registered.is_ok(),
                "F08 round {round}: cancel_task did not register TaskPhase::Cancelling"
            );
            let _ = proceed_tx.send(true);
            assert!(c_task.await.unwrap());
            assert_eq!(counter.load(Ordering::SeqCst), 0);
            let final_s = mgr
                .list_tasks()
                .await
                .into_iter()
                .find(|x| x.id == t.id)
                .unwrap();
            assert_eq!(final_s.status, TaskStatus::Cancelled);

            // Commit-first case: cancel arriving after Committing entered must be rejected!
            let rdir2 = dir.join(format!("commit_{round}"));
            let commit_entered = Arc::new(Notify::new());
            let (allow_finish_tx, allow_finish_rx) = watch::channel(false);
            let counter2 = Arc::new(AtomicU64::new(0));
            let hooks2 = TestHooks {
                commit_entered_notify: Some(commit_entered.clone()),
                after_commit: Some(Arc::new(move || {
                    let mut af = allow_finish_rx.clone();
                    Box::pin(async move {
                        let _ = af.wait_for(|&v| v).await;
                    })
                })),
                side_effect_counter: Some(counter2.clone()),
                ..TestHooks::default()
            };
            let (mgr2, _) = make_manager(&rdir2, 2, hooks2).await;
            let t2 = mgr2
                .enqueue(sample_req(
                    sample_clip(
                        &format!("opus_f08c_{round}"),
                        round as u64 + 1,
                        "CommitFirst",
                        &format!("{srv}/a.jpg"),
                    ),
                    80,
                    DownloadMode::All,
                ))
                .await;
            tokio::time::timeout(Duration::from_secs(5), commit_entered.notified())
                .await
                .unwrap_or_else(|_| panic!("F08 round {round}: commit_entered timeout"));
            assert_eq!(
                mgr2.queue.read().await.entries.get(&t2.id).map(|e| e.phase),
                Some(TaskPhase::Committing),
                "F08 round {round}: task must be in TaskPhase::Committing"
            );
            assert!(
                !mgr2.cancel_task(&t2.id).await,
                "cancel must be rejected once Committing"
            );
            assert!(
                !mgr2.pause_task(&t2.id).await,
                "pause must be rejected once Committing"
            );
            let _ = allow_finish_tx.send(true);
            let done = wait_for_status(&mgr2, &t2.id, |s| s == TaskStatus::Completed).await;
            assert_eq!(counter2.load(Ordering::SeqCst), 1);
            assert!(PathBuf::from(done.output_path.unwrap()).is_file());
        }

        // R2-03: Sidecar no-overwrite through REAL main media completion path (download_cover=true)!
        let sc_dir = dir.join("sidecars_real");
        let v_url = format!("{srv}/v.m4s");
        let fake_ff = fake_ffmpeg_bin("ok_copy_inputs");
        let hooks_sc = TestHooks {
            resolve_override: Some(Arc::new(move |_c, _q, _f, _m| {
                let u = v_url.clone();
                Box::pin(async move {
                    Ok(ResolvedMediaWithMeta::plain(ResolvedMedia::Dash {
                        video_urls: vec![u],
                        audio_urls: vec![],
                        real_qn: 80,
                    }))
                })
            })),
            ..TestHooks::default()
        };
        let (mgr_sc, cfg_sc) = make_manager(&sc_dir, 2, hooks_sc).await;
        {
            let mut c = cfg_sc.write().await;
            c.name_format = "MainWithCover".into();
            c.ffmpeg_path = fake_ff.to_string_lossy().to_string();
        }
        let pre_cover = sc_dir.join("downloads").join("MainWithCover.jpg");
        std::fs::write(&pre_cover, b"KEEP-COVER").unwrap();
        let mut sc_req = sample_req(
            sample_clip(
                "BV1F08Cover",
                1,
                "MainWithCover",
                &format!("{srv}/cover.jpg"),
            ),
            80,
            DownloadMode::VideoOnly,
        );
        sc_req.download_cover = true;
        let sc_done = mgr_sc.download_and_wait(sc_req).await.unwrap();
        assert_eq!(sc_done.status, TaskStatus::Completed);
        assert_eq!(std::fs::read(&pre_cover).unwrap(), b"KEEP-COVER");
        assert!(
            sc_done
                .notice
                .as_deref()
                .is_some_and(|n| n.contains("封面未写入")),
            "expected visible sidecar collision notice, got {:?}",
            sc_done.notice
        );

        srv_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn p0_r2_02_controlled_stop_vs_lock_failure_and_retry_exhaustion() {
        let dir = mk_temp_dir("p0_r2_02_ctrl");

        // Cover all 3 failure sources (busy_lock, lock_io_err, retry_exhausted)
        // x all 4 deterministic orders (pause_first, cancel_first, pause_then_cancel, fail_first).
        for source in ["busy_lock", "lock_io_err", "retry_exhausted"] {
            for order in [
                "pause_first",
                "cancel_first",
                "pause_then_cancel",
                "fail_first",
            ] {
                let sdir = dir.join(format!("{source}_{order}"));
                let (entered_tx, mut entered_rx) = watch::channel(false);
                let (proceed_tx, proceed_rx) = watch::channel(false);

                let mut hooks = TestHooks {
                    before_lock_fail_settle: Some(Arc::new(move || {
                        let e = entered_tx.clone();
                        let mut p = proceed_rx.clone();
                        Box::pin(async move {
                            let _ = e.send(true);
                            let _ = p.wait_for(|&v| v).await;
                        })
                    })),
                    ..TestHooks::default()
                };
                if source == "lock_io_err" {
                    hooks.inject_lock_error = Some("simulated EACCES".into());
                } else if source == "retry_exhausted" {
                    hooks.resolve_override = Some(Arc::new(|_c, _q, _f, _m| {
                        Box::pin(async { Err(BiliError::Other("upstream 500".into())) })
                    }));
                }

                let (mgr, cfg_arc) = make_manager(&sdir, 4, hooks).await;
                {
                    let mut c = cfg_arc.write().await;
                    c.max_fail_retry = 0;
                }
                let clip = sample_clip(
                    &format!("opus_r2_{source}_{order}"),
                    99,
                    "StopRace",
                    "http://127.0.0.1:9/x.jpg",
                );

                // For busy_lock, hold owner.lock directly in the shared download dir.
                let _busy_guard = if source == "busy_lock" {
                    let req = sample_req(clip.clone(), 80, DownloadMode::All);
                    let dl_root = sdir.join("downloads");
                    std::fs::create_dir_all(&dl_root).unwrap();
                    let cfg_guard = cfg_arc.read().await;
                    let frozen = FrozenRequestParams::from_request(&req, &cfg_guard);
                    let l = WorkspaceLease::acquire(dl_root, frozen.request_digest, None)
                        .await
                        .unwrap();
                    Some(l)
                } else {
                    None
                };

                let task = mgr.enqueue(sample_req(clip, 80, DownloadMode::All)).await;
                tokio::time::timeout(Duration::from_secs(5), entered_rx.wait_for(|&v| v))
                    .await
                    .unwrap_or_else(|_| panic!("{source}/{order}: did not hit fail-settle hook"))
                    .unwrap();

                match order {
                    "pause_first" => {
                        let m = mgr.clone();
                        let tid = task.id.clone();
                        let p_fut = tokio::spawn(async move { m.pause_task(&tid).await });
                        tokio::time::timeout(Duration::from_secs(5), async {
                            loop {
                                if mgr
                                    .queue
                                    .read()
                                    .await
                                    .entries
                                    .get(&task.id)
                                    .is_some_and(|e| e.phase == TaskPhase::Pausing)
                                {
                                    break;
                                }
                                tokio::task::yield_now().await;
                            }
                        })
                        .await
                        .unwrap();
                        let _ = proceed_tx.send(true);
                        assert!(p_fut.await.unwrap(), "{source}/{order}: pause must succeed");
                        let s = wait_for_status(&mgr, &task.id, |st| {
                            matches!(
                                st,
                                TaskStatus::Paused | TaskStatus::Failed | TaskStatus::Cancelled
                            )
                        })
                        .await;
                        assert_eq!(s.status, TaskStatus::Paused, "{source}/{order}: got {s:?}");
                        assert!(mgr.cancel_task(&task.id).await);
                    }
                    "cancel_first" => {
                        let m = mgr.clone();
                        let tid = task.id.clone();
                        let c_fut = tokio::spawn(async move { m.cancel_task(&tid).await });
                        tokio::time::timeout(Duration::from_secs(5), async {
                            loop {
                                if mgr
                                    .queue
                                    .read()
                                    .await
                                    .entries
                                    .get(&task.id)
                                    .is_some_and(|e| e.phase == TaskPhase::Cancelling)
                                {
                                    break;
                                }
                                tokio::task::yield_now().await;
                            }
                        })
                        .await
                        .unwrap();
                        let _ = proceed_tx.send(true);
                        assert!(
                            c_fut.await.unwrap(),
                            "{source}/{order}: cancel must succeed"
                        );
                        let s = wait_for_status(&mgr, &task.id, |st| {
                            matches!(
                                st,
                                TaskStatus::Paused | TaskStatus::Failed | TaskStatus::Cancelled
                            )
                        })
                        .await;
                        assert_eq!(
                            s.status,
                            TaskStatus::Cancelled,
                            "{source}/{order}: got {s:?}"
                        );
                    }
                    "pause_then_cancel" => {
                        let m1 = mgr.clone();
                        let tid1 = task.id.clone();
                        let p_fut = tokio::spawn(async move { m1.pause_task(&tid1).await });
                        tokio::time::timeout(Duration::from_secs(5), async {
                            loop {
                                if mgr
                                    .queue
                                    .read()
                                    .await
                                    .entries
                                    .get(&task.id)
                                    .is_some_and(|e| e.phase == TaskPhase::Pausing)
                                {
                                    break;
                                }
                                tokio::task::yield_now().await;
                            }
                        })
                        .await
                        .unwrap();
                        let m2 = mgr.clone();
                        let tid2 = task.id.clone();
                        let c_fut = tokio::spawn(async move { m2.cancel_task(&tid2).await });
                        tokio::time::timeout(Duration::from_secs(5), async {
                            loop {
                                if mgr
                                    .queue
                                    .read()
                                    .await
                                    .entries
                                    .get(&task.id)
                                    .is_some_and(|e| e.phase == TaskPhase::Cancelling)
                                {
                                    break;
                                }
                                tokio::task::yield_now().await;
                            }
                        })
                        .await
                        .unwrap();
                        let _ = proceed_tx.send(true);
                        let _ = p_fut.await.unwrap();
                        assert!(
                            c_fut.await.unwrap(),
                            "{source}/{order}: cancel must succeed"
                        );
                        let s = wait_for_status(&mgr, &task.id, |st| {
                            matches!(
                                st,
                                TaskStatus::Paused | TaskStatus::Failed | TaskStatus::Cancelled
                            )
                        })
                        .await;
                        assert_eq!(
                            s.status,
                            TaskStatus::Cancelled,
                            "{source}/{order}: got {s:?}"
                        );
                    }
                    "fail_first" => {
                        let _ = proceed_tx.send(true);
                        let s = wait_for_status(&mgr, &task.id, |st| {
                            matches!(
                                st,
                                TaskStatus::Paused | TaskStatus::Failed | TaskStatus::Cancelled
                            )
                        })
                        .await;
                        assert_eq!(s.status, TaskStatus::Failed, "{source}/{order}: got {s:?}");
                        assert!(!mgr.cancel_task(&task.id).await);
                        assert!(!mgr.pause_task(&task.id).await);
                    }
                    _ => unreachable!(),
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn p0_f09_direct_helper_vs_queue_and_injected_lock_install_errors() {
        let dir = mk_temp_dir("p0_f09");
        let (srv, srv_handle) =
            spawn_simple_data_server(Arc::new(b"F09-DATA".to_vec()), Some("\"f09\""), 0).await;

        // 1) Injected lock error
        let hooks_lock = TestHooks {
            inject_lock_error: Some("os lock unsupported".into()),
            ..TestHooks::default()
        };
        let (mgr_lock, _) = make_manager(&dir.join("lock"), 2, hooks_lock).await;
        let err_l = mgr_lock
            .download_and_wait(sample_req(
                sample_clip("opusf09l", 1, "LockErr", &format!("{srv}/x.jpg")),
                80,
                DownloadMode::All,
            ))
            .await
            .unwrap_err();
        assert!(err_l.to_string().contains("文件锁不可用"));
        assert_eq!(mgr_lock.limiter.active_count(), 0);

        // 2) Injected install/hard-link error must preserve existing file & never fallback to rename
        let hooks_inst = TestHooks {
            inject_install_error: Some("EXDEV / hardlink unsupported".into()),
            ..TestHooks::default()
        };
        let (mgr_inst, _) = make_manager(&dir.join("inst"), 2, hooks_inst).await;
        let existing = dir.join("inst").join("downloads").join("Existing.jpg");
        std::fs::write(&existing, b"SAFE-ORIGINAL").unwrap();
        let err_i = mgr_inst
            .download_direct_urls(
                &[format!("{srv}/x.jpg")],
                "opusf09i",
                &dir.join("inst").join("downloads").join("Direct.jpg"),
                &TaskSignal::new(),
            )
            .await
            .unwrap_err();
        assert!(err_i.to_string().contains("无覆盖提交不可用"));
        assert_eq!(std::fs::read(&existing).unwrap(), b"SAFE-ORIGINAL");
        assert!(!dir
            .join("inst")
            .join("downloads")
            .join("Direct.jpg")
            .exists());

        // 3) Direct helper and queue competing for same exact filename with DISTINCT bytes
        let listener_mix = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_mix = listener_mix.local_addr().unwrap();
        let srv_mix = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener_mix.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let req = read_req_headers(&mut sock).await;
                    let body: &[u8] = if req.contains("/q.jpg") {
                        b"QUEUE-WIN"
                    } else {
                        b"DIRECT-WIN"
                    };
                    let h = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(h.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                });
            }
        });
        let (mgr_mix, cfg_mix) = make_manager(&dir.join("mix"), 2, TestHooks::default()).await;
        {
            let mut c = cfg_mix.write().await;
            c.name_format = "SharedTarget".into();
            c.auto_number_when_exists = false;
        }
        let target = dir.join("mix").join("downloads").join("SharedTarget.jpg");
        let m1 = mgr_mix.clone();
        let m2 = mgr_mix.clone();
        let u_q = format!("http://{addr_mix}/q.jpg");
        let u_d = format!("http://{addr_mix}/d.jpg");
        let t_q = tokio::spawn(async move {
            m1.download_and_wait(sample_req(
                sample_clip("opusf09mix", 1, "SharedTarget", &u_q),
                80,
                DownloadMode::All,
            ))
            .await
        });
        let target_d = target.clone();
        let t_d = tokio::spawn(async move {
            m2.download_direct_urls(&[u_d], "opusf09mix", &target_d, &TaskSignal::new())
                .await
        });
        let (rq, rd) = (t_q.await.unwrap(), t_d.await.unwrap());
        let ok_count = usize::from(rq.is_ok()) + usize::from(rd.is_ok());
        assert_eq!(
            ok_count, 1,
            "exactly one writer must win shared target: rq={rq:?}, rd={rd:?}"
        );
        if rq.is_ok() {
            assert_eq!(std::fs::read(&target).unwrap(), b"QUEUE-WIN");
            let e = rd.unwrap_err().to_string();
            assert!(
                e.contains("已存在") || e.contains("资源正被其他任务使用"),
                "unexpected loser error: {e}"
            );
        } else {
            assert_eq!(std::fs::read(&target).unwrap(), b"DIRECT-WIN");
            let e = rq.unwrap_err().to_string();
            assert!(
                e.contains("已存在") || e.contains("资源正被其他任务使用"),
                "unexpected loser error: {e}"
            );
        }
        assert_eq!(mgr_mix.limiter.active_count(), 0);
        srv_mix.abort();

        srv_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn p0_f06_queue_multithread_paused_cancel_cleans_owned_only() {
        let dir = mk_temp_dir("p0_f06_q");
        let (srv, srv_handle) =
            spawn_simple_data_server(Arc::new(synth_bytes(65_536, 26)), Some("\"f06q\""), 15).await;
        let v_url = format!("{srv}/v.m4s");
        let fake_ff = fake_ffmpeg_bin("ok_copy_inputs");
        let hooks = TestHooks {
            resolve_override: Some(Arc::new(move |_c, _q, _f, _m| {
                let u = v_url.clone();
                Box::pin(async move {
                    Ok(ResolvedMediaWithMeta::plain(ResolvedMedia::Dash {
                        video_urls: vec![u],
                        audio_urls: vec![],
                        real_qn: 80,
                    }))
                })
            })),
            ..TestHooks::default()
        };
        let (mgr, cfg_arc) = make_manager(&dir, 2, hooks).await;
        {
            let mut c = cfg_arc.write().await;
            c.multi_thread_count = 4;
            c.multi_thread_min_file_size_mb = 0;
            c.ffmpeg_path = fake_ff.to_string_lossy().to_string();
        }

        let sibling_dir = dir
            .join("downloads")
            .join(".bili-work")
            .join("v1")
            .join("sibling_sentinel");
        std::fs::create_dir_all(&sibling_dir).unwrap();
        let sentinel = sibling_dir.join("keep.part");
        std::fs::write(&sentinel, b"SIBLING-SAFE").unwrap();

        let t = mgr
            .enqueue(sample_req(
                sample_clip("BV1F06Q", 1, "F06Q", "http://127.0.0.1:1/x"),
                80,
                DownloadMode::VideoOnly,
            ))
            .await;
        wait_for_status(&mgr, &t.id, |s| s == TaskStatus::Downloading).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(mgr.pause_task(&t.id).await);
        // Cancel directly from settled Paused state -> exercises finish_paused_cancel!
        assert!(mgr.cancel_task(&t.id).await);

        fn walk_ws(root: &Path, out: &mut Vec<PathBuf>) {
            if let Ok(rd) = std::fs::read_dir(root) {
                for e in rd.flatten() {
                    let p = e.path();
                    if p.is_dir() {
                        walk_ws(&p, out);
                    } else {
                        out.push(p);
                    }
                }
            }
        }
        let mut files = Vec::new();
        walk_ws(&dir.join("downloads").join(".bili-work"), &mut files);
        let leftover: Vec<_> = files
            .into_iter()
            .filter(|p| {
                !p.starts_with(&sibling_dir)
                    && p.file_name().and_then(|n| n.to_str()) != Some("owner.lock")
            })
            .collect();
        assert!(
            leftover.is_empty(),
            "expected owned workspace cleaned, found: {leftover:?}"
        );
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"SIBLING-SAFE");

        // Immediate restart after cancel must succeed, reset progress from 0, and complete cleanly!
        assert!(mgr.resume_or_retry_task(&t.id).await);
        let done = wait_for_status(&mgr, &t.id, |s| s == TaskStatus::Completed).await;
        assert_eq!(
            std::fs::read(done.output_path.unwrap()).unwrap(),
            synth_bytes(65_536, 26)
        );
        mgr.queue.read().await.assert_invariants();

        srv_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn p0_a07_executor_drop_guard_cancels_signal_and_releases_owner() {
        let dir = mk_temp_dir("p0_a07_guard");
        let (mgr, _) = make_manager(&dir, 2, TestHooks::default()).await;
        let base_cfg = mgr.config.read().await.clone();
        let clip = sample_clip("BV1Guard", 1, "GuardTest", "http://127.0.0.1:1/x");
        let req = sample_req(clip, 80, DownloadMode::All);
        let frozen = FrozenRequestParams::from_request(&req, &base_cfg);
        let sig = TaskSignal::new();
        let control = ActiveControl::new(sig.clone());
        let mut rx = control.settled_rx.clone();
        let tid = "guard-task".to_string();
        let snap = DownloadTaskSnapshot {
            id: tid.clone(),
            av_id: "BV1Guard".into(),
            cid: 1,
            page: 1,
            title: "GuardTest".into(),
            requested_qn: 80,
            real_qn: 80,
            mode: DownloadMode::All,
            status: TaskStatus::Downloading,
            stage_label: "下载中".into(),
            downloaded_bytes: 100,
            total_bytes: 1000,
            speed_bytes_per_sec: 0,
            progress: 0.1,
            output_path: None,
            content_uri: None,
            notice: None,
            error: None,
        };
        {
            let mut q = mgr.queue.write().await;
            let k = frozen.owners_key.clone();
            q.owners.insert(k.clone(), tid.clone());
            q.order.push(tid.clone());
            q.entries.insert(
                tid.clone(),
                TaskEntry {
                    snapshot: snap,
                    request: req,
                    frozen,
                    generation: 1,
                    phase: TaskPhase::Running,
                    control,
                    workspace: None,
                    owner_key: Some(k),
                    has_executor: true,
                    published_main: None,
                },
            );
        }

        // Simulate abrupt executor exit (panic/abort) while an active writer is STILL running!
        let writers = ActiveWriters::new();
        let writer_guard = writers.enter();
        let active_lease = Arc::new(std::sync::Mutex::new(None));
        {
            let _guard = ExecutorDropGuard {
                manager: mgr.clone(),
                task_id: tid.clone(),
                generation: 1,
                signal: sig.clone(),
                writers: writers.clone(),
                active_lease,
                armed: true,
            };
        }
        assert!(
            sig.is_cancelled(),
            "drop guard must immediately cancel signal"
        );
        // R2-02: While active writer has NOT exited, task must NOT settle and owner MUST remain held!
        tokio::time::sleep(Duration::from_millis(40)).await;
        {
            let q = mgr.queue.read().await;
            assert_eq!(q.entries.get(&tid).unwrap().phase, TaskPhase::Running);
            assert!(
                !q.owners.is_empty(),
                "owner must stay held until writer exits"
            );
        }
        // Once the active writer exits, recovery task settles Failed and releases owner!
        drop(writer_guard);
        let settled = tokio::time::timeout(Duration::from_secs(5), wait_settled(&mut rx))
            .await
            .expect("drop guard settle timeout");
        assert_eq!(settled.status, TaskStatus::Failed);
        {
            let q = mgr.queue.read().await;
            q.assert_invariants();
            assert!(q.owners.is_empty(), "owner key must be released");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn p0_r2_02_executor_panic_during_active_workers_drains_and_releases() {
        let dir = mk_temp_dir("p0_r2_02_panic");
        let payload = Arc::new(synth_bytes(65_536, 31));
        let (srv, srv_handle) = spawn_simple_data_server(payload, Some("\"r2p\""), 5).await;
        let v_url = format!("{srv}/v.m4s");
        let hooks = TestHooks {
            resolve_override: Some(Arc::new(move |_c, _q, _f, _m| {
                let u = v_url.clone();
                Box::pin(async move {
                    Ok(ResolvedMediaWithMeta::plain(ResolvedMedia::Dash {
                        video_urls: vec![u],
                        audio_urls: vec![],
                        real_qn: 80,
                    }))
                })
            })),
            panic_after_workers_spawned: Some(Arc::new(AtomicBool::new(true))),
            ..TestHooks::default()
        };
        let (mgr, cfg_arc) = make_manager(&dir, 2, hooks).await;
        {
            let mut c = cfg_arc.write().await;
            c.multi_thread_count = 4;
            c.multi_thread_min_file_size_mb = 0;
        }
        let req = sample_req(
            sample_clip("BV1R2Panic", 77, "PanicDrain", "http://127.0.0.1:1/x"),
            80,
            DownloadMode::VideoOnly,
        );
        let frozen = FrozenRequestParams::from_request(&req, &cfg_arc.read().await.clone());
        let task = mgr.enqueue(req).await;
        let failed = wait_for_status(&mgr, &task.id, |s| s == TaskStatus::Failed).await;
        assert_eq!(failed.stage_label, "执行器异常终止");
        assert!(mgr.queue.read().await.owners.is_empty());
        assert_eq!(mgr.limiter.active_count(), 0);
        // Verify owner.lock is truly released and can be re-acquired cleanly.
        let reacquired =
            WorkspaceLease::acquire(dir.join("downloads"), frozen.request_digest, None).await;
        assert!(
            reacquired.is_ok(),
            "owner.lock must be released after panic drain"
        );
        srv_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn p0_r2_05_lease_released_before_settled_on_cancel_upgrade_and_skip() {
        let dir = mk_temp_dir("p0_r2_05_lease");
        let (mgr, cfg_arc) = make_manager(&dir, 2, TestHooks::default()).await;
        let dl_root = dir.join("downloads");
        std::fs::create_dir_all(&dl_root).unwrap();

        // 1) Running cancel (`finish_cancel_and_cleanup`)
        // 2) Pause upgraded to cancel (`finish_or_upgrade_pause` with Cancelling)
        for case in ["running_cancel", "pause_upgrade_cancel"] {
            let clip = sample_clip(
                &format!("BV1R205_{case}"),
                1,
                "LeaseOrder",
                "http://127.0.0.1:9/x.jpg",
            );
            let req = sample_req(clip, 80, DownloadMode::All);
            let base_cfg = cfg_arc.read().await.clone();
            let frozen = FrozenRequestParams::from_request(&req, &base_cfg);
            let lease_arc =
                WorkspaceLease::acquire(dl_root.clone(), frozen.request_digest.clone(), None)
                    .await
                    .unwrap();
            let weak = Arc::downgrade(&lease_arc);
            let sig = TaskSignal::new();
            sig.cancel();
            let control = ActiveControl::new(sig.clone());
            let mut rx = control.settled_rx.clone();
            let tid = format!("r205-{case}");
            let snap = DownloadTaskSnapshot {
                id: tid.clone(),
                av_id: req.clip.av_id.clone(),
                cid: 1,
                page: 1,
                title: "LeaseOrder".into(),
                requested_qn: 80,
                real_qn: 80,
                mode: DownloadMode::All,
                status: TaskStatus::Downloading,
                stage_label: "下载中".into(),
                downloaded_bytes: 0,
                total_bytes: 0,
                speed_bytes_per_sec: 0,
                progress: 0.0,
                output_path: None,
                content_uri: None,
                notice: None,
                error: None,
            };
            {
                let mut q = mgr.queue.write().await;
                let k = frozen.owners_key.clone();
                q.owners.insert(k.clone(), tid.clone());
                q.order.push(tid.clone());
                q.entries.insert(
                    tid.clone(),
                    TaskEntry {
                        snapshot: snap,
                        request: req,
                        frozen: frozen.clone(),
                        generation: 1,
                        phase: TaskPhase::Cancelling,
                        control,
                        workspace: Some(lease_arc.clone()),
                        owner_key: Some(k),
                        has_executor: true,
                        published_main: None,
                    },
                );
            }
            let active_lease = Arc::new(std::sync::Mutex::new(Some(lease_arc.clone())));
            let mut lease_slot = Some(lease_arc);
            let mut permit_slot: Option<ConcurrencyPermit> = None;

            if case == "running_cancel" {
                mgr.finish_cancel_and_cleanup(
                    &tid,
                    1,
                    &sig,
                    &mut permit_slot,
                    &mut lease_slot,
                    &active_lease,
                )
                .await;
            } else {
                mgr.finish_or_upgrade_pause(
                    &tid,
                    1,
                    &sig,
                    &mut permit_slot,
                    &mut lease_slot,
                    &active_lease,
                )
                .await;
            }

            let settled = tokio::time::timeout(Duration::from_secs(2), wait_settled(&mut rx))
                .await
                .unwrap();
            assert_eq!(settled.status, TaskStatus::Cancelled, "{case}");
            assert_eq!(
                weak.strong_count(),
                0,
                "{case}: Arc<WorkspaceLease> strong count must be 0 when Settled is emitted"
            );
            assert!(
                active_lease.lock().unwrap().is_none(),
                "{case}: active_lease must be cleared before Settled"
            );
            let re = WorkspaceLease::acquire(dl_root.clone(), frozen.request_digest, None).await;
            assert!(
                re.is_ok(),
                "{case}: owner.lock must be immediately re-acquirable"
            );
        }

        // 3) Dedup skip (`run_task_guarded` -> `settle_skipped`): verify owner.lock released & workspace cleared
        let (mgr_skip, cfg_skip) = make_manager(&dir.join("skip"), 2, TestHooks::default()).await;
        let skip_dl = dir.join("skip").join("downloads");
        std::fs::create_dir_all(&skip_dl).unwrap();
        let skip_file = skip_dl.join("SkipExisting.jpg");
        std::fs::write(&skip_file, b"EXISTING").unwrap();
        {
            let mut c = cfg_skip.write().await;
            c.use_repo = true;
            c.name_format = "SkipExisting".into();
        }
        let skip_clip = sample_clip(
            "opusR205Skip",
            1,
            "SkipExisting",
            "http://127.0.0.1:9/x.jpg",
        );
        let skip_req = sample_req(skip_clip.clone(), 80, DownloadMode::All);
        let skip_frozen =
            FrozenRequestParams::from_request(&skip_req, &cfg_skip.read().await.clone());
        let rec = DownloadRepo::make_record(&skip_clip.av_id, 80, 1);
        mgr_skip.repo.write().await.insert_and_save(&rec).unwrap();
        let skip_snap = mgr_skip.download_and_wait(skip_req).await.unwrap();
        assert_eq!(skip_snap.status, TaskStatus::Skipped);
        assert!(
            mgr_skip
                .queue
                .read()
                .await
                .entries
                .get(&skip_snap.id)
                .is_some_and(|e| e.workspace.is_none()),
            "skip: entry.workspace must be None when Settled"
        );
        let re_skip = WorkspaceLease::acquire(skip_dl, skip_frozen.request_digest, None).await;
        assert!(
            re_skip.is_ok(),
            "skip: owner.lock must be immediately re-acquirable after Skipped"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn p0_r2_08_paused_cancel_panic_guard_releases_lease_and_owners() {
        let dir = mk_temp_dir("p0_r2_08_panic_guard");
        let dl_root = dir.join("downloads");
        std::fs::create_dir_all(&dl_root).unwrap();
        let hooks = TestHooks {
            panic_during_paused_cancel: Some(Arc::new(AtomicBool::new(true))),
            ..TestHooks::default()
        };
        let (mgr, cfg_arc) = make_manager(&dir, 2, hooks).await;
        let clip = sample_clip("BV1R208G", 1, "CancelGuard", "http://127.0.0.1:9/x.jpg");
        let req = sample_req(clip, 80, DownloadMode::All);
        let frozen = FrozenRequestParams::from_request(&req, &cfg_arc.read().await.clone());
        let lease_arc =
            WorkspaceLease::acquire(dl_root.clone(), frozen.request_digest.clone(), None)
                .await
                .unwrap();
        let weak = Arc::downgrade(&lease_arc);
        let tid = "r208-panic-guard".to_string();
        let snap = DownloadTaskSnapshot {
            id: tid.clone(),
            av_id: req.clip.av_id.clone(),
            cid: 1,
            page: 1,
            title: "CancelGuard".into(),
            requested_qn: 80,
            real_qn: 80,
            mode: DownloadMode::All,
            status: TaskStatus::Paused,
            stage_label: "已暂停（保留断点）".into(),
            downloaded_bytes: 0,
            total_bytes: 0,
            speed_bytes_per_sec: 0,
            progress: 0.0,
            output_path: None,
            content_uri: None,
            notice: None,
            error: None,
        };
        {
            let mut q = mgr.queue.write().await;
            let k = frozen.owners_key.clone();
            q.owners.insert(k.clone(), tid.clone());
            q.order.push(tid.clone());
            q.entries.insert(
                tid.clone(),
                TaskEntry {
                    snapshot: snap,
                    request: req,
                    frozen: frozen.clone(),
                    generation: 1,
                    phase: TaskPhase::Settled,
                    control: ActiveControl::new(TaskSignal::new()),
                    workspace: Some(lease_arc),
                    owner_key: Some(k),
                    has_executor: false,
                    published_main: None,
                },
            );
        }

        // Cancel paused task; detached cleanup panics, PausedCancelDropGuard must recover & release.
        let cancel_fut = mgr.cancel_task(&tid);
        drop(cancel_fut);
        // Trigger cancel and immediately drop wait while spawned cleanup runs.
        assert!(mgr.begin_cancel_one(&tid, None).await.is_some());
        let failed = wait_for_status(&mgr, &tid, |s| s == TaskStatus::Failed).await;
        assert_eq!(failed.stage_label, "取消清理异常终止");
        assert!(mgr.queue.read().await.owners.is_empty());
        assert_eq!(weak.strong_count(), 0);
        let re = WorkspaceLease::acquire(dl_root, frozen.request_digest, None).await;
        assert!(
            re.is_ok(),
            "owner.lock must be released by PausedCancelDropGuard"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Strictly parse a single line of `tasklist /FO CSV /NH` into exactly 5 quoted columns.
    #[cfg(target_os = "windows")]
    fn parse_quoted_csv_5(line: &str) -> std::result::Result<[String; 5], String> {
        let mut fields = Vec::with_capacity(5);
        let bytes = line.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] != b'"' {
                return Err(format!("CSV field missing opening quote: {line}"));
            }
            i += 1;
            let mut val = String::new();
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'"' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                        val.push('"');
                        i += 2;
                    } else {
                        i += 1;
                        closed = true;
                        break;
                    }
                } else {
                    let ch = line[i..]
                        .chars()
                        .next()
                        .ok_or_else(|| format!("invalid UTF-8 boundary in CSV: {line}"))?;
                    val.push(ch);
                    i += ch.len_utf8();
                }
            }
            if !closed {
                return Err(format!("CSV field missing closing quote: {line}"));
            }
            fields.push(val);
            if i == bytes.len() {
                break;
            }
            if bytes[i] != b',' {
                return Err(format!("expected comma separator in CSV: {line}"));
            }
            i += 1;
            if i == bytes.len() {
                return Err(format!("trailing comma in CSV line: {line}"));
            }
        }
        if fields.len() != 5 {
            return Err(format!(
                "expected exactly 5 CSV columns, got {}: {line}",
                fields.len()
            ));
        }
        fields
            .try_into()
            .map_err(|_| format!("failed to convert CSV columns: {line}"))
    }

    /// Pure strict parser for `tasklist /FI "PID eq <pid>" /NH /FO CSV` output (R2-10).
    /// Returns `Ok(true)` iff target PID is confirmed running, `Ok(false)` iff reliably absent,
    /// and `Err(...)` for command failures, empty output, non-numeric PIDs, truncated/malformed CSV,
    /// mixed non-CSV lines, or unrecognized/unrelated INFO messages.
    #[cfg(target_os = "windows")]
    fn parse_tasklist_csv_output(
        pid: u32,
        out: &std::process::Output,
    ) -> std::result::Result<bool, String> {
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(format!(
                "tasklist exited with status={}: {}",
                out.status,
                stderr.trim()
            ));
        }
        let stdout = std::str::from_utf8(&out.stdout)
            .map_err(|e| format!("tasklist stdout not valid UTF-8: {e}"))?;
        let trimmed = stdout.trim();
        if trimmed.is_empty() {
            return Err("tasklist returned empty output".into());
        }
        let lines: Vec<&str> = trimmed
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if lines.is_empty() {
            return Err("tasklist returned blank lines only".into());
        }

        if lines.iter().any(|l| l.starts_with('"')) {
            let mut found = false;
            for line in lines {
                let cols = parse_quoted_csv_5(line)?;
                let pid_col = cols[1].trim();
                if pid_col.is_empty() || !pid_col.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(format!("non-numeric PID field '{pid_col}' in CSV: {line}"));
                }
                let parsed_pid = pid_col
                    .parse::<u32>()
                    .map_err(|e| format!("invalid u32 PID '{pid_col}': {e}"))?;
                if parsed_pid == pid {
                    found = true;
                }
            }
            return Ok(found);
        }

        // Absent-task branch: accept ONLY a single exact standard Windows `tasklist` message.
        if lines.len() != 1 {
            return Err(format!(
                "unexpected multi-line non-CSV tasklist output: {trimmed}"
            ));
        }
        let single = lines[0];
        let lower = single.to_ascii_lowercase();
        if lower == "info: no tasks are running which match the specified criteria." {
            return Ok(false);
        }
        if let Some(rest) = single
            .strip_prefix("信息:")
            .or_else(|| single.strip_prefix("信息："))
        {
            let normalized = rest.trim().trim_end_matches('。').trim_end_matches('.');
            if normalized == "没有运行的任务匹配指定标准" {
                return Ok(false);
            }
        }
        Err(format!("unrecognized tasklist output: {single}"))
    }

    #[cfg(target_os = "windows")]
    fn is_pid_alive_windows(pid: u32) -> std::result::Result<bool, String> {
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output()
            .map_err(|e| format!("failed to launch tasklist: {e}"))?;
        parse_tasklist_csv_output(pid, &out)
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn p0_r2_10_parse_tasklist_csv_output_strict_matrix() {
        use std::os::windows::process::ExitStatusExt;
        use std::process::{ExitStatus, Output};

        let mk = |code: u32, stdout: &str, stderr: &str| Output {
            status: ExitStatus::from_raw(code),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        };

        // 1) Real own PID -> Ok(true)
        assert_eq!(is_pid_alive_windows(std::process::id()), Ok(true));

        // 2) Real exited child PID -> Ok(false)
        let mut child = std::process::Command::new("cmd")
            .args(["/C", "exit", "0"])
            .spawn()
            .expect("spawn short cmd");
        let child_pid = child.id();
        assert!(child.wait().unwrap().success());
        assert_eq!(is_pid_alive_windows(child_pid), Ok(false));

        // 3) Synthetic valid CSV & localized exact absent INFO
        assert_eq!(
            parse_tasklist_csv_output(
                4242,
                &mk(
                    0,
                    "\"app.exe\",\"4242\",\"Console\",\"1\",\"12,345 K\"\r\n",
                    ""
                )
            ),
            Ok(true)
        );
        assert_eq!(
            parse_tasklist_csv_output(
                4242,
                &mk(
                    0,
                    "\"other.exe\",\"9999\",\"Console\",\"1\",\"1,234 K\"\r\n",
                    ""
                )
            ),
            Ok(false)
        );
        assert_eq!(
            parse_tasklist_csv_output(
                4242,
                &mk(
                    0,
                    "INFO: No tasks are running which match the specified criteria.\r\n",
                    ""
                )
            ),
            Ok(false)
        );
        assert_eq!(
            parse_tasklist_csv_output(4242, &mk(0, "信息: 没有运行的任务匹配指定标准。\r\n", "")),
            Ok(false)
        );
        assert_eq!(
            parse_tasklist_csv_output(4242, &mk(0, "信息：没有运行的任务匹配指定标准\r\n", "")),
            Ok(false)
        );

        // 4) Strict error cases (must NEVER collapse to Ok(false)!)
        assert!(parse_tasklist_csv_output(4242, &mk(1, "", "access denied")).is_err());
        assert!(parse_tasklist_csv_output(4242, &mk(0, "   \r\n", "")).is_err());
        assert!(parse_tasklist_csv_output(4242, &mk(0, "not CSV at all\r\n", "")).is_err());
        assert!(parse_tasklist_csv_output(
            4242,
            &mk(
                0,
                "\"test.exe\",\"not-a-pid\",\"Console\",\"1\",\"1 K\"\r\n",
                ""
            )
        )
        .is_err());
        assert!(parse_tasklist_csv_output(4242, &mk(0, "\"test.exe\",\"", "")).is_err());
        assert!(parse_tasklist_csv_output(
            4242,
            &mk(0, "INFO: no results available from provider\r\n", "")
        )
        .is_err());
        assert!(parse_tasklist_csv_output(
            4242,
            &mk(0, "\"a.exe\",\"42\",\"Console\",\"1\"\r\n", "")
        )
        .is_err());
        assert!(parse_tasklist_csv_output(
            4242,
            &mk(
                0,
                "\"a.exe\",\"42\",\"Console\",\"1\",\"1 K\",\"extra\"\r\n",
                ""
            )
        )
        .is_err());
        assert!(parse_tasklist_csv_output(
            4242,
            &mk(
                0,
                "\"a.exe\",\"42\",\"Console\",\"1\",\"1 K\"\r\ngarbage\r\n",
                ""
            )
        )
        .is_err());
        assert!(parse_tasklist_csv_output(
            4242,
            &mk(
                0,
                "INFO: No tasks are running which match the specified criteria.\r\nextra line\r\n",
                ""
            )
        )
        .is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn p0_ffmpeg_panic_during_mux_terminates_child_and_releases_resources() {
        let dir = mk_temp_dir("p0_ffmpeg_panic_mux");
        let dl_root = dir.join("downloads");
        std::fs::create_dir_all(&dl_root).unwrap();
        let fake_ff = fake_ffmpeg_bin("sleep_hold_pid");
        let payload = Arc::new(synth_bytes(8192, 55));
        let (srv, srv_handle) = spawn_simple_data_server(payload, Some("\"ffp\""), 0).await;
        let v_url = format!("{srv}/v.m4s");
        let a_url = format!("{srv}/a.m4s");
        let pid_file = dl_root.join("fake_ffmpeg.pid");
        let pid_file_hook = pid_file.clone();
        let hooks = TestHooks {
            resolve_override: Some(Arc::new(move |_c, _q, _f, _m| {
                let v = v_url.clone();
                let a = a_url.clone();
                Box::pin(async move {
                    Ok(ResolvedMediaWithMeta::plain(ResolvedMedia::Dash {
                        video_urls: vec![v],
                        audio_urls: vec![a],
                        real_qn: 80,
                    }))
                })
            })),
            panic_during_mux: Some(Arc::new(move || {
                let pf = pid_file_hook.clone();
                Box::pin(async move {
                    tokio::time::timeout(Duration::from_secs(5), async {
                        loop {
                            if let Ok(txt) = std::fs::read_to_string(&pf) {
                                if txt.lines().count() >= 2 {
                                    break;
                                }
                            }
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await
                    .expect("fake ffmpeg pid file did not appear");
                })
            })),
            ..TestHooks::default()
        };
        let (mgr, cfg_arc) = make_manager(&dir, 2, hooks).await;
        {
            let mut c = cfg_arc.write().await;
            c.ffmpeg_path = fake_ff.to_string_lossy().to_string();
            c.save_path = dl_root.to_string_lossy().to_string();
            c.multi_thread_count = 1;
            c.multi_thread_min_file_size_mb = 100;
        }
        let req = sample_req(
            sample_clip("BV1FFPanic", 99, "FfmpegPanic", "http://127.0.0.1:1/x"),
            80,
            DownloadMode::All,
        );
        let frozen = FrozenRequestParams::from_request(&req, &cfg_arc.read().await.clone());
        let task = mgr.enqueue(req).await;
        let failed = wait_for_status(&mgr, &task.id, |s| s == TaskStatus::Failed).await;

        // R2-10: Check PID strictly ONCE with ZERO sleep and ZERO polling immediately upon Failed!
        let pid_txt = std::fs::read_to_string(&pid_file).expect("pid file missing");
        let mut lines = pid_txt.lines();
        let pid: u32 = lines.next().unwrap().trim().parse().unwrap();
        let staging_path = PathBuf::from(lines.next().unwrap().trim());
        #[cfg(target_os = "windows")]
        let alive_at_failed = is_pid_alive_windows(pid);
        #[cfg(target_os = "windows")]
        assert_eq!(
            alive_at_failed,
            Ok(false),
            "R2-10: FFmpeg child PID {pid} must ALREADY be exited before Failed notification (got {alive_at_failed:?})"
        );
        #[cfg(not(target_os = "windows"))]
        let _ = pid;

        assert_eq!(failed.stage_label, "执行器异常终止");
        assert!(mgr.queue.read().await.owners.is_empty());
        assert_eq!(mgr.limiter.active_count(), 0);

        let staging_gone_immediately = !staging_path.exists();
        #[cfg(target_os = "windows")]
        println!(
            "FFMPEG_PANIC_PROOF pid={pid} alive_at_failed={alive_at_failed:?} staging={} gone_immediately={staging_gone_immediately}",
            staging_path.display()
        );
        #[cfg(not(target_os = "windows"))]
        println!(
            "FFMPEG_PANIC_PROOF pid={pid} alive_at_failed=unverified_non_windows staging={} gone_immediately={staging_gone_immediately}",
            staging_path.display()
        );
        if staging_path.exists() {
            std::fs::remove_file(&staging_path)
                .expect("staging file handle must be released and deletable after panic");
        }
        assert!(!staging_path.exists(), "staging file must not remain");

        let reacquired = WorkspaceLease::acquire(dl_root, frozen.request_digest, None).await;
        assert!(
            reacquired.is_ok(),
            "owner.lock must be released after FFmpeg panic"
        );
        srv_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn p0_r2_08_locked_part_cleanup_failure_with_dropped_caller() {
        use std::os::windows::fs::OpenOptionsExt;

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();

        rt.block_on(async {
            const N: usize = 16_384;
            let data = Arc::new(synth_bytes(N, 73));
            let pass = Arc::new(std::sync::atomic::AtomicUsize::new(1));
            let (sent_tx, mut sent_rx) = tokio::sync::watch::channel(false);
            let (allow_end_tx, allow_end_rx) = tokio::sync::watch::channel(false);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let pass_srv = pass.clone();
            let data_srv = data.clone();
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else {
                        break;
                    };
                    let p = pass_srv.load(Ordering::SeqCst);
                    let st = sent_tx.clone();
                    let mut ae = allow_end_rx.clone();
                    let d = data_srv.clone();
                    tokio::spawn(async move {
                        let mut buf = vec![0u8; 4096];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let raw = String::from_utf8_lossy(&buf[..n]);
                        let range = raw
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.trim().eq_ignore_ascii_case("range").then(|| v.trim())
                            })
                            .unwrap_or("");
                        if range == "bytes=0-0" {
                            let hdr = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/{N}\r\nContent-Length: 1\r\nETag: \"L8\"\r\nConnection: close\r\n\r\n"
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(&d[..1]).await;
                        } else if p == 1 {
                            let hdr = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/{N}\r\nContent-Length: {N}\r\nETag: \"L8\"\r\nConnection: close\r\n\r\n",
                                N - 1
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(&d[..4096]).await;
                            let _ = sock.flush().await;
                            let _ = st.send(true);
                            let _ = ae.wait_for(|&v| v).await;
                        } else {
                            let hdr = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/{N}\r\nContent-Length: {N}\r\nETag: \"L8\"\r\nConnection: close\r\n\r\n",
                                N - 1
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(&d).await;
                        }
                        let _ = sock.flush().await;
                    });
                }
            });

            let dir = mk_temp_dir("p0_r2_08_locked_drop_wb");
            let dl_root = dir.join("downloads");
            std::fs::create_dir_all(&dl_root).unwrap();
            let v_url = format!("http://{addr}/v.m4s");
            let hooks = TestHooks {
                resolve_override: Some(Arc::new(move |_c, _q, _f, _m| {
                    let u = v_url.clone();
                    Box::pin(async move {
                        Ok(ResolvedMediaWithMeta::plain(ResolvedMedia::Dash {
                            video_urls: vec![u],
                            audio_urls: vec![],
                            real_qn: 80,
                        }))
                    })
                })),
                ..TestHooks::default()
            };
            let (mgr, cfg_arc) = make_manager(&dir, 2, hooks).await;
            {
                let mut c = cfg_arc.write().await;
                c.save_path = dl_root.to_string_lossy().to_string();
                c.ffmpeg_path = fake_ffmpeg_bin("ok_copy_inputs").to_string_lossy().to_string();
                c.multi_thread_count = 1;
                c.multi_thread_min_file_size_mb = 100;
            }
            let req = sample_req(
                sample_clip("BV1R208Lock", 7, "LockedDrop", "http://127.0.0.1:1/x"),
                80,
                DownloadMode::VideoOnly,
            );
            let task = mgr.enqueue(req.clone()).await;
            tokio::time::timeout(Duration::from_secs(5), sent_rx.wait_for(|&v| v))
                .await
                .unwrap()
                .unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            let pause_fut = mgr.pause_task(&task.id);
            let _ = allow_end_tx.send(true);
            assert!(pause_fut.await);
            assert_eq!(
                mgr.list_tasks().await[0].status,
                TaskStatus::Paused,
                "task must be paused with verified .part"
            );

            // Find the paused task's actual seg-0000.part and hold READ|WRITE share (denies DELETE).
            let mut parts = Vec::new();
            let mut stack = vec![dl_root.join(".bili-work")];
            while let Some(d) = stack.pop() {
                if let Ok(rd) = std::fs::read_dir(d) {
                    for e in rd.flatten() {
                        let p = e.path();
                        if p.is_dir() {
                            stack.push(p);
                        } else if p.extension().is_some_and(|ex| ex == "part") {
                            parts.push(p);
                        }
                    }
                }
            }
            assert_eq!(parts.len(), 1, "expected 1 paused .part file");
            let part = parts[0].clone();
            let guard = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(3)
                .open(&part)
                .unwrap();

            // Block single blocking thread, initiate cancel_task, drop Future on Pending, then release!
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let gate = tokio::task::spawn_blocking(move || {
                started_tx.send(()).unwrap();
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
            });
            started_rx.await.unwrap();
            let mut fut = Box::pin(mgr.cancel_task(&task.id));
            let poll = std::future::poll_fn(|cx| {
                std::task::Poll::Ready(std::future::Future::poll(fut.as_mut(), cx))
            })
            .await;
            assert!(poll.is_pending());
            drop(fut);
            release_tx.send(()).unwrap();
            gate.await.unwrap();
            tokio::task::spawn_blocking(|| {}).await.unwrap();

            let failed = wait_for_status(&mgr, &task.id, |s| s == TaskStatus::Failed).await;
            assert_eq!(failed.stage_label, "取消清理失败");
            assert!(
                mgr.queue.read().await.owners.is_empty(),
                "owners must be released on failed dropped paused-cancel"
            );
            let mut saw_pending = false;
            let mut saw_manifest = false;
            let mut stack = vec![dl_root.join(".bili-work")];
            while let Some(d) = stack.pop() {
                if let Ok(rd) = std::fs::read_dir(d) {
                    for e in rd.flatten() {
                        let p = e.path();
                        if p.is_dir() {
                            stack.push(p);
                        } else if p.file_name().is_some_and(|n| n == ".pending_cleanup") {
                            saw_pending = true;
                        } else if p.file_name().is_some_and(|n| n == "manifest.json") {
                            saw_manifest = true;
                        }
                    }
                }
            }
            assert!(saw_pending, ".pending_cleanup marker must be written");
            assert!(!saw_manifest, "manifest.json must be invalidated");

            // Unlock and retry -> completes cleanly and deletes previously locked .part!
            drop(guard);
            pass.store(2, Ordering::SeqCst);
            assert!(mgr.resume_or_retry_task(&task.id).await);
            let done = wait_for_status(&mgr, &task.id, |s| s == TaskStatus::Completed).await;
            assert!(done.output_path.is_some());
            assert!(!part.exists(), "previously locked .part must be drained on retry");

            srv.abort();
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn platform_mock_records_content_uri_and_repo_dedup_uses_output_exists() {
        let dir = mk_temp_dir("platform_mock");
        let (srv, srv_handle) = spawn_simple_data_server(
            Arc::new(b"ANDROID-EXPORTED-BYTES".to_vec()),
            Some("\"mock-export\""),
            0,
        )
        .await;

        let platform = Arc::new(MockPlatform::default());
        let (mgr, cfg_arc) =
            make_manager_with_platform(&dir, 2, TestHooks::default(), platform.clone()).await;
        {
            let mut c = cfg_arc.write().await;
            c.use_repo = true;
            c.save_to_repo = true;
            c.name_format = "MockItem".into();
        }

        let clip = sample_clip("opusMock", 7, "MockItem", &format!("{srv}/cover.jpg"));
        let req = sample_req(clip.clone(), 80, DownloadMode::All);

        // 1) First download exports via MockPlatform and records content_uri.
        let done = mgr.download_and_wait(req.clone()).await.unwrap();
        assert_eq!(done.status, TaskStatus::Completed);
        assert_eq!(
            done.output_path.as_deref(),
            Some("Download/BilibiliDown/MockItem.jpg")
        );
        let uri1 = done
            .content_uri
            .clone()
            .expect("snapshot must keep content_uri");
        assert_eq!(uri1, "content://media/external/downloads/1");
        assert_eq!(platform.state.publish_count.load(Ordering::SeqCst), 1);

        let history_entries = mgr.history.read().await.list(None);
        assert_eq!(history_entries.len(), 1);
        assert_eq!(
            history_entries[0].output_path,
            "Download/BilibiliDown/MockItem.jpg"
        );
        assert_eq!(
            history_entries[0].content_uri.as_deref(),
            Some(uri1.as_str())
        );
        assert_eq!(
            history_entries[0].file_size,
            b"ANDROID-EXPORTED-BYTES".len() as u64
        );

        // MockPlatform did NOT delete the private staging file; StagingFile::Drop must.
        let save_root = dir.join("downloads");
        let leftover_staging: Vec<_> = std::fs::read_dir(&save_root)
            .unwrap()
            .flatten()
            .filter(|e| e.path().is_file() && e.file_name().to_string_lossy().starts_with(".bili-"))
            .collect();
        assert!(
            leftover_staging.is_empty(),
            "private staging files must be removed on Drop: {leftover_staging:?}"
        );

        // 2) Repo already has record and MediaStore URI exists -> skip without re-export.
        let skipped = mgr.download_and_wait(req.clone()).await.unwrap();
        assert_eq!(skipped.status, TaskStatus::Skipped);
        assert_eq!(
            skipped.output_path.as_deref(),
            Some("Download/BilibiliDown/MockItem.jpg")
        );
        assert_eq!(skipped.content_uri.as_deref(), Some(uri1.as_str()));
        assert_eq!(
            platform.state.publish_count.load(Ordering::SeqCst),
            1,
            "skip must not export again"
        );

        // 3) Simulate MediaStore file deletion: output_exists now false -> repo record
        //    removed and the file is downloaded/exported again.
        platform
            .state
            .existing_uris
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let redownloaded = mgr.download_and_wait(req).await.unwrap();
        assert_eq!(redownloaded.status, TaskStatus::Completed);
        let uri2 = redownloaded
            .content_uri
            .clone()
            .expect("redownload must keep content_uri");
        assert_ne!(uri2, uri1);
        assert_eq!(platform.state.publish_count.load(Ordering::SeqCst), 2);
        let rec = DownloadRepo::make_record("opusMock", 80, 1);
        assert!(
            mgr.repo.read().await.contains(&rec),
            "repo record must be restored after successful re-download"
        );
        let history_after = mgr.history.read().await.list(None);
        assert_eq!(history_after.len(), 2);
        assert_eq!(history_after[0].content_uri.as_deref(), Some(uri2.as_str()));

        srv_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn sample_persisted_entry(
        cfg: &AppConfig,
        task_id: &str,
        req: &DownloadRequest,
        was_paused: bool,
        downloaded_bytes: u64,
        total_bytes: u64,
        progress: f64,
    ) -> PersistedQueueEntry {
        PersistedQueueEntry {
            task_id: task_id.to_string(),
            request: req.clone(),
            frozen: FrozenRequestParams::from_request(req, cfg),
            title: format!("{} - {}", req.clip.av_title, req.clip.title),
            real_qn: req.qn,
            downloaded_bytes,
            total_bytes,
            progress,
            notice: None,
            was_paused,
            published_main: None,
        }
    }

    async fn wait_persisted_entries_empty(path: &Path) -> Vec<PersistedQueueEntry> {
        for _ in 0..400 {
            if let Ok(entries) = load_persisted_queue(path) {
                if entries.is_empty() {
                    return entries;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!(
            "timeout waiting for persisted queue at '{}' to become empty: {:?}",
            path.display(),
            load_persisted_queue(path)
        );
    }

    #[tokio::test]
    async fn persisted_paused_task_restores_as_paused_and_blocks_duplicate_enqueue() {
        let dir = mk_temp_dir("persist_restore_paused");
        let (_mgr0, cfg_arc) = make_manager(&dir, 2, TestHooks::default()).await;
        let cfg = cfg_arc.read().await.clone();
        let qpath = cfg.queue_file_path();
        let req = sample_req(
            sample_clip("BV1Persist1", 11, "PersistPaused", "http://127.0.0.1:9/x"),
            80,
            DownloadMode::All,
        );
        let entry = sample_persisted_entry(&cfg, "persist-task-1", &req, true, 512, 2048, 0.25);
        let owners_key = entry.frozen.owners_key.clone();
        save_persisted_queue(&qpath, std::slice::from_ref(&entry)).unwrap();

        let (mgr, _) = make_manager(&dir, 2, TestHooks::default()).await;
        assert_eq!(mgr.enable_persistence(qpath.clone()).await.unwrap(), 1);
        let tasks = mgr.list_tasks().await;
        assert_eq!(tasks.len(), 1);
        let t = &tasks[0];
        assert_eq!(t.id, "persist-task-1");
        assert_eq!(t.status, TaskStatus::Paused);
        assert_eq!(t.stage_label, "已暂停（重启后保留）");
        assert_eq!(t.downloaded_bytes, 512);
        assert_eq!(t.total_bytes, 2048);
        assert!((t.progress - 0.25).abs() < f64::EPSILON);
        assert_eq!(t.speed_bytes_per_sec, 0);
        assert!(t.output_path.is_none());
        assert!(t.content_uri.is_none());
        assert!(t.error.is_none());
        {
            let q = mgr.queue.read().await;
            q.assert_invariants();
            let e = q.entries.get("persist-task-1").unwrap();
            assert_eq!(e.phase, TaskPhase::Settled);
            assert!(!e.has_executor);
            assert!(e.workspace.is_none());
            assert_eq!(e.snapshot.status, TaskStatus::Paused);
            assert_eq!(
                q.owners.get(&owners_key).map(String::as_str),
                Some("persist-task-1")
            );
        }

        // A duplicate request in the same save root keeps its own id and fails as conflict.
        let dup = mgr.enqueue(req.clone()).await;
        assert_eq!(dup.status, TaskStatus::Failed);
        assert_eq!(dup.error.as_deref(), Some(DUPLICATE_TASK_MSG));
        mgr.queue.read().await.assert_invariants();

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn persisted_interrupted_task_resumes_to_completion_and_clears_queue_file() {
        let dir = mk_temp_dir("persist_resume_kill");
        let payload = Arc::new(synth_bytes(24_576, 41));
        let (srv, srv_handle) =
            spawn_simple_data_server(payload.clone(), Some("\"persist2\""), 0).await;
        let url = format!("{srv}/v.mp4");

        let platform = Arc::new(MockPlatform::default());
        let (_mgr0, cfg_arc) =
            make_manager_with_platform(&dir, 2, TestHooks::default(), platform.clone()).await;
        let cfg = cfg_arc.read().await.clone();
        let qpath = cfg.queue_file_path();
        let req = sample_req(
            sample_clip("BV1Persist2", 22, "PersistResume", "http://127.0.0.1:1/x"),
            80,
            DownloadMode::All,
        );
        let entry = sample_persisted_entry(&cfg, "persist-task-2", &req, false, 1234, 5678, 0.5);
        save_persisted_queue(&qpath, std::slice::from_ref(&entry)).unwrap();

        let resolved_url = url.clone();
        let hooks = TestHooks {
            resolve_override: Some(Arc::new(move |_c, _q, _f, _m| {
                let u = resolved_url.clone();
                Box::pin(async move {
                    Ok(ResolvedMediaWithMeta::plain(ResolvedMedia::Direct {
                        urls: vec![u],
                        extension: ".mp4".into(),
                        real_qn: 80,
                    }))
                })
            })),
            ..TestHooks::default()
        };
        let (mgr, _) = make_manager_with_platform(&dir, 2, hooks, platform.clone()).await;
        assert_eq!(mgr.enable_persistence(qpath.clone()).await.unwrap(), 1);
        let restored = mgr.list_tasks().await;
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].status, TaskStatus::Paused);
        assert_eq!(restored[0].stage_label, "上次未完成，点击继续");
        assert_eq!(restored[0].downloaded_bytes, 1234);
        assert_eq!(restored[0].total_bytes, 5678);

        assert!(mgr.resume_or_retry_task("persist-task-2").await);
        let done = wait_for_status(&mgr, "persist-task-2", |s| s == TaskStatus::Completed).await;
        assert_eq!(done.status, TaskStatus::Completed);
        let entries = wait_persisted_entries_empty(&qpath).await;
        assert!(entries.is_empty());
        assert!(load_persisted_queue(&qpath).unwrap().is_empty());
        mgr.queue.read().await.assert_invariants();

        srv_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cli_download_and_wait_resumes_interrupted_persisted_task_and_completes() {
        let dir = mk_temp_dir("cli_resume_interrupted");
        let payload = Arc::new(synth_bytes(32_768, 61));
        let (srv, srv_handle) = spawn_simple_data_server(payload, Some("\"cli-resume\""), 0).await;
        let url = format!("{srv}/v.mp4");

        let platform = Arc::new(MockPlatform::default());
        let (_mgr0, cfg_arc) =
            make_manager_with_platform(&dir, 2, TestHooks::default(), platform.clone()).await;
        let cfg = cfg_arc.read().await.clone();
        let qpath = cfg.queue_file_path();
        let req = sample_req(
            sample_clip("BV1CliResume", 61, "CliResume", "http://127.0.0.1:1/x"),
            80,
            DownloadMode::All,
        );
        let entry = sample_persisted_entry(&cfg, "persist-cli-1", &req, false, 4096, 8192, 0.5);
        save_persisted_queue(&qpath, std::slice::from_ref(&entry)).unwrap();

        let resolved_url = url.clone();
        let hooks = TestHooks {
            resolve_override: Some(Arc::new(move |_c, _q, _f, _m| {
                let u = resolved_url.clone();
                Box::pin(async move {
                    Ok(ResolvedMediaWithMeta::plain(ResolvedMedia::Direct {
                        urls: vec![u],
                        extension: ".mp4".into(),
                        real_qn: 80,
                    }))
                })
            })),
            ..TestHooks::default()
        };
        let (mgr, _) = make_manager_with_platform(&dir, 2, hooks, platform.clone()).await;
        assert_eq!(mgr.enable_persistence(qpath.clone()).await.unwrap(), 1);
        assert_eq!(mgr.list_tasks().await[0].status, TaskStatus::Paused);

        let done = mgr.download_and_wait(req.clone()).await.unwrap();
        assert_eq!(
            done.id, "persist-cli-1",
            "CLI retry must resume the same task id"
        );
        assert_eq!(done.status, TaskStatus::Completed);
        assert_eq!(
            mgr.list_tasks().await.len(),
            1,
            "CLI retry must reuse the persisted entry instead of adding a conflict task"
        );
        assert!(wait_persisted_entries_empty(&qpath).await.is_empty());
        assert!(load_persisted_queue(&qpath).unwrap().is_empty());
        mgr.queue.read().await.assert_invariants();

        srv_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cli_download_and_wait_batch_and_shared_config_keeps_unrelated_paused_tasks() {
        let dir = mk_temp_dir("cli_batch_shared");
        let payload = Arc::new(synth_bytes(24_576, 62));
        let (srv, srv_handle) = spawn_simple_data_server(payload, Some("\"cli-batch\""), 0).await;
        let url = format!("{srv}/v.mp4");

        let (_mgr0, cfg_arc) = make_manager(&dir, 2, TestHooks::default()).await;
        let cfg = cfg_arc.read().await.clone();
        let qpath = cfg.queue_file_path();

        let req_a = sample_req(
            sample_clip("BV1BatchA", 101, "BatchA", "http://127.0.0.1:1/a"),
            80,
            DownloadMode::All,
        );
        let req_b = sample_req(
            sample_clip("BV1BatchB", 102, "BatchB", "http://127.0.0.1:1/b"),
            80,
            DownloadMode::All,
        );
        let req_c = sample_req(
            sample_clip("BV1BatchC", 103, "BatchC", "http://127.0.0.1:1/c"),
            80,
            DownloadMode::All,
        );
        let entry_a =
            sample_persisted_entry(&cfg, "persist-batch-a", &req_a, false, 1000, 4000, 0.25);
        let entry_c =
            sample_persisted_entry(&cfg, "persist-batch-c", &req_c, true, 2000, 8000, 0.25);
        let c_owners_key = entry_c.frozen.owners_key.clone();
        save_persisted_queue(&qpath, &[entry_a, entry_c]).unwrap();

        let resolved_url = url.clone();
        let hooks = TestHooks {
            resolve_override: Some(Arc::new(move |_c, _q, _f, _m| {
                let u = resolved_url.clone();
                Box::pin(async move {
                    Ok(ResolvedMediaWithMeta::plain(ResolvedMedia::Direct {
                        urls: vec![u],
                        extension: ".mp4".into(),
                        real_qn: 80,
                    }))
                })
            })),
            ..TestHooks::default()
        };
        let (mgr, _) = make_manager(&dir, 2, hooks).await;
        assert_eq!(mgr.enable_persistence(qpath.clone()).await.unwrap(), 2);

        let (res_a, res_b) = tokio::join!(
            mgr.download_and_wait(req_a.clone()),
            mgr.download_and_wait(req_b.clone())
        );
        let done_a = res_a.expect("interrupted task A must complete");
        let done_b = res_b.expect("new task B must complete");
        assert_eq!(done_a.id, "persist-batch-a");
        assert_eq!(done_a.status, TaskStatus::Completed);
        assert_ne!(done_b.id, "persist-batch-a");
        assert_ne!(done_b.id, "persist-batch-c");
        assert_eq!(done_b.status, TaskStatus::Completed);

        let tasks = mgr.list_tasks().await;
        let task_c = tasks
            .iter()
            .find(|t| t.id == "persist-batch-c")
            .expect("unrelated paused task C must remain in the queue");
        assert_eq!(task_c.status, TaskStatus::Paused);
        assert_eq!(task_c.stage_label, "已暂停（重启后保留）");
        assert_eq!(task_c.downloaded_bytes, 2000);
        assert_eq!(task_c.total_bytes, 8000);
        {
            let q = mgr.queue.read().await;
            q.assert_invariants();
            let e_c = q.entries.get("persist-batch-c").unwrap();
            assert_eq!(e_c.phase, TaskPhase::Settled);
            assert!(!e_c.has_executor);
            assert_eq!(
                e_c.generation, 1,
                "unrelated paused task C must never be resumed or have its generation bumped"
            );
            assert_eq!(q.owners.len(), 1);
            assert_eq!(
                q.owners.get(&c_owners_key).map(String::as_str),
                Some("persist-batch-c")
            );
        }
        let persisted = load_persisted_queue(&qpath).unwrap();
        assert_eq!(
            persisted.len(),
            1,
            "only the unrelated paused task C may remain persisted"
        );
        assert_eq!(persisted[0].task_id, "persist-batch-c");
        assert!(persisted[0].was_paused);
        assert_eq!(persisted[0].progress, 0.25);

        srv_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dropped_enqueue_during_persist_still_cancels_cleanly() {
        let dir = mk_temp_dir("dropped_enqueue_persist");
        let hooks = TestHooks {
            resolve_override: Some(Arc::new(|_c, _q, _f, _m| {
                Box::pin(async move {
                    std::future::pending::<()>().await;
                    unreachable!()
                })
            })),
            ..TestHooks::default()
        };
        let (mgr, cfg_arc) = make_manager(&dir, 2, hooks).await;
        let cfg = cfg_arc.read().await.clone();
        let qpath = cfg.queue_file_path();
        assert_eq!(mgr.enable_persistence(qpath.clone()).await.unwrap(), 0);
        let persistence = mgr
            .persistence
            .read()
            .await
            .clone()
            .expect("persistence must be enabled");
        let io_guard = persistence.io_lock.lock().await;

        let req = sample_req(
            sample_clip("BV1DropEnq", 201, "DropEnq", "http://127.0.0.1:9/x"),
            80,
            DownloadMode::All,
        );
        let mut fut = Box::pin(mgr.enqueue(req));
        let polled = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(fut.as_mut(), cx))
        })
        .await;
        assert!(
            polled.is_pending(),
            "enqueue must be waiting for initial persistence"
        );

        let tasks = mgr.list_tasks().await;
        assert_eq!(tasks.len(), 1);
        let task_id = tasks[0].id.clone();
        drop(fut);
        drop(io_guard);

        let cancelled = tokio::time::timeout(Duration::from_millis(500), mgr.cancel_task(&task_id))
            .await
            .expect("cancel_task must complete within 500ms after dropped enqueue");
        assert!(cancelled);
        let snap = mgr
            .list_tasks()
            .await
            .into_iter()
            .find(|t| t.id == task_id)
            .unwrap();
        assert_eq!(snap.status, TaskStatus::Cancelled);
        {
            let q = mgr.queue.read().await;
            q.assert_invariants();
            assert!(q.owners.is_empty());
            assert!(!q.entries.get(&task_id).unwrap().has_executor);
        }
        assert_eq!(mgr.limiter.active_count(), 0);
        assert!(wait_persisted_entries_empty(&qpath).await.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dropped_resume_during_persist_still_cancels_cleanly() {
        let dir = mk_temp_dir("dropped_resume_persist");
        let (_mgr0, cfg_arc) = make_manager(&dir, 2, TestHooks::default()).await;
        let cfg = cfg_arc.read().await.clone();
        let qpath = cfg.queue_file_path();
        let req = sample_req(
            sample_clip("BV1DropResume", 202, "DropResume", "http://127.0.0.1:9/x"),
            80,
            DownloadMode::All,
        );
        let entry =
            sample_persisted_entry(&cfg, "persist-drop-resume", &req, true, 512, 2048, 0.25);
        save_persisted_queue(&qpath, std::slice::from_ref(&entry)).unwrap();

        let hooks = TestHooks {
            resolve_override: Some(Arc::new(|_c, _q, _f, _m| {
                Box::pin(async move {
                    std::future::pending::<()>().await;
                    unreachable!()
                })
            })),
            ..TestHooks::default()
        };
        let (mgr, _) = make_manager(&dir, 2, hooks).await;
        assert_eq!(mgr.enable_persistence(qpath.clone()).await.unwrap(), 1);

        let persistence = mgr
            .persistence
            .read()
            .await
            .clone()
            .expect("persistence must be enabled");
        let io_guard = persistence.io_lock.lock().await;
        let mut fut = Box::pin(mgr.resume_or_retry_task("persist-drop-resume"));
        let polled = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(fut.as_mut(), cx))
        })
        .await;
        assert!(
            polled.is_pending(),
            "resume must be waiting for initial persistence"
        );
        drop(fut);
        drop(io_guard);

        let cancelled = tokio::time::timeout(
            Duration::from_millis(500),
            mgr.cancel_task("persist-drop-resume"),
        )
        .await
        .expect("cancel_task must complete within 500ms after dropped resume");
        assert!(cancelled);
        let snap = mgr
            .list_tasks()
            .await
            .into_iter()
            .find(|t| t.id == "persist-drop-resume")
            .unwrap();
        assert_eq!(snap.status, TaskStatus::Cancelled);
        {
            let q = mgr.queue.read().await;
            q.assert_invariants();
            assert!(q.owners.is_empty());
            assert!(!q.entries.get("persist-drop-resume").unwrap().has_executor);
        }
        assert_eq!(mgr.limiter.active_count(), 0);
        assert!(wait_persisted_entries_empty(&qpath).await.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn resume_after_crash_during_sidecars_reuses_published_main_without_duplicate_export() {
        let dir = mk_temp_dir("checkpoint_sidecar_reuse");
        let payload = Arc::new(synth_bytes(24_576, 91));
        let (srv, srv_handle) = spawn_simple_data_server(payload.clone(), Some("\"cp6\""), 0).await;
        let url = format!("{srv}/v.mp4");
        let cover_url = format!("{srv}/cover.jpg");
        let qpath = dir.join("queue.json");
        let crash_qpath = dir.join("crash_queue.json");

        let mut state = MockPlatformState::default();
        state.reject_duplicate_main_without_autonumber = true;
        let platform = Arc::new(MockPlatform { state });

        let (hook_hit_tx, hook_hit_rx) = tokio::sync::oneshot::channel::<()>();
        let hook_hit_tx = Arc::new(Mutex::new(Some(hook_hit_tx)));
        let make_resolve = |u: String| -> ResolveOverrideHook {
            Arc::new(move |_c, _q, _f, _m| {
                let u = u.clone();
                Box::pin(async move {
                    Ok(ResolvedMediaWithMeta::plain(ResolvedMedia::Direct {
                        urls: vec![u],
                        extension: ".mp4".into(),
                        real_qn: 80,
                    }))
                })
            })
        };
        let qpath_hook = qpath.clone();
        let crash_hook = crash_qpath.clone();
        let hooks1 = TestHooks {
            resolve_override: Some(make_resolve(url.clone())),
            before_sidecars: Some(Arc::new(move || {
                let qpath = qpath_hook.clone();
                let crash = crash_hook.clone();
                let tx = hook_hit_tx.clone();
                Box::pin(async move {
                    if let Ok(content) = std::fs::read(&qpath) {
                        let _ = std::fs::write(&crash, content);
                    }
                    if let Some(tx) = tx.lock().unwrap_or_else(|e| e.into_inner()).take() {
                        let _ = tx.send(());
                    }
                    panic!("simulated crash during sidecar window");
                })
            })),
            ..TestHooks::default()
        };
        let (mgr1, cfg_arc) = make_manager_with_platform(&dir, 2, hooks1, platform.clone()).await;
        {
            let mut c = cfg_arc.write().await;
            c.auto_number_when_exists = false;
            c.name_format = "CheckpointClip".into();
            c.max_fail_retry = 0;
        }
        assert_eq!(mgr1.enable_persistence(qpath.clone()).await.unwrap(), 0);
        let clip = sample_clip("BV1Checkpoint", 601, "CheckpointClip", &cover_url);
        let mut req = sample_req(clip, 80, DownloadMode::All);
        req.download_cover = true;
        let task = mgr1.enqueue(req.clone()).await;
        tokio::time::timeout(Duration::from_secs(5), hook_hit_rx)
            .await
            .expect("before_sidecars hook must fire")
            .expect("hook sender must signal");
        let _ = wait_for_status(&mgr1, &task.id, |s| s == TaskStatus::Failed).await;

        let crash_entries = load_persisted_queue(&crash_qpath).unwrap();
        assert_eq!(crash_entries.len(), 1);
        assert_eq!(crash_entries[0].task_id, task.id);
        let cp = crash_entries[0]
            .published_main
            .clone()
            .expect("published_main checkpoint must be persisted before sidecars");
        assert_eq!(cp.file_size, payload.len() as u64);
        assert_eq!(cp.real_qn, 80);
        let first_uri = cp
            .content_uri
            .clone()
            .expect("mock main export must carry a content_uri");
        assert_eq!(platform.state.main_publish_count.load(Ordering::SeqCst), 1);
        assert_eq!(
            platform.state.sidecar_publish_count.load(Ordering::SeqCst),
            0
        );

        let restart_qpath = dir.join("queue_restart.json");
        std::fs::copy(&crash_qpath, &restart_qpath).unwrap();
        let hooks2 = TestHooks {
            resolve_override: Some(make_resolve(url.clone())),
            ..TestHooks::default()
        };
        let mgr2 = DownloadManager::new_with_platform(
            mgr1.client.clone(),
            cfg_arc.clone(),
            mgr1.repo.clone(),
            mgr1.history.clone(),
            2,
            platform.clone(),
        )
        .with_test_hooks(hooks2);
        assert_eq!(
            mgr2.enable_persistence(restart_qpath.clone())
                .await
                .unwrap(),
            1
        );
        {
            let q = mgr2.queue.read().await;
            let restored = q.entries.get(&task.id).expect("checkpoint task restored");
            assert_eq!(restored.snapshot.status, TaskStatus::Paused);
            assert!(restored.published_main.is_some());
        }

        let done = mgr2.download_and_wait(req.clone()).await.unwrap();
        assert_eq!(done.id, task.id);
        assert_eq!(done.status, TaskStatus::Completed);
        assert_eq!(done.content_uri.as_deref(), Some(first_uri.as_str()));
        assert_eq!(
            platform.state.main_publish_count.load(Ordering::SeqCst),
            1,
            "resume must NOT export the already-published main output a second time"
        );
        assert_eq!(
            platform.state.sidecar_publish_count.load(Ordering::SeqCst),
            1
        );
        assert_eq!(platform.state.publish_count.load(Ordering::SeqCst), 2);

        let history = mgr2.history.read().await.list(None);
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].output_path, cp.output_path);
        assert_eq!(history[0].content_uri.as_deref(), Some(first_uri.as_str()));
        assert_eq!(history[0].mode, Some(DownloadMode::All));

        assert!(wait_persisted_entries_empty(&restart_qpath)
            .await
            .is_empty());
        assert!(load_persisted_queue(&restart_qpath).unwrap().is_empty());
        mgr2.queue.read().await.assert_invariants();

        srv_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn resume_after_crash_during_sidecars_redownloads_if_exported_file_was_deleted() {
        let dir = mk_temp_dir("checkpoint_sidecar_deleted");
        let payload = Arc::new(synth_bytes(24_576, 92));
        let (srv, srv_handle) =
            spawn_simple_data_server(payload.clone(), Some("\"cp6d\""), 0).await;
        let url = format!("{srv}/v.mp4");
        let cover_url = format!("{srv}/cover.jpg");
        let qpath = dir.join("queue.json");
        let crash_qpath = dir.join("crash_queue.json");

        let mut state = MockPlatformState::default();
        state.reject_duplicate_main_without_autonumber = true;
        let platform = Arc::new(MockPlatform { state });

        let (hook_hit_tx, hook_hit_rx) = tokio::sync::oneshot::channel::<()>();
        let hook_hit_tx = Arc::new(Mutex::new(Some(hook_hit_tx)));
        let make_resolve = |u: String| -> ResolveOverrideHook {
            Arc::new(move |_c, _q, _f, _m| {
                let u = u.clone();
                Box::pin(async move {
                    Ok(ResolvedMediaWithMeta::plain(ResolvedMedia::Direct {
                        urls: vec![u],
                        extension: ".mp4".into(),
                        real_qn: 80,
                    }))
                })
            })
        };
        let qpath_hook = qpath.clone();
        let crash_hook = crash_qpath.clone();
        let hooks1 = TestHooks {
            resolve_override: Some(make_resolve(url.clone())),
            before_sidecars: Some(Arc::new(move || {
                let qpath = qpath_hook.clone();
                let crash = crash_hook.clone();
                let tx = hook_hit_tx.clone();
                Box::pin(async move {
                    if let Ok(content) = std::fs::read(&qpath) {
                        let _ = std::fs::write(&crash, content);
                    }
                    if let Some(tx) = tx.lock().unwrap_or_else(|e| e.into_inner()).take() {
                        let _ = tx.send(());
                    }
                    panic!("simulated crash during sidecar window");
                })
            })),
            ..TestHooks::default()
        };
        let (mgr1, cfg_arc) = make_manager_with_platform(&dir, 2, hooks1, platform.clone()).await;
        {
            let mut c = cfg_arc.write().await;
            c.auto_number_when_exists = false;
            c.name_format = "CheckpointClipDeleted".into();
            c.max_fail_retry = 0;
        }
        assert_eq!(mgr1.enable_persistence(qpath.clone()).await.unwrap(), 0);
        let clip = sample_clip("BV1CheckpointDel", 602, "CheckpointClipDeleted", &cover_url);
        let mut req = sample_req(clip, 80, DownloadMode::All);
        req.download_cover = true;
        let task = mgr1.enqueue(req.clone()).await;
        tokio::time::timeout(Duration::from_secs(5), hook_hit_rx)
            .await
            .expect("before_sidecars hook must fire")
            .expect("hook sender must signal");
        let _ = wait_for_status(&mgr1, &task.id, |s| s == TaskStatus::Failed).await;

        let crash_entries = load_persisted_queue(&crash_qpath).unwrap();
        assert_eq!(crash_entries.len(), 1);
        let cp = crash_entries[0]
            .published_main
            .clone()
            .expect("published_main checkpoint must be persisted before sidecars");
        let first_uri = cp
            .content_uri
            .clone()
            .expect("mock main export must carry a content_uri");
        assert_eq!(platform.state.main_publish_count.load(Ordering::SeqCst), 1);

        // Simulate the exported main file/URI being deleted before resume.
        platform
            .state
            .existing_uris
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        platform
            .state
            .published_names
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let restart_qpath = dir.join("queue_restart.json");
        std::fs::copy(&crash_qpath, &restart_qpath).unwrap();

        let hooks2 = TestHooks {
            resolve_override: Some(make_resolve(url.clone())),
            ..TestHooks::default()
        };
        let mgr2 = DownloadManager::new_with_platform(
            mgr1.client.clone(),
            cfg_arc.clone(),
            mgr1.repo.clone(),
            mgr1.history.clone(),
            2,
            platform.clone(),
        )
        .with_test_hooks(hooks2);
        assert_eq!(
            mgr2.enable_persistence(restart_qpath.clone())
                .await
                .unwrap(),
            1
        );
        {
            let q = mgr2.queue.read().await;
            let restored = q.entries.get(&task.id).expect("checkpoint task restored");
            assert!(restored.published_main.is_some());
        }

        let done = mgr2.download_and_wait(req.clone()).await.unwrap();
        assert_eq!(done.id, task.id);
        assert_eq!(done.status, TaskStatus::Completed);
        let second_uri = done
            .content_uri
            .clone()
            .expect("re-download must carry a new content_uri");
        assert_ne!(second_uri, first_uri);
        assert_eq!(
            platform.state.main_publish_count.load(Ordering::SeqCst),
            2,
            "deleted exported main file must trigger a fresh main publish"
        );
        assert_eq!(
            platform.state.sidecar_publish_count.load(Ordering::SeqCst),
            1
        );

        let history = mgr2.history.read().await.list(None);
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].content_uri.as_deref(), Some(second_uri.as_str()));
        assert_eq!(history[0].mode, Some(DownloadMode::All));

        assert!(wait_persisted_entries_empty(&restart_qpath)
            .await
            .is_empty());
        assert!(load_persisted_queue(&restart_qpath).unwrap().is_empty());
        mgr2.queue.read().await.assert_invariants();

        srv_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn restored_paused_cancel_cleans_stale_workspace_and_updates_queue_file() {
        let dir = mk_temp_dir("persist_cancel_cleanup");
        let (_mgr0, cfg_arc) = make_manager(&dir, 2, TestHooks::default()).await;
        let cfg = cfg_arc.read().await.clone();
        let qpath = cfg.queue_file_path();
        let req = sample_req(
            sample_clip("BV1Persist3", 33, "PersistCancel", "http://127.0.0.1:1/x"),
            80,
            DownloadMode::All,
        );
        let entry = sample_persisted_entry(&cfg, "persist-task-3", &req, true, 1024, 4096, 0.25);
        let digest = entry.frozen.request_digest.clone();
        save_persisted_queue(&qpath, std::slice::from_ref(&entry)).unwrap();

        let request_dir = Path::new(&cfg.save_path)
            .join(".bili-work")
            .join("v1")
            .join(&digest);
        let old_ws = request_dir.join(Uuid::new_v4().to_string());
        std::fs::create_dir_all(&old_ws).unwrap();
        std::fs::write(old_ws.join("manifest.json"), b"{\"stale\":true}").unwrap();
        let part = old_ws.join("seg-0000.part");
        std::fs::write(&part, b"STALE-PART").unwrap();

        let (mgr, _) = make_manager(&dir, 2, TestHooks::default()).await;
        assert_eq!(mgr.enable_persistence(qpath.clone()).await.unwrap(), 1);
        {
            let q = mgr.queue.read().await;
            q.assert_invariants();
            let e = q.entries.get("persist-task-3").unwrap();
            assert_eq!(e.snapshot.status, TaskStatus::Paused);
            assert!(e.workspace.is_none());
            assert_eq!(e.phase, TaskPhase::Settled);
        }

        assert!(mgr.cancel_task("persist-task-3").await);
        let snap = mgr
            .list_tasks()
            .await
            .into_iter()
            .find(|t| t.id == "persist-task-3")
            .unwrap();
        assert_eq!(snap.status, TaskStatus::Cancelled);
        assert!(
            !old_ws.exists(),
            "stale workspace directory must be deleted"
        );
        assert!(!part.exists(), "stale part file must be deleted");
        assert!(
            !request_dir.join(".pending_cleanup").exists(),
            "successful cleanup must not leave .pending_cleanup"
        );
        let entries = load_persisted_queue(&qpath).unwrap();
        assert!(
            entries.is_empty(),
            "cancelled restored task must be removed from queue.json: {entries:?}"
        );
        let re = WorkspaceLease::acquire(PathBuf::from(&cfg.save_path), digest, None).await;
        assert!(re.is_ok(), "owner.lock must be released after cancel");
        drop(re);
        mgr.queue.read().await.assert_invariants();

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn corrupt_persisted_queue_is_backed_up_and_starts_clean() {
        let dir = mk_temp_dir("persist_corrupt");
        let (_mgr0, cfg_arc) = make_manager(&dir, 2, TestHooks::default()).await;
        let cfg = cfg_arc.read().await.clone();
        let qpath = cfg.queue_file_path();
        let corrupt = b"{ invalid json truncated".to_vec();
        std::fs::write(&qpath, &corrupt).unwrap();

        let (mgr, _) = make_manager(&dir, 2, TestHooks::default()).await;
        let restored = mgr.enable_persistence(qpath.clone()).await.unwrap();
        assert_eq!(restored, 0);
        assert!(mgr.list_tasks().await.is_empty());
        mgr.queue.read().await.assert_invariants();

        let backups: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("queue.json.corrupt.")
            })
            .collect();
        assert_eq!(
            backups.len(),
            1,
            "expected exactly one corrupt queue backup"
        );
        assert_eq!(std::fs::read(backups[0].path()).unwrap(), corrupt);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn legacy_history_without_mode_is_not_treated_as_complete_video() {
        let dir = mk_temp_dir("dedup_legacy_mode");
        let platform = Arc::new(MockPlatform::default());
        let (mgr, cfg_arc) =
            make_manager_with_platform(&dir, 2, TestHooks::default(), platform.clone()).await;
        let cfg = cfg_arc.read().await.clone();
        let clip = sample_clip(
            "BV1LegacyMode",
            321,
            "LegacyMovie",
            "http://127.0.0.1:9/x.jpg",
        );
        let legacy_mp4 = dir.join("downloads").join("LegacyMovie.mp4");
        std::fs::write(&legacy_mp4, b"legacy-silent-or-complete").unwrap();
        mgr.history
            .read()
            .await
            .record(
                &clip.av_id,
                clip.cid,
                clip.page,
                &clip.av_title,
                &clip.title,
                &clip.up_name,
                80,
                legacy_mp4.to_str().unwrap(),
                27,
            )
            .unwrap();
        assert_eq!(
            mgr.history.read().await.list(None)[0].mode,
            None,
            "legacy record() must leave mode as None"
        );

        assert_eq!(
            mgr.find_existing_downloaded_file(&clip, 80, DownloadMode::All, &cfg)
                .await,
            None,
            "legacy history without mode must not be skipped for All"
        );
        assert_eq!(
            mgr.find_existing_downloaded_file(&clip, 80, DownloadMode::VideoOnly, &cfg)
                .await,
            None,
            "legacy history without mode must not be skipped for VideoOnly"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn history_dedup_tracks_mode_bidirectionally_and_rejects_cid_mismatch() {
        let dir = mk_temp_dir("dedup_mode_aware");
        let platform = Arc::new(MockPlatform::default());
        let (mgr, cfg_arc) =
            make_manager_with_platform(&dir, 2, TestHooks::default(), platform.clone()).await;
        let cfg = cfg_arc.read().await.clone();
        let clip = sample_clip("BV1ModeDedup", 432, "ModeDedup", "http://127.0.0.1:9/x.jpg");

        let video_uri = "content://media/external/downloads/mode-video-only";
        let add_uri = |uri: &str| {
            platform
                .state
                .existing_uris
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(uri.to_string());
        };
        let clear_uris = || {
            platform
                .state
                .existing_uris
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        };

        mgr.history
            .read()
            .await
            .record_full(
                &clip.av_id,
                clip.cid,
                clip.page,
                &clip.av_title,
                &clip.title,
                &clip.up_name,
                80,
                "Download/BilibiliDown/ModeVideo.mp4",
                11,
                Some(video_uri.to_string()),
                Some(DownloadMode::VideoOnly),
            )
            .unwrap();
        add_uri(video_uri);

        assert_eq!(
            mgr.find_existing_downloaded_file(&clip, 80, DownloadMode::All, &cfg)
                .await,
            None,
            "VideoOnly file must not satisfy an All request"
        );
        assert_eq!(
            mgr.find_existing_downloaded_file(&clip, 80, DownloadMode::VideoOnly, &cfg)
                .await,
            Some((
                "Download/BilibiliDown/ModeVideo.mp4".to_string(),
                Some(video_uri.to_string())
            )),
            "VideoOnly request must hit the existing VideoOnly file"
        );

        let all_uri = "content://media/external/downloads/mode-all";
        mgr.history
            .read()
            .await
            .record_full(
                &clip.av_id,
                clip.cid,
                clip.page,
                &clip.av_title,
                &clip.title,
                &clip.up_name,
                80,
                "Download/BilibiliDown/ModeAll.mp4",
                22,
                Some(all_uri.to_string()),
                Some(DownloadMode::All),
            )
            .unwrap();
        add_uri(all_uri);

        assert_eq!(
            mgr.find_existing_downloaded_file(&clip, 80, DownloadMode::VideoOnly, &cfg)
                .await,
            Some((
                "Download/BilibiliDown/ModeVideo.mp4".to_string(),
                Some(video_uri.to_string())
            )),
            "VideoOnly file must be hit even when a newer All entry also exists"
        );
        assert_eq!(
            mgr.find_existing_downloaded_file(&clip, 80, DownloadMode::All, &cfg)
                .await,
            Some((
                "Download/BilibiliDown/ModeAll.mp4".to_string(),
                Some(all_uri.to_string())
            )),
            "All request must hit the existing All file, not the silent VideoOnly file"
        );

        // Simulate deletion of the MediaStore files: same-mode lookups must allow re-download.
        clear_uris();
        assert_eq!(
            mgr.find_existing_downloaded_file(&clip, 80, DownloadMode::All, &cfg)
                .await,
            None,
            "deleted All output must allow re-download"
        );
        assert_eq!(
            mgr.find_existing_downloaded_file(&clip, 80, DownloadMode::VideoOnly, &cfg)
                .await,
            None,
            "deleted VideoOnly output must allow re-download"
        );

        // Restore live files, then verify a different cid with the same av_id/page never matches.
        add_uri(video_uri);
        add_uri(all_uri);
        let same_av_other_cid =
            sample_clip("BV1ModeDedup", 999, "ModeDedup", "http://127.0.0.1:9/x.jpg");
        assert_eq!(
            mgr.find_existing_downloaded_file(&same_av_other_cid, 80, DownloadMode::All, &cfg)
                .await,
            None,
            "entry with a different cid must not be skipped"
        );
        assert_eq!(
            mgr.find_existing_downloaded_file(
                &same_av_other_cid,
                80,
                DownloadMode::VideoOnly,
                &cfg
            )
            .await,
            None,
            "entry with a different cid must not be skipped for VideoOnly"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn collect_workspace_files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut out = BTreeMap::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    // `owner.lock` may be exclusively OS-locked while a task is active;
                    // record it with whatever bytes are readable (often none) so existence
                    // checks and before/after snapshots still cover the lock file.
                    let bytes = std::fs::read(&path).unwrap_or_default();
                    out.insert(path, bytes);
                }
            }
        }
        out
    }

    fn has_workspace_file(
        files: &BTreeMap<PathBuf, Vec<u8>>,
        pred: impl Fn(&Path) -> bool,
    ) -> bool {
        files.keys().any(|p| pred(p.as_path()))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cache_cleanup_blocks_concurrent_enqueue_until_done_preserving_lock_and_segments() {
        let dir = mk_temp_dir("cache_cleanup_enqueue");
        let payload = Arc::new(synth_bytes(32_768, 121));
        let (srv, srv_handle) =
            spawn_simple_data_server(payload.clone(), Some("\"cache-a\""), 0).await;
        let url = format!("{srv}/v.mp4");

        let (entered_assembly_tx, mut entered_assembly_rx) = watch::channel(false);
        let (release_assembly_tx, release_assembly_rx) = watch::channel(false);
        let hooks = TestHooks {
            resolve_override: Some(Arc::new(move |_c, _q, _f, _m| {
                let u = url.clone();
                Box::pin(async move {
                    Ok(ResolvedMediaWithMeta::plain(ResolvedMedia::Direct {
                        urls: vec![u],
                        extension: ".mp4".into(),
                        real_qn: 80,
                    }))
                })
            })),
            during_assembly: Some(Arc::new(move || {
                let etx = entered_assembly_tx.clone();
                let mut rrx = release_assembly_rx.clone();
                Box::pin(async move {
                    let _ = etx.send(true);
                    let _ = rrx.wait_for(|&v| v).await;
                })
            })),
            ..TestHooks::default()
        };
        let (mgr, cfg_arc) = make_manager(&dir, 2, hooks).await;
        {
            let mut c = cfg_arc.write().await;
            c.multi_thread_count = 2;
            c.multi_thread_min_file_size_mb = 0;
        }
        let save_root = {
            let c = cfg_arc.read().await;
            PathBuf::from(&c.save_path)
        };

        let orphan = save_root.join(".bili-work").join("orphan.part");
        std::fs::create_dir_all(orphan.parent().unwrap()).unwrap();
        std::fs::write(&orphan, b"OLD-ORPHAN-DATA").unwrap();

        let (cleanup_entered_tx, cleanup_entered_rx) = tokio::sync::oneshot::channel::<()>();
        let (cleanup_unblock_tx, cleanup_unblock_rx) = tokio::sync::oneshot::channel::<()>();
        let mgr_clean = mgr.clone();
        let save_root_clean = save_root.clone();
        let cleanup_task = tokio::spawn(async move {
            mgr_clean
                .run_exclusive_save_root_cleanup(&save_root_clean, move |root| {
                    let _ = cleanup_entered_tx.send(());
                    let _ = cleanup_unblock_rx.blocking_recv();
                    let _ = std::fs::remove_dir_all(root.join(".bili-work"));
                    "cleaned"
                })
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), cleanup_entered_rx)
            .await
            .expect("cleanup must enter clean_fn")
            .expect("cleanup signal must arrive");

        let mgr_enq = mgr.clone();
        let req = sample_req(
            sample_clip(
                "BV1CacheA",
                101,
                "CacheCleanupEnqueue",
                "http://127.0.0.1:1/x",
            ),
            80,
            DownloadMode::All,
        );
        let enq_task = tokio::spawn(async move { mgr_enq.enqueue(req).await });

        // Enqueue must be blocked on the exclusive root lock before touching QueueState.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !enq_task.is_finished(),
            "enqueue must wait for cache cleanup to release the root lock"
        );
        assert!(
            mgr.list_tasks().await.is_empty(),
            "enqueue must not enter QueueState while cleanup holds the root lock"
        );
        assert!(orphan.exists(), "cleanup is still blocked inside clean_fn");

        let _ = cleanup_unblock_tx.send(());
        let cleanup_res = tokio::time::timeout(Duration::from_secs(5), cleanup_task)
            .await
            .expect("cleanup must finish")
            .expect("cleanup task must not panic")
            .expect("cleanup must succeed");
        assert_eq!(cleanup_res, "cleaned");
        assert!(!orphan.exists(), "cleanup must delete the old .bili-work");

        let task = tokio::time::timeout(Duration::from_secs(5), enq_task)
            .await
            .expect("enqueue must proceed after cleanup releases the lock")
            .expect("enqueue task must not panic");

        tokio::time::timeout(Duration::from_secs(5), entered_assembly_rx.wait_for(|&v| v))
            .await
            .expect("download must reach assembly")
            .expect("watch sender alive");
        let work_files = collect_workspace_files(&save_root.join(".bili-work"));
        assert!(
            has_workspace_file(&work_files, |p| {
                p.file_name().and_then(|n| n.to_str()) == Some("owner.lock")
            }),
            "active task must hold owner.lock under .bili-work: {:?}",
            work_files.keys().collect::<Vec<_>>()
        );
        assert!(
            has_workspace_file(&work_files, |p| {
                p.extension().is_some_and(|e| e == "part")
            }),
            "active task must create segment .part files under .bili-work: {:?}",
            work_files.keys().collect::<Vec<_>>()
        );
        assert!(
            !orphan.exists(),
            "old orphan file must stay deleted while new task is active"
        );

        let _ = release_assembly_tx.send(true);
        let done = wait_for_status(&mgr, &task.id, |s| s == TaskStatus::Completed).await;
        let out_path = done.output_path.expect("completed output path");
        assert_eq!(
            std::fs::read(&out_path).unwrap().as_slice(),
            payload.as_slice()
        );
        mgr.queue.read().await.assert_invariants();

        srv_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cache_cleanup_rejects_when_active_or_paused_task_exists_and_preserves_workspace() {
        let dir = mk_temp_dir("cache_cleanup_reject_paused");
        let payload = Arc::new(synth_bytes(65_536, 122));
        let (srv, srv_handle) =
            spawn_simple_data_server(payload.clone(), Some("\"cache-b\""), 5).await;
        let url = format!("{srv}/v.mp4");
        let hooks = TestHooks {
            resolve_override: Some(Arc::new(move |_c, _q, _f, _m| {
                let u = url.clone();
                Box::pin(async move {
                    Ok(ResolvedMediaWithMeta::plain(ResolvedMedia::Direct {
                        urls: vec![u],
                        extension: ".mp4".into(),
                        real_qn: 80,
                    }))
                })
            })),
            ..TestHooks::default()
        };
        let (mgr, cfg_arc) = make_manager(&dir, 2, hooks).await;
        {
            let mut c = cfg_arc.write().await;
            c.multi_thread_count = 2;
            c.multi_thread_min_file_size_mb = 0;
        }
        let save_root = {
            let c = cfg_arc.read().await;
            PathBuf::from(&c.save_path)
        };

        let task = mgr
            .enqueue(sample_req(
                sample_clip(
                    "BV1CacheB",
                    102,
                    "CacheCleanupPaused",
                    "http://127.0.0.1:1/x",
                ),
                80,
                DownloadMode::All,
            ))
            .await;

        let work_root = save_root.join(".bili-work");
        let mut saw_part = false;
        for _ in 0..400 {
            let files = collect_workspace_files(&work_root);
            if has_workspace_file(&files, |p| p.extension().is_some_and(|e| e == "part")) {
                saw_part = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(saw_part, "expected an active .part segment before pause");
        assert!(mgr.pause_task(&task.id).await, "pause must succeed");
        let paused = wait_for_status(&mgr, &task.id, |s| s == TaskStatus::Paused).await;
        assert_eq!(paused.status, TaskStatus::Paused);

        let before = collect_workspace_files(&work_root);
        assert!(
            has_workspace_file(&before, |p| {
                p.file_name().and_then(|n| n.to_str()) == Some("owner.lock")
            }),
            "paused workspace must keep owner.lock"
        );
        assert!(
            has_workspace_file(&before, |p| {
                p.file_name().and_then(|n| n.to_str()) == Some("manifest.json")
            }),
            "paused workspace must keep manifest.json"
        );
        assert!(
            has_workspace_file(&before, |p| { p.extension().is_some_and(|e| e == "part") }),
            "paused workspace must keep .part segments"
        );

        let clean_called = Arc::new(AtomicBool::new(false));
        let clean_called_flag = clean_called.clone();
        let res = mgr
            .run_exclusive_save_root_cleanup(&save_root, move |_root| {
                clean_called_flag.store(true, Ordering::SeqCst);
                true
            })
            .await;
        assert!(res.is_err(), "cleanup must reject paused task");
        let err = res.unwrap_err().to_string();
        assert!(
            err.contains("当前有进行中或已暂停的下载任务"),
            "unexpected error: {err}"
        );
        assert!(
            !clean_called.load(Ordering::SeqCst),
            "clean_fn must never execute when rejected"
        );
        let after = collect_workspace_files(&work_root);
        assert_eq!(
            after, before,
            "rejected cleanup must preserve owner.lock, manifest and segment files"
        );

        assert!(mgr.resume_or_retry_task(&task.id).await);
        let done = wait_for_status(&mgr, &task.id, |s| s == TaskStatus::Completed).await;
        let out_path = done.output_path.expect("completed output path");
        assert_eq!(
            std::fs::read(&out_path).unwrap().as_slice(),
            payload.as_slice()
        );
        mgr.queue.read().await.assert_invariants();

        srv_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cache_cleanup_blocks_concurrent_resume_until_done_preserving_workspace() {
        let dir = mk_temp_dir("cache_cleanup_resume");
        let payload = Arc::new(synth_bytes(32_768, 123));
        let (srv, srv_handle) =
            spawn_simple_data_server(payload.clone(), Some("\"cache-c\""), 0).await;
        let url = format!("{srv}/v.mp4");

        let (entered_assembly_tx, mut entered_assembly_rx) = watch::channel(false);
        let (release_assembly_tx, release_assembly_rx) = watch::channel(false);
        let hooks = TestHooks {
            resolve_override: Some(Arc::new(move |_c, _q, _f, _m| {
                let u = url.clone();
                Box::pin(async move {
                    Ok(ResolvedMediaWithMeta::plain(ResolvedMedia::Direct {
                        urls: vec![u],
                        extension: ".mp4".into(),
                        real_qn: 80,
                    }))
                })
            })),
            during_assembly: Some(Arc::new(move || {
                let etx = entered_assembly_tx.clone();
                let mut rrx = release_assembly_rx.clone();
                Box::pin(async move {
                    let _ = etx.send(true);
                    let _ = rrx.wait_for(|&v| v).await;
                })
            })),
            ..TestHooks::default()
        };
        let (mgr, cfg_arc) = make_manager(&dir, 2, hooks).await;
        {
            let mut c = cfg_arc.write().await;
            c.multi_thread_count = 2;
            c.multi_thread_min_file_size_mb = 0;
        }
        let base_cfg = cfg_arc.read().await.clone();
        let save_root = PathBuf::from(&base_cfg.save_path);

        let req = sample_req(
            sample_clip(
                "BV1CacheC",
                103,
                "CacheCleanupResume",
                "http://127.0.0.1:1/x",
            ),
            80,
            DownloadMode::All,
        );
        let frozen = FrozenRequestParams::from_request(&req, &base_cfg);
        let task_id = "cache-cleanup-resume-task".to_string();
        let failed_snap = DownloadTaskSnapshot {
            id: task_id.clone(),
            av_id: "BV1CacheC".into(),
            cid: 103,
            page: 1,
            title: "CacheCleanupResume".into(),
            requested_qn: 80,
            real_qn: 80,
            mode: DownloadMode::All,
            status: TaskStatus::Failed,
            stage_label: "下载失败".into(),
            downloaded_bytes: 0,
            total_bytes: 0,
            speed_bytes_per_sec: 0,
            progress: 0.0,
            output_path: None,
            content_uri: None,
            notice: None,
            error: Some("simulated previous failure".into()),
        };
        let entry = TaskEntry {
            snapshot: failed_snap.clone(),
            request: req,
            frozen,
            generation: 1,
            phase: TaskPhase::Settled,
            control: ActiveControl::new_settled(failed_snap),
            workspace: None,
            owner_key: None,
            has_executor: false,
            published_main: None,
        };
        {
            let mut q = mgr.queue.write().await;
            q.order.push(task_id.clone());
            q.entries.insert(task_id.clone(), entry);
            q.assert_invariants();
        }

        // Stale Failed workspace from the previous attempt.
        let stale_ws = save_root
            .join(".bili-work")
            .join("v1")
            .join("stale_req")
            .join("stale_ws");
        std::fs::create_dir_all(&stale_ws).unwrap();
        std::fs::write(
            save_root
                .join(".bili-work")
                .join("v1")
                .join("stale_req")
                .join("owner.lock"),
            b"",
        )
        .unwrap();
        std::fs::write(stale_ws.join("manifest.json"), b"{}").unwrap();
        std::fs::write(stale_ws.join("seg-0000.part"), b"STALE-SEGMENT").unwrap();

        let (cleanup_entered_tx, cleanup_entered_rx) = tokio::sync::oneshot::channel::<()>();
        let (cleanup_unblock_tx, cleanup_unblock_rx) = tokio::sync::oneshot::channel::<()>();
        let mgr_clean = mgr.clone();
        let save_root_clean = save_root.clone();
        let cleanup_task = tokio::spawn(async move {
            mgr_clean
                .run_exclusive_save_root_cleanup(&save_root_clean, move |root| {
                    let _ = cleanup_entered_tx.send(());
                    let _ = cleanup_unblock_rx.blocking_recv();
                    let _ = std::fs::remove_dir_all(root.join(".bili-work"));
                    !root.join(".bili-work").exists()
                })
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), cleanup_entered_rx)
            .await
            .expect("cleanup must enter clean_fn")
            .expect("cleanup signal must arrive");

        let mgr_resume = mgr.clone();
        let resume_task_id = task_id.clone();
        let resume_task =
            tokio::spawn(async move { mgr_resume.resume_or_retry_task(&resume_task_id).await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !resume_task.is_finished(),
            "resume must wait for cache cleanup to release the exclusive lock"
        );
        {
            let tasks = mgr.list_tasks().await;
            assert_eq!(tasks.len(), 1);
            assert_eq!(
                tasks[0].status,
                TaskStatus::Failed,
                "resume must not transition the task before cleanup releases the lock"
            );
            let q = mgr.queue.read().await;
            let e = q.entries.get(&task_id).expect("entry exists");
            assert_eq!(e.phase, TaskPhase::Settled);
        }

        let _ = cleanup_unblock_tx.send(());
        let cleanup_res = tokio::time::timeout(Duration::from_secs(5), cleanup_task)
            .await
            .expect("cleanup must finish")
            .expect("cleanup task must not panic")
            .expect("cleanup must succeed");
        assert!(cleanup_res, "stale cached workspace must be removed");

        let resumed = tokio::time::timeout(Duration::from_secs(5), resume_task)
            .await
            .expect("resume must proceed after cleanup releases the lock")
            .expect("resume task must not panic");
        assert!(resumed, "resume_or_retry_task must succeed");

        tokio::time::timeout(Duration::from_secs(5), entered_assembly_rx.wait_for(|&v| v))
            .await
            .expect("retried download must reach assembly")
            .expect("watch sender alive");
        let work_files = collect_workspace_files(&save_root.join(".bili-work"));
        assert!(
            has_workspace_file(&work_files, |p| {
                p.file_name().and_then(|n| n.to_str()) == Some("owner.lock")
            }),
            "retried task must hold owner.lock under .bili-work: {:?}",
            work_files.keys().collect::<Vec<_>>()
        );
        assert!(
            has_workspace_file(&work_files, |p| {
                p.extension().is_some_and(|e| e == "part")
            }),
            "retried task must create segment .part files under .bili-work: {:?}",
            work_files.keys().collect::<Vec<_>>()
        );

        let _ = release_assembly_tx.send(true);
        let done = wait_for_status(&mgr, &task_id, |s| s == TaskStatus::Completed).await;
        let out_path = done.output_path.expect("completed output path");
        assert_eq!(
            std::fs::read(&out_path).unwrap().as_slice(),
            payload.as_slice()
        );
        mgr.queue.read().await.assert_invariants();

        srv_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cache_cleanup_caller_dropped_keeps_root_lock_until_blocking_thread_exits() {
        let dir = mk_temp_dir("cache_cleanup_caller_dropped");
        let hooks = TestHooks {
            resolve_override: Some(Arc::new(|_c, _q, _f, _m| {
                Box::pin(async move {
                    std::future::pending::<()>().await;
                    unreachable!()
                })
            })),
            ..TestHooks::default()
        };
        let (mgr, cfg_arc) = make_manager(&dir, 2, hooks).await;
        let save_root = {
            let c = cfg_arc.read().await;
            PathBuf::from(&c.save_path)
        };
        let lock = mgr.save_root_lock(&save_root);

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let mgr_clean = mgr.clone();
        let save_root_clean = save_root.clone();
        let worker = tokio::spawn(async move {
            mgr_clean
                .run_exclusive_save_root_cleanup(&save_root_clean, move |_root| {
                    let _ = entered_tx.send(());
                    let _ = stop_rx.blocking_recv();
                    let _ = done_tx.send(());
                })
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), entered_rx)
            .await
            .expect("cleanup must enter clean_fn")
            .expect("entered signal must arrive");

        worker.abort();
        let _ = worker.await;
        assert!(
            lock.try_read().is_err(),
            "root lock must remain held on the blocking thread after caller future abort"
        );

        let mgr_enq = mgr.clone();
        let req = sample_req(
            sample_clip(
                "BV1CleanupAbort",
                301,
                "CleanupAbort",
                "http://127.0.0.1:1/x",
            ),
            80,
            DownloadMode::All,
        );
        let mut enq_task = tokio::spawn(async move { mgr_enq.enqueue(req).await });
        let blocked = tokio::time::timeout(Duration::from_millis(150), &mut enq_task).await;
        assert!(
            blocked.is_err(),
            "concurrent enqueue must stay blocked while clean_fn is still running"
        );
        assert!(
            mgr.list_tasks().await.is_empty(),
            "enqueue must not register a task while cleanup still owns the root lock"
        );

        let _ = stop_tx.send(());
        tokio::time::timeout(Duration::from_secs(5), done_rx)
            .await
            .expect("clean_fn must finish")
            .expect("done signal must arrive");
        let task = tokio::time::timeout(Duration::from_secs(5), enq_task)
            .await
            .expect("enqueue must complete after blocking cleanup exits")
            .expect("enqueue task must not panic");
        assert_ne!(
            task.status,
            TaskStatus::Failed,
            "enqueue after cleanup must not settle as conflict"
        );
        assert!(lock.try_read().is_ok(), "root lock must be released");
        assert!(mgr.cancel_task(&task.id).await);
        mgr.queue.read().await.assert_invariants();

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn enqueue_or_resume_paused_resumes_interrupted_batch_with_format_none_and_isolates_others(
    ) {
        let dir = mk_temp_dir("enqueue_or_resume_batch");
        let payload = Arc::new(synth_bytes(16_384, 77));
        let (srv, srv_handle) =
            spawn_simple_data_server(payload.clone(), Some("\"resume-batch\""), 0).await;
        let url = format!("{srv}/v.mp4");

        let platform = Arc::new(MockPlatform::default());
        let (_mgr0, cfg_arc) =
            make_manager_with_platform(&dir, 2, TestHooks::default(), platform.clone()).await;
        let cfg = cfg_arc.read().await.clone();
        let qpath = cfg.queue_file_path();
        let mut req = sample_req(
            sample_clip("BV1ResumeBatch", 21, "ResumeBatch", "http://127.0.0.1:1/x"),
            80,
            DownloadMode::All,
        );
        req.format = None;
        let mut req_other = sample_req(
            sample_clip("BV1ResumeOther", 22, "ResumeOther", "http://127.0.0.1:1/y"),
            80,
            DownloadMode::All,
        );
        req_other.format = None;
        let entry_a =
            sample_persisted_entry(&cfg, "interrupted-batch", &req, false, 1024, 4096, 0.25);
        let entry_c =
            sample_persisted_entry(&cfg, "unrelated-paused", &req_other, true, 2048, 8192, 0.25);
        let c_owners_key = entry_c.frozen.owners_key.clone();
        save_persisted_queue(&qpath, &[entry_a, entry_c]).unwrap();

        let (gate_tx, gate_rx) = watch::channel(false);
        let resolved_url = url.clone();
        let hooks = TestHooks {
            resolve_override: Some(Arc::new(move |_c, _q, _f, _m| {
                let u = resolved_url.clone();
                let mut gate = gate_rx.clone();
                Box::pin(async move {
                    let _ = gate.wait_for(|&v| v).await;
                    Ok(ResolvedMediaWithMeta::plain(ResolvedMedia::Direct {
                        urls: vec![u],
                        extension: ".mp4".into(),
                        real_qn: 80,
                    }))
                })
            })),
            ..TestHooks::default()
        };
        let (mgr, _) = make_manager(&dir, 2, hooks).await;
        assert_eq!(mgr.enable_persistence(qpath.clone()).await.unwrap(), 2);

        let snap = mgr.enqueue_or_resume_paused(req.clone()).await;
        assert_ne!(snap.status, TaskStatus::Failed);
        assert_eq!(snap.id, "interrupted-batch");
        assert_eq!(snap.status, TaskStatus::Queued);
        assert_eq!(snap.stage_label, "等待继续下载");

        // GUI enqueue must still reject duplicates of the resumed active entry and of paused tasks.
        let dup_active = mgr.enqueue(req.clone()).await;
        assert_eq!(dup_active.status, TaskStatus::Failed);
        assert_eq!(dup_active.error.as_deref(), Some(DUPLICATE_TASK_MSG));
        let dup_paused = mgr.enqueue(req_other.clone()).await;
        assert_eq!(dup_paused.status, TaskStatus::Failed);
        assert_eq!(dup_paused.error.as_deref(), Some(DUPLICATE_TASK_MSG));

        let _ = gate_tx.send(true);
        let done = wait_for_status(&mgr, "interrupted-batch", |s| s == TaskStatus::Completed).await;
        assert_eq!(done.id, "interrupted-batch");
        assert_eq!(done.status, TaskStatus::Completed);

        let tasks = mgr.list_tasks().await;
        let task_c = tasks
            .iter()
            .find(|t| t.id == "unrelated-paused")
            .expect("unrelated paused task must remain in queue");
        assert_eq!(task_c.status, TaskStatus::Paused);
        assert_eq!(task_c.stage_label, "已暂停（重启后保留）");
        {
            let q = mgr.queue.read().await;
            q.assert_invariants();
            let e_c = q.entries.get("unrelated-paused").unwrap();
            assert_eq!(e_c.phase, TaskPhase::Settled);
            assert!(!e_c.has_executor);
            assert_eq!(e_c.generation, 1);
            assert_eq!(
                q.owners.get(&c_owners_key).map(String::as_str),
                Some("unrelated-paused")
            );
        }
        let mut persisted = Vec::new();
        for _ in 0..400 {
            if let Ok(entries) = load_persisted_queue(&qpath) {
                if entries.len() == 1 {
                    persisted = entries;
                    break;
                }
                persisted = entries;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(persisted.len(), 1);
        assert_eq!(persisted[0].task_id, "unrelated-paused");
        assert!(persisted[0].was_paused);
        assert_eq!(persisted[0].progress, 0.25);

        srv_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn direct_resolve_for(url: String) -> ResolveOverrideHook {
        Arc::new(move |_c, _q, _f, _m| {
            let u = url.clone();
            Box::pin(async move {
                Ok(ResolvedMediaWithMeta::plain(ResolvedMedia::Direct {
                    urls: vec![u],
                    extension: ".mp4".into(),
                    real_qn: 80,
                }))
            })
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_phase_export_crash_before_finalize_completes_without_duplicate() {
        let dir = mk_temp_dir("two_phase_before_finalize");
        let payload = Arc::new(synth_bytes(24_576, 131));
        let (srv, srv_handle) =
            spawn_simple_data_server(payload.clone(), Some("\"2p-before\""), 0).await;
        let url = format!("{srv}/v.mp4");
        let cover_url = format!("{srv}/cover.jpg");
        let qpath = dir.join("queue.json");
        let crash_qpath = dir.join("crash_queue.json");

        let mut state = MockPlatformState::default();
        state.two_phase_enabled = true;
        state.reject_duplicate_main_without_autonumber = true;
        let platform = Arc::new(MockPlatform { state });

        let (hook_hit_tx, hook_hit_rx) = tokio::sync::oneshot::channel::<()>();
        let hook_hit_tx = Arc::new(Mutex::new(Some(hook_hit_tx)));
        let qpath_hook = qpath.clone();
        let crash_hook = crash_qpath.clone();
        let hooks1 = TestHooks {
            resolve_override: Some(direct_resolve_for(url.clone())),
            before_finalize_publish: Some(Arc::new(move || {
                let qpath = qpath_hook.clone();
                let crash = crash_hook.clone();
                let tx = hook_hit_tx.clone();
                Box::pin(async move {
                    if let Ok(content) = std::fs::read(&qpath) {
                        let _ = std::fs::write(&crash, content);
                    }
                    if let Some(tx) = tx.lock().unwrap_or_else(|e| e.into_inner()).take() {
                        let _ = tx.send(());
                    }
                    panic!("simulated crash after pending checkpoint persist before finalize");
                })
            })),
            ..TestHooks::default()
        };
        let (mgr1, cfg_arc) = make_manager_with_platform(&dir, 2, hooks1, platform.clone()).await;
        {
            let mut c = cfg_arc.write().await;
            c.auto_number_when_exists = false;
            c.name_format = "TwoPhaseBefore".into();
            c.max_fail_retry = 0;
        }
        assert_eq!(mgr1.enable_persistence(qpath.clone()).await.unwrap(), 0);
        let clip = sample_clip("BV1TwoPhaseBefore", 701, "TwoPhaseBefore", &cover_url);
        let mut req = sample_req(clip, 80, DownloadMode::All);
        req.download_cover = true;
        let task = mgr1.enqueue(req.clone()).await;
        tokio::time::timeout(Duration::from_secs(5), hook_hit_rx)
            .await
            .expect("before_finalize_publish hook must fire")
            .expect("hook sender must signal");
        let _ = wait_for_status(&mgr1, &task.id, |s| s == TaskStatus::Failed).await;

        let crash_entries = load_persisted_queue(&crash_qpath).unwrap();
        assert_eq!(crash_entries.len(), 1);
        assert_eq!(crash_entries[0].task_id, task.id);
        let cp = crash_entries[0]
            .published_main
            .clone()
            .expect("pending checkpoint must be persisted before finalize");
        assert!(!cp.finalized);
        let pending_uri = cp
            .content_uri
            .clone()
            .expect("pending output must carry a content_uri");
        assert_eq!(platform.state.prepare_count.load(Ordering::SeqCst), 1);
        assert_eq!(platform.state.finalize_count.load(Ordering::SeqCst), 0);
        assert_eq!(platform.state.main_publish_count.load(Ordering::SeqCst), 0);
        assert!(platform
            .state
            .pending_uris
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&pending_uri));
        assert!(platform
            .state
            .existing_uris
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty());

        let restart_qpath = dir.join("queue_restart.json");
        std::fs::copy(&crash_qpath, &restart_qpath).unwrap();
        let hooks2 = TestHooks {
            resolve_override: Some(direct_resolve_for(url.clone())),
            ..TestHooks::default()
        };
        let mgr2 = DownloadManager::new_with_platform(
            mgr1.client.clone(),
            cfg_arc.clone(),
            mgr1.repo.clone(),
            mgr1.history.clone(),
            2,
            platform.clone(),
        )
        .with_test_hooks(hooks2);
        assert_eq!(
            mgr2.enable_persistence(restart_qpath.clone())
                .await
                .unwrap(),
            1
        );
        {
            let q = mgr2.queue.read().await;
            let restored = q.entries.get(&task.id).expect("checkpoint task restored");
            assert_eq!(restored.snapshot.status, TaskStatus::Paused);
            let restored_cp = restored.published_main.as_ref().expect("checkpoint");
            assert!(!restored_cp.finalized);
        }

        let done = mgr2.download_and_wait(req.clone()).await.unwrap();
        assert_eq!(done.id, task.id);
        assert_eq!(done.status, TaskStatus::Completed);
        assert_eq!(done.content_uri.as_deref(), Some(pending_uri.as_str()));
        assert_eq!(platform.state.prepare_count.load(Ordering::SeqCst), 1);
        assert_eq!(platform.state.finalize_count.load(Ordering::SeqCst), 1);
        assert_eq!(platform.state.main_publish_count.load(Ordering::SeqCst), 1);
        assert_eq!(
            platform.state.sidecar_publish_count.load(Ordering::SeqCst),
            1
        );
        assert!(platform
            .state
            .pending_uris
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty());
        assert!(platform
            .state
            .existing_uris
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&pending_uri));
        assert!(wait_persisted_entries_empty(&restart_qpath)
            .await
            .is_empty());
        assert!(load_persisted_queue(&restart_qpath).unwrap().is_empty());
        mgr2.queue.read().await.assert_invariants();

        srv_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_phase_export_crash_right_after_finalize_before_rust_update_is_idempotent() {
        let dir = mk_temp_dir("two_phase_after_finalize");
        let payload = Arc::new(synth_bytes(24_576, 132));
        let (srv, srv_handle) =
            spawn_simple_data_server(payload.clone(), Some("\"2p-after\""), 0).await;
        let url = format!("{srv}/v.mp4");
        let cover_url = format!("{srv}/cover.jpg");
        let qpath = dir.join("queue.json");
        let crash_qpath = dir.join("crash_queue.json");

        let mut state = MockPlatformState::default();
        state.two_phase_enabled = true;
        state.reject_duplicate_main_without_autonumber = true;
        let platform = Arc::new(MockPlatform { state });

        let (hook_hit_tx, hook_hit_rx) = tokio::sync::oneshot::channel::<()>();
        let hook_hit_tx = Arc::new(Mutex::new(Some(hook_hit_tx)));
        let qpath_hook = qpath.clone();
        let crash_hook = crash_qpath.clone();
        let hooks1 = TestHooks {
            resolve_override: Some(direct_resolve_for(url.clone())),
            after_finalize_publish: Some(Arc::new(move || {
                let qpath = qpath_hook.clone();
                let crash = crash_hook.clone();
                let tx = hook_hit_tx.clone();
                Box::pin(async move {
                    if let Ok(content) = std::fs::read(&qpath) {
                        let _ = std::fs::write(&crash, content);
                    }
                    if let Some(tx) = tx.lock().unwrap_or_else(|e| e.into_inner()).take() {
                        let _ = tx.send(());
                    }
                    panic!("simulated crash after platform finalize before Rust checkpoint update");
                })
            })),
            ..TestHooks::default()
        };
        let (mgr1, cfg_arc) = make_manager_with_platform(&dir, 2, hooks1, platform.clone()).await;
        {
            let mut c = cfg_arc.write().await;
            c.auto_number_when_exists = false;
            c.name_format = "TwoPhaseAfter".into();
            c.max_fail_retry = 0;
        }
        assert_eq!(mgr1.enable_persistence(qpath.clone()).await.unwrap(), 0);
        let clip = sample_clip("BV1TwoPhaseAfter", 702, "TwoPhaseAfter", &cover_url);
        let mut req = sample_req(clip, 80, DownloadMode::All);
        req.download_cover = true;
        let task = mgr1.enqueue(req.clone()).await;
        tokio::time::timeout(Duration::from_secs(5), hook_hit_rx)
            .await
            .expect("after_finalize_publish hook must fire")
            .expect("hook sender must signal");
        let _ = wait_for_status(&mgr1, &task.id, |s| s == TaskStatus::Failed).await;

        let crash_entries = load_persisted_queue(&crash_qpath).unwrap();
        assert_eq!(crash_entries.len(), 1);
        let cp = crash_entries[0]
            .published_main
            .clone()
            .expect("pending checkpoint remains finalized=false in queue.json");
        assert!(!cp.finalized);
        let pending_uri = cp
            .content_uri
            .clone()
            .expect("pending output must carry a content_uri");
        assert_eq!(platform.state.prepare_count.load(Ordering::SeqCst), 1);
        assert_eq!(platform.state.finalize_count.load(Ordering::SeqCst), 1);
        assert_eq!(platform.state.main_publish_count.load(Ordering::SeqCst), 1);
        assert!(platform
            .state
            .pending_uris
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty());
        assert!(platform
            .state
            .existing_uris
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&pending_uri));

        let restart_qpath = dir.join("queue_restart.json");
        std::fs::copy(&crash_qpath, &restart_qpath).unwrap();
        let hooks2 = TestHooks {
            resolve_override: Some(direct_resolve_for(url.clone())),
            ..TestHooks::default()
        };
        let mgr2 = DownloadManager::new_with_platform(
            mgr1.client.clone(),
            cfg_arc.clone(),
            mgr1.repo.clone(),
            mgr1.history.clone(),
            2,
            platform.clone(),
        )
        .with_test_hooks(hooks2);
        assert_eq!(
            mgr2.enable_persistence(restart_qpath.clone())
                .await
                .unwrap(),
            1
        );

        let done = mgr2.download_and_wait(req.clone()).await.unwrap();
        assert_eq!(done.id, task.id);
        assert_eq!(done.status, TaskStatus::Completed);
        assert_eq!(done.content_uri.as_deref(), Some(pending_uri.as_str()));
        assert_eq!(
            platform.state.prepare_count.load(Ordering::SeqCst),
            1,
            "idempotent finalize must not prepare/export a duplicate"
        );
        assert_eq!(
            platform.state.main_publish_count.load(Ordering::SeqCst),
            1,
            "idempotent finalize must not count or create a duplicate main export"
        );
        assert_eq!(
            platform.state.sidecar_publish_count.load(Ordering::SeqCst),
            1
        );
        assert_eq!(
            platform
                .state
                .existing_uris
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len(),
            2,
            "only the single prepared main URI plus its sidecar URI may exist"
        );
        assert!(platform
            .state
            .pending_uris
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty());
        assert!(wait_persisted_entries_empty(&restart_qpath)
            .await
            .is_empty());
        assert!(load_persisted_queue(&restart_qpath).unwrap().is_empty());
        mgr2.queue.read().await.assert_invariants();

        srv_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_phase_export_persist_failure_discards_pending_row_and_fails_cleanly() {
        let dir = mk_temp_dir("two_phase_persist_failure");
        let payload = Arc::new(synth_bytes(16_384, 133));
        let (srv, srv_handle) =
            spawn_simple_data_server(payload.clone(), Some("\"2p-fail\""), 0).await;
        let url = format!("{srv}/v.mp4");
        let qpath = dir.join("queue.json");

        let mut state = MockPlatformState::default();
        state.two_phase_enabled = true;
        let platform = Arc::new(MockPlatform { state });

        let hooks = TestHooks {
            resolve_override: Some(direct_resolve_for(url.clone())),
            inject_queue_persist_error: Some("simulated queue persist failure".into()),
            ..TestHooks::default()
        };
        let (mgr, cfg_arc) = make_manager_with_platform(&dir, 2, hooks, platform.clone()).await;
        {
            let mut c = cfg_arc.write().await;
            c.auto_number_when_exists = false;
            c.name_format = "TwoPhasePersistFail".into();
            c.max_fail_retry = 0;
        }
        assert_eq!(mgr.enable_persistence(qpath.clone()).await.unwrap(), 0);
        let clip = sample_clip("BV1TwoPhasePersistFail", 703, "TwoPhasePersistFail", &url);
        let req = sample_req(clip, 80, DownloadMode::All);
        let task = mgr.enqueue(req).await;
        let failed = wait_for_status(&mgr, &task.id, |s| s == TaskStatus::Failed).await;
        assert_eq!(failed.status, TaskStatus::Failed);
        let err_text = failed.error.unwrap_or_default();
        assert!(
            err_text.contains("持久化导出检查点失败，已回滚待发布文件"),
            "unexpected error: {err_text}"
        );
        assert!(
            err_text.contains("simulated queue persist failure"),
            "unexpected error: {err_text}"
        );
        assert_eq!(platform.state.prepare_count.load(Ordering::SeqCst), 1);
        assert_eq!(platform.state.finalize_count.load(Ordering::SeqCst), 0);
        assert_eq!(platform.state.discard_count.load(Ordering::SeqCst), 1);
        assert!(platform
            .state
            .pending_uris
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty());
        assert!(platform
            .state
            .existing_uris
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty());
        {
            let q = mgr.queue.read().await;
            q.assert_invariants();
            let entry = q.entries.get(&task.id).expect("entry");
            assert_eq!(entry.phase, TaskPhase::Settled);
            assert_eq!(entry.snapshot.status, TaskStatus::Failed);
            assert!(entry.published_main.is_none());
        }

        srv_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_phase_export_cancel_restored_pending_discards_pending_row() {
        let dir = mk_temp_dir("two_phase_cancel_pending");
        let platform = Arc::new(MockPlatform {
            state: MockPlatformState {
                two_phase_enabled: true,
                ..MockPlatformState::default()
            },
        });
        let staging_path = dir.join("pending.staging.mp4");
        std::fs::write(&staging_path, b"PENDING-MEDIA").unwrap();
        let prepared = platform
            .prepare_publish_output(
                PublishRequest {
                    staging_path,
                    target_base_dir: dir.join("downloads"),
                    stem: "CancelPending".into(),
                    extension: ".mp4".into(),
                    auto_number_when_exists: false,
                    is_sidecar: false,
                },
                TaskSignal::new(),
            )
            .await
            .unwrap()
            .expect("two-phase prepare must yield pending output");
        let pending_uri = prepared
            .content_uri
            .clone()
            .expect("pending output must carry content_uri");

        let (_mgr0, cfg_arc) =
            make_manager_with_platform(&dir, 2, TestHooks::default(), platform.clone()).await;
        let cfg = cfg_arc.read().await.clone();
        let qpath = cfg.queue_file_path();
        let req = sample_req(
            sample_clip(
                "BV1CancelPending",
                704,
                "CancelPending",
                "http://127.0.0.1:1/x",
            ),
            80,
            DownloadMode::All,
        );
        let mut entry =
            sample_persisted_entry(&cfg, "cancel-pending-task", &req, true, 512, 2048, 0.25);
        entry.published_main = Some(PublishedMainCheckpoint {
            output_path: prepared.output_path.clone(),
            content_uri: Some(pending_uri.clone()),
            file_size: prepared.file_size,
            real_qn: 80,
            staging_base: dir.join("downloads"),
            finalized: false,
        });
        save_persisted_queue(&qpath, &[entry]).unwrap();

        let (mgr, _) =
            make_manager_with_platform(&dir, 2, TestHooks::default(), platform.clone()).await;
        assert_eq!(mgr.enable_persistence(qpath.clone()).await.unwrap(), 1);
        assert!(platform
            .state
            .pending_uris
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&pending_uri));

        assert!(mgr.cancel_task("cancel-pending-task").await);
        let tasks = mgr.list_tasks().await;
        let snap = tasks
            .iter()
            .find(|t| t.id == "cancel-pending-task")
            .expect("cancelled task");
        assert_eq!(snap.status, TaskStatus::Cancelled);
        assert_eq!(platform.state.discard_count.load(Ordering::SeqCst), 1);
        assert!(!platform
            .state
            .pending_uris
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&pending_uri));
        assert!(platform
            .state
            .existing_uris
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty());
        assert!(load_persisted_queue(&qpath).unwrap().is_empty());
        {
            let q = mgr.queue.read().await;
            q.assert_invariants();
            let entry = q.entries.get("cancel-pending-task").unwrap();
            assert!(entry.published_main.is_none());
            assert_eq!(entry.phase, TaskPhase::Settled);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_phase_export_fault_before_publish_retry_reuses_pending_without_leak() {
        let dir = mk_temp_dir("two_phase_fault_before_publish");
        let payload = Arc::new(synth_bytes(24_576, 134));
        let (srv, srv_handle) =
            spawn_simple_data_server(payload.clone(), Some("\"2p-fault-before\""), 0).await;
        let url = format!("{srv}/v.mp4");
        let qpath = dir.join("queue.json");

        let mut state = MockPlatformState::default();
        state.two_phase_enabled = true;
        state.fail_finalize_once_before_publish = Arc::new(AtomicBool::new(true));
        let platform = Arc::new(MockPlatform { state });

        let hooks = TestHooks {
            resolve_override: Some(direct_resolve_for(url.clone())),
            ..TestHooks::default()
        };
        let (mgr, cfg_arc) = make_manager_with_platform(&dir, 2, hooks, platform.clone()).await;
        {
            let mut c = cfg_arc.write().await;
            c.auto_number_when_exists = true;
            c.name_format = "FaultBeforePublish".into();
            c.max_fail_retry = 0;
        }
        assert_eq!(mgr.enable_persistence(qpath.clone()).await.unwrap(), 0);
        let clip = sample_clip("BV1FaultBefore", 705, "FaultBeforePublish", &url);
        let req = sample_req(clip, 80, DownloadMode::All);
        let err = mgr
            .download_and_wait(req.clone())
            .await
            .expect_err("first attempt must fail before publish");
        assert!(
            err.to_string()
                .contains("simulated MediaStore update failure"),
            "unexpected error: {err}"
        );
        let id = mgr
            .list_tasks()
            .await
            .into_iter()
            .next()
            .expect("failed task must remain in queue")
            .id;
        assert_eq!(platform.state.prepare_count.load(Ordering::SeqCst), 1);
        assert_eq!(platform.state.main_publish_count.load(Ordering::SeqCst), 0);
        assert_eq!(platform.state.finalize_count.load(Ordering::SeqCst), 1);
        assert_eq!(
            platform
                .state
                .pending_uris
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len(),
            1,
            "pending row must remain for retry"
        );
        assert!(platform
            .state
            .existing_uris
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty());
        let mut persisted = Vec::new();
        for _ in 0..400 {
            if let Ok(entries) = load_persisted_queue(&qpath) {
                if entries.len() == 1 {
                    persisted = entries;
                    break;
                }
                persisted = entries;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(persisted.len(), 1);
        assert_eq!(persisted[0].task_id, id);
        assert!(persisted[0]
            .published_main
            .as_ref()
            .is_some_and(|cp| !cp.finalized));

        assert!(mgr.resume_or_retry_task(&id).await);
        let done = wait_for_status(&mgr, &id, |s| s == TaskStatus::Completed).await;
        assert_eq!(done.status, TaskStatus::Completed);
        assert_eq!(platform.state.prepare_count.load(Ordering::SeqCst), 1);
        assert_eq!(platform.state.main_publish_count.load(Ordering::SeqCst), 1);
        assert!(platform
            .state
            .pending_uris
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty());
        assert_eq!(
            platform
                .state
                .existing_uris
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len(),
            1
        );
        assert!(wait_persisted_entries_empty(&qpath).await.is_empty());
        assert!(load_persisted_queue(&qpath).unwrap().is_empty());
        mgr.queue.read().await.assert_invariants();

        srv_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_phase_export_fault_after_publish_readback_retry_avoids_duplicate() {
        let dir = mk_temp_dir("two_phase_fault_after_publish");
        let payload = Arc::new(synth_bytes(24_576, 135));
        let (srv, srv_handle) =
            spawn_simple_data_server(payload.clone(), Some("\"2p-fault-after\""), 0).await;
        let url = format!("{srv}/v.mp4");
        let qpath = dir.join("queue.json");

        let mut state = MockPlatformState::default();
        state.two_phase_enabled = true;
        state.return_none_once_after_publish = Arc::new(AtomicBool::new(true));
        let platform = Arc::new(MockPlatform { state });

        let hooks = TestHooks {
            resolve_override: Some(direct_resolve_for(url.clone())),
            ..TestHooks::default()
        };
        let (mgr, cfg_arc) = make_manager_with_platform(&dir, 2, hooks, platform.clone()).await;
        {
            let mut c = cfg_arc.write().await;
            c.auto_number_when_exists = true;
            c.name_format = "FaultAfterPublish".into();
            c.max_fail_retry = 0;
        }
        assert_eq!(mgr.enable_persistence(qpath.clone()).await.unwrap(), 0);
        let clip = sample_clip("BV1FaultAfter", 706, "FaultAfterPublish", &url);
        let req = sample_req(clip, 80, DownloadMode::All);
        let err = mgr
            .download_and_wait(req.clone())
            .await
            .expect_err("first attempt must fail after publish readback");
        assert!(
            err.to_string().contains("待发布文件校验暂时失败"),
            "unexpected error: {err}"
        );
        let id = mgr
            .list_tasks()
            .await
            .into_iter()
            .next()
            .expect("failed task must remain in queue")
            .id;
        assert_eq!(platform.state.prepare_count.load(Ordering::SeqCst), 1);
        assert_eq!(platform.state.main_publish_count.load(Ordering::SeqCst), 1);
        assert_eq!(platform.state.finalize_count.load(Ordering::SeqCst), 1);
        assert!(platform
            .state
            .pending_uris
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty());
        assert_eq!(
            platform
                .state
                .existing_uris
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len(),
            1,
            "published row must already be publicly visible"
        );
        let mut persisted = Vec::new();
        for _ in 0..400 {
            if let Ok(entries) = load_persisted_queue(&qpath) {
                if entries.len() == 1 {
                    persisted = entries;
                    break;
                }
                persisted = entries;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(persisted.len(), 1);
        assert_eq!(persisted[0].task_id, id);
        assert!(persisted[0]
            .published_main
            .as_ref()
            .is_some_and(|cp| !cp.finalized));

        assert!(mgr.resume_or_retry_task(&id).await);
        let done = wait_for_status(&mgr, &id, |s| s == TaskStatus::Completed).await;
        assert_eq!(done.status, TaskStatus::Completed);
        assert_eq!(platform.state.prepare_count.load(Ordering::SeqCst), 1);
        assert_eq!(platform.state.main_publish_count.load(Ordering::SeqCst), 1);
        assert!(platform
            .state
            .pending_uris
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty());
        assert_eq!(
            platform
                .state
                .existing_uris
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len(),
            1
        );
        assert!(wait_persisted_entries_empty(&qpath).await.is_empty());
        assert!(load_persisted_queue(&qpath).unwrap().is_empty());
        mgr.queue.read().await.assert_invariants();

        srv_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_phase_export_fault_before_and_after_publish_recover_across_restart() {
        for after_publish in [false, true] {
            let label = if after_publish { "after" } else { "before" };
            let dir = mk_temp_dir(&format!("two_phase_fault_restart_{label}"));
            let payload = Arc::new(synth_bytes(24_576, if after_publish { 137 } else { 136 }));
            let (srv, srv_handle) = spawn_simple_data_server(
                payload.clone(),
                Some(if after_publish {
                    "\"2p-fault-restart-after\""
                } else {
                    "\"2p-fault-restart-before\""
                }),
                0,
            )
            .await;
            let url = format!("{srv}/v.mp4");
            let qpath = dir.join("queue.json");

            let mut state = MockPlatformState::default();
            state.two_phase_enabled = true;
            if after_publish {
                state.return_none_once_after_publish = Arc::new(AtomicBool::new(true));
            } else {
                state.fail_finalize_once_before_publish = Arc::new(AtomicBool::new(true));
            }
            let platform = Arc::new(MockPlatform { state });

            let hooks1 = TestHooks {
                resolve_override: Some(direct_resolve_for(url.clone())),
                ..TestHooks::default()
            };
            let (mgr1, cfg_arc) =
                make_manager_with_platform(&dir, 2, hooks1, platform.clone()).await;
            {
                let mut c = cfg_arc.write().await;
                c.auto_number_when_exists = true;
                c.name_format = format!("FaultRestart{label}");
                c.max_fail_retry = 0;
            }
            assert_eq!(mgr1.enable_persistence(qpath.clone()).await.unwrap(), 0);
            let clip = sample_clip(
                &format!(
                    "BV1FaultRestart{}",
                    if after_publish { "After" } else { "Before" }
                ),
                if after_publish { 708 } else { 707 },
                &format!("FaultRestart{label}"),
                &url,
            );
            let req = sample_req(clip, 80, DownloadMode::All);
            let err = mgr1
                .download_and_wait(req.clone())
                .await
                .expect_err("first attempt must fail");
            let err_text = err.to_string();
            if after_publish {
                assert!(
                    err_text.contains("待发布文件校验暂时失败"),
                    "{label}: unexpected error: {err_text}"
                );
            } else {
                assert!(
                    err_text.contains("simulated MediaStore update failure"),
                    "{label}: unexpected error: {err_text}"
                );
            }
            let persisted = load_persisted_queue(&qpath).unwrap();
            assert_eq!(persisted.len(), 1, "{label}: failed checkpoint persisted");
            assert!(
                persisted[0]
                    .published_main
                    .as_ref()
                    .is_some_and(|cp| !cp.finalized),
                "{label}: unfinalized checkpoint persisted"
            );
            let id = persisted[0].task_id.clone();

            // Simulate a process restart: fresh manager loads the persisted queue.json.
            let hooks2 = TestHooks {
                resolve_override: Some(direct_resolve_for(url.clone())),
                ..TestHooks::default()
            };
            let mgr2 = DownloadManager::new_with_platform(
                mgr1.client.clone(),
                cfg_arc.clone(),
                mgr1.repo.clone(),
                mgr1.history.clone(),
                2,
                platform.clone(),
            )
            .with_test_hooks(hooks2);
            assert_eq!(mgr2.enable_persistence(qpath.clone()).await.unwrap(), 1);
            assert!(mgr2.resume_or_retry_task(&id).await);
            let done = wait_for_status(&mgr2, &id, |s| s == TaskStatus::Completed).await;
            assert_eq!(done.status, TaskStatus::Completed);
            assert_eq!(
                platform.state.prepare_count.load(Ordering::SeqCst),
                1,
                "{label}: must reuse original prepared output"
            );
            assert_eq!(
                platform.state.main_publish_count.load(Ordering::SeqCst),
                1,
                "{label}: must not export a duplicate main file"
            );
            assert!(
                platform
                    .state
                    .pending_uris
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_empty(),
                "{label}: pending rows must be gone"
            );
            assert_eq!(
                platform
                    .state
                    .existing_uris
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .len(),
                1,
                "{label}: exactly one visible main file"
            );
            assert!(wait_persisted_entries_empty(&qpath).await.is_empty());
            assert!(load_persisted_queue(&qpath).unwrap().is_empty());
            mgr2.queue.read().await.assert_invariants();

            srv_handle.abort();
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn clear_finished_discards_unfinalized_pending_uri_of_failed_task() {
        let dir = mk_temp_dir("clear_finished_discard_pending");
        let payload = Arc::new(synth_bytes(16_384, 138));
        let (srv, srv_handle) =
            spawn_simple_data_server(payload.clone(), Some("\"clear-fin-pending\""), 0).await;
        let url = format!("{srv}/v.mp4");
        let qpath = dir.join("queue.json");

        let mut state = MockPlatformState::default();
        state.two_phase_enabled = true;
        state.fail_finalize_once_before_publish = Arc::new(AtomicBool::new(true));
        let platform = Arc::new(MockPlatform { state });

        let hooks = TestHooks {
            resolve_override: Some(direct_resolve_for(url.clone())),
            ..TestHooks::default()
        };
        let (mgr, cfg_arc) = make_manager_with_platform(&dir, 2, hooks, platform.clone()).await;
        {
            let mut c = cfg_arc.write().await;
            c.auto_number_when_exists = true;
            c.name_format = "ClearFinishedPending".into();
            c.max_fail_retry = 0;
        }
        assert_eq!(mgr.enable_persistence(qpath.clone()).await.unwrap(), 0);
        let clip = sample_clip("BV1ClearFinishedPending", 709, "ClearFinishedPending", &url);
        let req = sample_req(clip, 80, DownloadMode::All);
        let _ = mgr
            .download_and_wait(req)
            .await
            .expect_err("first attempt must fail before publish");
        assert_eq!(
            platform
                .state
                .pending_uris
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len(),
            1
        );
        assert_eq!(platform.state.discard_count.load(Ordering::SeqCst), 0);
        assert_eq!(load_persisted_queue(&qpath).unwrap().len(), 1);

        mgr.clear_finished().await;

        assert_eq!(platform.state.discard_count.load(Ordering::SeqCst), 1);
        assert!(platform
            .state
            .pending_uris
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty());
        assert!(platform
            .state
            .existing_uris
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty());
        assert!(load_persisted_queue(&qpath).unwrap().is_empty());
        {
            let q = mgr.queue.read().await;
            q.assert_invariants();
            assert!(q.entries.is_empty());
        }

        srv_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn requeue_after_export_fault_before_and_after_publish_reuses_checkpoint_entry() {
        for after_publish in [false, true] {
            let label = if after_publish { "after" } else { "before" };
            let dir = mk_temp_dir(&format!("requeue_export_fault_{label}"));
            let payload = Arc::new(synth_bytes(24_576, if after_publish { 202 } else { 201 }));
            let (srv, srv_handle) = spawn_simple_data_server(
                payload.clone(),
                Some(if after_publish {
                    "\"requeue-fault-after\""
                } else {
                    "\"requeue-fault-before\""
                }),
                0,
            )
            .await;
            let url = format!("{srv}/v.mp4");
            let qpath = dir.join("queue.json");

            let mut state = MockPlatformState::default();
            state.two_phase_enabled = true;
            if after_publish {
                state.return_none_once_after_publish = Arc::new(AtomicBool::new(true));
            } else {
                state.fail_finalize_once_before_publish = Arc::new(AtomicBool::new(true));
            }
            let platform = Arc::new(MockPlatform { state });

            let hooks = TestHooks {
                resolve_override: Some(direct_resolve_for(url.clone())),
                ..TestHooks::default()
            };
            let (mgr, cfg_arc) = make_manager_with_platform(&dir, 2, hooks, platform.clone()).await;
            {
                let mut c = cfg_arc.write().await;
                c.auto_number_when_exists = true;
                c.use_repo = true;
                c.save_to_repo = true;
                c.name_format = format!("RequeueFault{label}");
                c.max_fail_retry = 0;
            }
            assert_eq!(mgr.enable_persistence(qpath.clone()).await.unwrap(), 0);
            let clip = sample_clip(
                &format!(
                    "BV1RequeueFault{}",
                    if after_publish { "After" } else { "Before" }
                ),
                if after_publish { 802 } else { 801 },
                &format!("RequeueFault{label}"),
                &url,
            );
            let req = sample_req(clip, 80, DownloadMode::All);
            let err = mgr
                .download_and_wait(req.clone())
                .await
                .expect_err("first attempt must fail during two-phase export");
            let err_text = err.to_string();
            if after_publish {
                assert!(
                    err_text.contains("待发布文件校验暂时失败"),
                    "{label}: unexpected error: {err_text}"
                );
            } else {
                assert!(
                    err_text.contains("simulated MediaStore update failure"),
                    "{label}: unexpected error: {err_text}"
                );
            }
            let id = mgr
                .list_tasks()
                .await
                .into_iter()
                .next()
                .expect("failed checkpoint task must remain in queue")
                .id;
            assert_eq!(platform.state.prepare_count.load(Ordering::SeqCst), 1);
            assert_eq!(
                platform.state.main_publish_count.load(Ordering::SeqCst),
                if after_publish { 1 } else { 0 },
                "{label}: unexpected initial publish count"
            );
            if after_publish {
                assert!(platform
                    .state
                    .pending_uris
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_empty());
                assert_eq!(
                    platform
                        .state
                        .existing_uris
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .len(),
                    1
                );
            } else {
                assert_eq!(
                    platform
                        .state
                        .pending_uris
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .len(),
                    1
                );
                assert!(platform
                    .state
                    .existing_uris
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_empty());
            }

            let second = mgr.enqueue(req.clone()).await;
            assert_eq!(
                second.id, id,
                "{label}: re-enqueue must reuse failed checkpoint entry in place"
            );
            assert_eq!(second.status, TaskStatus::Queued);
            assert_eq!(second.stage_label, "等待继续导出");

            let done = wait_for_status(&mgr, &id, |s| s == TaskStatus::Completed).await;
            assert_eq!(done.status, TaskStatus::Completed);
            assert_eq!(
                platform.state.prepare_count.load(Ordering::SeqCst),
                1,
                "{label}: must reuse original prepared output"
            );
            assert_eq!(
                platform.state.main_publish_count.load(Ordering::SeqCst),
                1,
                "{label}: must publish exactly one visible main file"
            );
            assert!(
                platform
                    .state
                    .pending_uris
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_empty(),
                "{label}: pending rows must be gone"
            );
            assert_eq!(
                platform
                    .state
                    .existing_uris
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .len(),
                1,
                "{label}: exactly one visible main file"
            );
            assert!(wait_persisted_entries_empty(&qpath).await.is_empty());
            assert!(load_persisted_queue(&qpath).unwrap().is_empty());
            mgr.queue.read().await.assert_invariants();

            srv_handle.abort();
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn requeue_vs_retry_race_on_failed_export_checkpoint_runs_only_once() {
        let dir = mk_temp_dir("requeue_vs_retry_race");
        let payload = Arc::new(synth_bytes(24_576, 203));
        let (srv, srv_handle) =
            spawn_simple_data_server(payload.clone(), Some("\"requeue-vs-retry\""), 0).await;
        let url = format!("{srv}/v.mp4");
        let qpath = dir.join("queue.json");

        let mut state = MockPlatformState::default();
        state.two_phase_enabled = true;
        state.fail_finalize_once_before_publish = Arc::new(AtomicBool::new(true));
        let platform = Arc::new(MockPlatform { state });

        let hooks = TestHooks {
            resolve_override: Some(direct_resolve_for(url.clone())),
            ..TestHooks::default()
        };
        let (mgr, cfg_arc) = make_manager_with_platform(&dir, 2, hooks, platform.clone()).await;
        {
            let mut c = cfg_arc.write().await;
            c.auto_number_when_exists = true;
            c.name_format = "RequeueVsRetry".into();
            c.max_fail_retry = 0;
        }
        assert_eq!(mgr.enable_persistence(qpath.clone()).await.unwrap(), 0);
        let clip = sample_clip("BV1RequeueVsRetry", 803, "RequeueVsRetry", &url);
        let req = sample_req(clip, 80, DownloadMode::All);
        let err = mgr
            .download_and_wait(req.clone())
            .await
            .expect_err("first attempt must fail before publish");
        assert!(
            err.to_string()
                .contains("simulated MediaStore update failure"),
            "unexpected error: {err}"
        );
        let id = mgr
            .list_tasks()
            .await
            .into_iter()
            .next()
            .expect("failed checkpoint task must remain in queue")
            .id;
        {
            let q = mgr.queue.read().await;
            let entry = q.entries.get(&id).expect("failed checkpoint entry");
            assert_eq!(entry.snapshot.status, TaskStatus::Failed);
            assert!(entry.published_main.is_some());
            assert!(!q.owners.contains_key(&entry.frozen.owners_key));
        }
        assert_eq!(platform.state.prepare_count.load(Ordering::SeqCst), 1);
        assert_eq!(platform.state.main_publish_count.load(Ordering::SeqCst), 0);

        let (enq_snap, retried) =
            tokio::join!(mgr.enqueue(req.clone()), mgr.resume_or_retry_task(&id));
        if enq_snap.id == id {
            assert_eq!(enq_snap.status, TaskStatus::Queued);
            assert_eq!(enq_snap.stage_label, "等待继续导出");
            assert!(
                !retried,
                "when enqueue reused the checkpoint entry, retry must be rejected"
            );
        } else {
            assert!(
                retried,
                "when retry acquired the checkpoint entry, it must return true"
            );
            assert_ne!(enq_snap.id, id);
            assert_eq!(enq_snap.status, TaskStatus::Failed);
            assert_eq!(enq_snap.error.as_deref(), Some(DUPLICATE_TASK_MSG));
        }

        let done = wait_for_status(&mgr, &id, |s| s == TaskStatus::Completed).await;
        assert_eq!(done.status, TaskStatus::Completed);
        assert_eq!(platform.state.prepare_count.load(Ordering::SeqCst), 1);
        assert_eq!(platform.state.main_publish_count.load(Ordering::SeqCst), 1);
        assert!(platform
            .state
            .pending_uris
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty());
        assert_eq!(
            platform
                .state
                .existing_uris
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len(),
            1
        );
        assert!(wait_persisted_entries_empty(&qpath).await.is_empty());
        assert!(load_persisted_queue(&qpath).unwrap().is_empty());
        mgr.queue.read().await.assert_invariants();

        srv_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn requeue_checkpoint_reuse_respects_dedup_off_clear_finished_and_distinct_quality_mode()
    {
        // Case A: repo dedup disabled; re-enqueue still reuses failed export checkpoint,
        // then a fresh enqueue after completion creates a new task normally.
        {
            let dir = mk_temp_dir("requeue_checkpoint_case_a");
            let payload = Arc::new(synth_bytes(24_576, 204));
            let (srv, srv_handle) =
                spawn_simple_data_server(payload.clone(), Some("\"requeue-a\""), 0).await;
            let url = format!("{srv}/v.mp4");
            let platform = Arc::new(MockPlatform {
                state: MockPlatformState {
                    two_phase_enabled: true,
                    return_none_once_after_publish: Arc::new(AtomicBool::new(true)),
                    ..MockPlatformState::default()
                },
            });
            let hooks = TestHooks {
                resolve_override: Some(direct_resolve_for(url.clone())),
                ..TestHooks::default()
            };
            let (mgr, cfg_arc) = make_manager_with_platform(&dir, 2, hooks, platform.clone()).await;
            {
                let mut c = cfg_arc.write().await;
                c.auto_number_when_exists = true;
                c.use_repo = false;
                c.save_to_repo = false;
                c.name_format = "RequeueCaseA".into();
                c.max_fail_retry = 0;
            }
            let clip = sample_clip("BV1RequeueCaseA", 804, "RequeueCaseA", &url);
            let req = sample_req(clip, 80, DownloadMode::All);
            let err = mgr
                .download_and_wait(req.clone())
                .await
                .expect_err("first attempt must fail after publish");
            assert!(
                err.to_string().contains("待发布文件校验暂时失败"),
                "unexpected error: {err}"
            );
            let id = mgr
                .list_tasks()
                .await
                .into_iter()
                .next()
                .expect("failed checkpoint task must remain in queue")
                .id;
            assert_eq!(platform.state.prepare_count.load(Ordering::SeqCst), 1);
            assert_eq!(platform.state.main_publish_count.load(Ordering::SeqCst), 1);
            assert_eq!(
                platform
                    .state
                    .existing_uris
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .len(),
                1
            );

            let second = mgr.enqueue(req.clone()).await;
            assert_eq!(
                second.id, id,
                "A: re-enqueue with dedup disabled must reuse export checkpoint"
            );
            let done = wait_for_status(&mgr, &id, |s| s == TaskStatus::Completed).await;
            assert_eq!(done.status, TaskStatus::Completed);
            assert_eq!(platform.state.prepare_count.load(Ordering::SeqCst), 1);
            assert!(platform
                .state
                .pending_uris
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty());
            assert_eq!(
                platform
                    .state
                    .existing_uris
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .len(),
                1
            );

            let third = mgr.enqueue(req.clone()).await;
            assert_ne!(
                third.id, id,
                "A: completed task must not be reused as a failed checkpoint"
            );
            assert_eq!(third.status, TaskStatus::Queued);
            let third_done = wait_for_status(&mgr, &third.id, |s| s == TaskStatus::Completed).await;
            assert_eq!(third_done.status, TaskStatus::Completed);
            assert_eq!(platform.state.prepare_count.load(Ordering::SeqCst), 2);
            assert_eq!(platform.state.main_publish_count.load(Ordering::SeqCst), 2);
            mgr.queue.read().await.assert_invariants();

            srv_handle.abort();
            let _ = std::fs::remove_dir_all(&dir);
        }

        // Case B: a different qn/mode must create a distinct task and never hijack
        // the failed QN 80 All checkpoint.
        {
            let dir = mk_temp_dir("requeue_checkpoint_case_b");
            let payload = Arc::new(synth_bytes(24_576, 205));
            let (srv, srv_handle) =
                spawn_simple_data_server(payload.clone(), Some("\"requeue-b\""), 0).await;
            let url = format!("{srv}/v.mp4");
            let platform = Arc::new(MockPlatform {
                state: MockPlatformState {
                    two_phase_enabled: true,
                    fail_finalize_once_before_publish: Arc::new(AtomicBool::new(true)),
                    ..MockPlatformState::default()
                },
            });
            let hooks = TestHooks {
                resolve_override: Some(direct_resolve_for(url.clone())),
                ..TestHooks::default()
            };
            let (mgr, cfg_arc) = make_manager_with_platform(&dir, 2, hooks, platform.clone()).await;
            {
                let mut c = cfg_arc.write().await;
                c.auto_number_when_exists = true;
                c.name_format = "RequeueCaseB".into();
                c.max_fail_retry = 0;
            }
            let clip = sample_clip("BV1RequeueCaseB", 805, "RequeueCaseB", &url);
            let base_req = sample_req(clip.clone(), 80, DownloadMode::All);
            let err = mgr
                .download_and_wait(base_req.clone())
                .await
                .expect_err("first attempt must fail before publish");
            assert!(
                err.to_string()
                    .contains("simulated MediaStore update failure"),
                "unexpected error: {err}"
            );
            let failed_id = mgr
                .list_tasks()
                .await
                .into_iter()
                .next()
                .expect("failed checkpoint task must remain in queue")
                .id;

            let other_qn = sample_req(clip.clone(), 64, DownloadMode::All);
            let other_qn_snap = mgr.enqueue(other_qn).await;
            assert_ne!(
                other_qn_snap.id, failed_id,
                "B: different qn must create a distinct task id"
            );
            let other_qn_done =
                wait_for_status(&mgr, &other_qn_snap.id, |s| s == TaskStatus::Completed).await;
            assert_eq!(other_qn_done.status, TaskStatus::Completed);

            let video_only = sample_req(clip.clone(), 80, DownloadMode::VideoOnly);
            let video_only_snap = mgr.enqueue(video_only).await;
            assert_ne!(
                video_only_snap.id, failed_id,
                "B: different mode must create a distinct task id"
            );
            let video_only_done =
                wait_for_status(&mgr, &video_only_snap.id, |s| s == TaskStatus::Completed).await;
            assert_eq!(video_only_done.status, TaskStatus::Completed);

            {
                let q = mgr.queue.read().await;
                q.assert_invariants();
                let old = q
                    .entries
                    .get(&failed_id)
                    .expect("QN 80 All checkpoint must remain intact");
                assert_eq!(old.snapshot.status, TaskStatus::Failed);
                assert!(old.published_main.as_ref().is_some_and(|cp| !cp.finalized));
                assert_ne!(
                    q.entries
                        .get(&other_qn_snap.id)
                        .expect("other qn entry")
                        .frozen
                        .owners_key,
                    old.frozen.owners_key
                );
                assert_ne!(
                    q.entries
                        .get(&video_only_snap.id)
                        .expect("video-only entry")
                        .frozen
                        .owners_key,
                    old.frozen.owners_key
                );
            }

            srv_handle.abort();
            let _ = std::fs::remove_dir_all(&dir);
        }

        // Case C: clear_finished discards the pending URI and removes the checkpoint,
        // so a subsequent enqueue creates a brand-new task and completes cleanly.
        {
            let dir = mk_temp_dir("requeue_checkpoint_case_c");
            let payload = Arc::new(synth_bytes(24_576, 206));
            let (srv, srv_handle) =
                spawn_simple_data_server(payload.clone(), Some("\"requeue-c\""), 0).await;
            let url = format!("{srv}/v.mp4");
            let qpath = dir.join("queue.json");
            let platform = Arc::new(MockPlatform {
                state: MockPlatformState {
                    two_phase_enabled: true,
                    fail_finalize_once_before_publish: Arc::new(AtomicBool::new(true)),
                    ..MockPlatformState::default()
                },
            });
            let hooks = TestHooks {
                resolve_override: Some(direct_resolve_for(url.clone())),
                ..TestHooks::default()
            };
            let (mgr, cfg_arc) = make_manager_with_platform(&dir, 2, hooks, platform.clone()).await;
            {
                let mut c = cfg_arc.write().await;
                c.auto_number_when_exists = true;
                c.name_format = "RequeueCaseC".into();
                c.max_fail_retry = 0;
            }
            assert_eq!(mgr.enable_persistence(qpath.clone()).await.unwrap(), 0);
            let clip = sample_clip("BV1RequeueCaseC", 806, "RequeueCaseC", &url);
            let req = sample_req(clip, 80, DownloadMode::All);
            let err = mgr
                .download_and_wait(req.clone())
                .await
                .expect_err("first attempt must fail before publish");
            assert!(
                err.to_string()
                    .contains("simulated MediaStore update failure"),
                "unexpected error: {err}"
            );
            let old_id = mgr
                .list_tasks()
                .await
                .into_iter()
                .next()
                .expect("failed checkpoint task must remain in queue")
                .id;
            assert_eq!(
                platform
                    .state
                    .pending_uris
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .len(),
                1
            );

            mgr.clear_finished().await;
            assert_eq!(platform.state.discard_count.load(Ordering::SeqCst), 1);
            assert!(platform
                .state
                .pending_uris
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty());
            assert!(load_persisted_queue(&qpath).unwrap().is_empty());
            {
                let q = mgr.queue.read().await;
                q.assert_invariants();
                assert!(q.entries.is_empty());
            }

            let second = mgr.enqueue(req.clone()).await;
            assert_ne!(
                second.id, old_id,
                "C: cleared checkpoint must not be reused"
            );
            assert_eq!(second.status, TaskStatus::Queued);
            let done = wait_for_status(&mgr, &second.id, |s| s == TaskStatus::Completed).await;
            assert_eq!(done.status, TaskStatus::Completed);
            assert_eq!(platform.state.prepare_count.load(Ordering::SeqCst), 2);
            assert_eq!(platform.state.main_publish_count.load(Ordering::SeqCst), 1);
            assert!(platform
                .state
                .pending_uris
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty());
            assert_eq!(
                platform
                    .state
                    .existing_uris
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .len(),
                1
            );
            assert!(wait_persisted_entries_empty(&qpath).await.is_empty());
            assert!(load_persisted_queue(&qpath).unwrap().is_empty());
            mgr.queue.read().await.assert_invariants();

            srv_handle.abort();
            let _ = std::fs::remove_dir_all(&dir);
        }

        // Case D: a normal failure without a published_main checkpoint must not be reused.
        {
            let dir = mk_temp_dir("requeue_checkpoint_case_d");
            let url = "http://127.0.0.1:1/x".to_string();
            let platform = Arc::new(MockPlatform::default());
            let hooks = TestHooks {
                resolve_override: Some(direct_resolve_for(url.clone())),
                ..TestHooks::default()
            };
            let (mgr, cfg_arc) = make_manager_with_platform(&dir, 2, hooks, platform.clone()).await;
            {
                let mut c = cfg_arc.write().await;
                c.auto_number_when_exists = true;
                c.name_format = "RequeueCaseD".into();
                c.max_fail_retry = 0;
            }
            let clip = sample_clip("BV1RequeueCaseD", 807, "RequeueCaseD", &url);
            let req = sample_req(clip, 80, DownloadMode::All);
            let _ = mgr
                .download_and_wait(req.clone())
                .await
                .expect_err("first attempt must fail before prepare");
            let old_id = mgr
                .list_tasks()
                .await
                .into_iter()
                .next()
                .expect("failed task must remain in queue")
                .id;
            {
                let q = mgr.queue.read().await;
                let old = q.entries.get(&old_id).expect("failed entry");
                assert_eq!(old.snapshot.status, TaskStatus::Failed);
                assert!(old.published_main.is_none());
            }
            assert_eq!(platform.state.prepare_count.load(Ordering::SeqCst), 0);

            let second = mgr.enqueue(req.clone()).await;
            assert_ne!(
                second.id, old_id,
                "D: failed entry without published_main must not be reused"
            );
            assert_eq!(second.status, TaskStatus::Queued);
            let second_failed =
                wait_for_status(&mgr, &second.id, |s| s == TaskStatus::Failed).await;
            assert_eq!(second_failed.status, TaskStatus::Failed);
            {
                let q = mgr.queue.read().await;
                q.assert_invariants();
                assert_eq!(q.entries.len(), 2);
                assert!(q
                    .entries
                    .get(&old_id)
                    .is_some_and(|e| e.published_main.is_none()));
                assert!(q
                    .entries
                    .get(&second.id)
                    .is_some_and(|e| e.published_main.is_none()));
            }

            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn p1_fetch_danmaku_xml_rejects_zlib_and_gzip_bombs() {
        use flate2::write::{GzEncoder, ZlibEncoder};
        use flate2::Compression;
        use std::io::Write;
        use tokio::io::AsyncWriteExt;

        let dir = mk_temp_dir("dm_bombs");
        let (mgr, _cfg) = make_manager(&dir, 1, TestHooks::default()).await;

        // Compress 65 MiB of zeroes (> 64 MiB MAX_DANMAKU_BYTES) into tiny payloads.
        let zeros = vec![0u8; 64 * 1024];
        let total_chunks = 1040; // ~65 MiB
        let mut z_enc = ZlibEncoder::new(Vec::new(), Compression::fast());
        let mut g_enc = GzEncoder::new(Vec::new(), Compression::fast());
        for _ in 0..total_chunks {
            z_enc.write_all(&zeros).unwrap();
            g_enc.write_all(&zeros).unwrap();
        }
        let z_bytes = z_enc.finish().unwrap();
        let g_bytes = g_enc.finish().unwrap();
        assert!(z_bytes.len() < MAX_DANMAKU_COMPRESSED_BYTES);
        assert!(g_bytes.len() < MAX_DANMAKU_COMPRESSED_BYTES);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            for body in [z_bytes, g_bytes] {
                if let Ok((mut s, _)) = listener.accept().await {
                    let mut buf = [0u8; 1024];
                    let _ = tokio::io::AsyncReadExt::read(&mut s, &mut buf).await;
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = s.write_all(hdr.as_bytes()).await;
                    let _ = s.write_all(&body).await;
                }
            }
        });

        let url = format!("http://{addr}/dm.so");
        let err_z = mgr.fetch_danmaku_xml(&url).await.unwrap_err().to_string();
        assert!(
            err_z.contains("64 MiB"),
            "expected zlib bomb rejection, got: {err_z}"
        );
        let err_g = mgr.fetch_danmaku_xml(&url).await.unwrap_err().to_string();
        assert!(
            err_g.contains("64 MiB"),
            "expected gzip bomb rejection, got: {err_g}"
        );
        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn p2_chunked_manifest_without_sha_rejected_when_trusted_sha_set() {
        let dir = mk_temp_dir("chunked_sha_reject");
        let (mgr, _cfg) = make_manager(&dir, 1, TestHooks::default()).await;
        let save_root = dir.join("out");
        std::fs::create_dir_all(&save_root).unwrap();
        let lease = WorkspaceLease::acquire(save_root, "req_sha_test".into(), None)
            .await
            .unwrap();
        let (ws_id, _) = lease.create_fresh_workspace().unwrap();
        let identity = MediaIdentity {
            av_id: "BV1ShaTest".into(),
            cid: 1,
            page: 1,
            real_qn: 80,
            mode: DownloadMode::All,
            stream_kind: "video".into(),
            track_id: None,
            codec: None,
            segment_index: 0,
            total_segments: 1,
        };
        let td = identity.transfer_digest(&lease.request_digest);
        let tdir = lease.workspace_dir(&ws_id).join(&td);
        std::fs::create_dir_all(&tdir).unwrap();
        let source = SourceEvidence {
            source_id_digest: "src1".into(),
            strong_etag: Some("\"e1\"".into()),
            total_bytes: 1024,
            content_sha256: None,
        };
        let m = TransferManifest::new(
            lease.request_digest.clone(),
            ws_id.clone(),
            td.clone(),
            identity.clone(),
            source,
            "chunked_4m".into(),
            &[(0, 1023)],
        );
        m.save_atomic(&tdir).unwrap();

        let found = mgr
            .find_compatible_chunked_manifest_by_identity(
                &lease,
                &td,
                &identity,
                Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            )
            .await
            .unwrap();
        assert!(
            found.is_none(),
            "manifest without content_sha256 must be rejected when trusted_sha256 is set"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
