use crate::config::AppConfig;
use crate::error::{BiliError, Result};
use crate::model::{
    DownloadFormat, DownloadMode, DownloadRequest, DownloadTaskSnapshot, TaskStatus,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::{broadcast, watch, Notify};

use super::output::WorkspaceLease;

pub(crate) type TaskId = String;
pub(crate) type Generation = u64;

pub(crate) const PERSISTED_QUEUE_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PersistedQueueFile {
    pub version: u32,
    pub entries: Vec<PersistedQueueEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PersistedQueueEntry {
    pub task_id: String,
    pub request: DownloadRequest,
    pub frozen: FrozenRequestParams,
    pub title: String,
    pub real_qn: u32,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub progress: f64,
    pub notice: Option<String>,
    pub was_paused: bool,
    #[serde(default)]
    pub published_main: Option<PublishedMainCheckpoint>,
}

/// Durable checkpoint recorded after the main output has been publicly exported
/// but before sidecar downloads / final bookkeeping settle the task.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PublishedMainCheckpoint {
    pub output_path: String,
    #[serde(default)]
    pub content_uri: Option<String>,
    pub file_size: u64,
    pub real_qn: u32,
    pub staging_base: PathBuf,
    #[serde(default = "default_checkpoint_finalized")]
    pub finalized: bool,
}

fn default_checkpoint_finalized() -> bool {
    true
}

/// Load persisted unfinished/paused queue entries from `path`.
/// A missing file yields an empty list; malformed JSON or unsupported versions are
/// backed up to `queue.json.corrupt.<unix_ms>` and treated as an empty queue so startup
/// is never blocked.
pub(crate) fn load_persisted_queue(path: &Path) -> Result<Vec<PersistedQueueEntry>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let content = fs::read_to_string(path)?;
    if content.trim().is_empty() {
        return Ok(Vec::new());
    }
    match serde_json::from_str::<PersistedQueueFile>(&content) {
        Ok(file) if file.version == PERSISTED_QUEUE_VERSION => Ok(file.entries),
        Ok(file) => {
            backup_corrupt_queue(path, &format!("unsupported version {}", file.version));
            Ok(Vec::new())
        }
        Err(err) => {
            backup_corrupt_queue(path, &err.to_string());
            Ok(Vec::new())
        }
    }
}

pub(crate) fn save_persisted_queue(path: &Path, entries: &[PersistedQueueEntry]) -> Result<()> {
    let file = PersistedQueueFile {
        version: PERSISTED_QUEUE_VERSION,
        entries: entries.to_vec(),
    };
    let json = serde_json::to_string_pretty(&file)?;
    crate::fs_util::write_atomic(path, json.as_bytes())
}

fn backup_corrupt_queue(path: &Path, reason: &str) {
    let ts = Utc::now().timestamp_millis();
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("queue.json");
    let backup_path = path.with_file_name(format!("{file_name}.corrupt.{ts}"));
    let _ = fs::copy(path, &backup_path);
    tracing::error!(
        "Corrupted download queue file at '{}': {reason}. Backed up to '{}'",
        path.display(),
        backup_path.display()
    );
}

/// Internal lifecycle phase strictly separating active work, draining stops, commit, and settlement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TaskPhase {
    Running,
    Pausing,
    Cancelling,
    Committing,
    Settled,
}

/// Effective parameters frozen at enqueue time so waiting in queue never desyncs snapshot & execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FrozenRequestParams {
    pub save_root: PathBuf,
    pub request_digest: String,
    pub owners_key: String,
    pub effective_mode: DownloadMode,
    pub effective_format: DownloadFormat,
    pub name_format: String,
    pub clip_title_allow_null: bool,
    pub ctime_format: String,
    pub fav_time_format: String,
    pub auto_number_when_exists: bool,
    pub suffix_for_audio_only: String,
}

impl FrozenRequestParams {
    pub(crate) fn from_request(req: &DownloadRequest, cfg: &AppConfig) -> Self {
        let effective_mode = req.mode.unwrap_or(cfg.download_mode);
        let effective_format = if effective_mode != DownloadMode::All {
            DownloadFormat::Dash
        } else {
            req.format.unwrap_or(cfg.download_format)
        };
        let resource_kind = super::output::resource_kind_for(req);
        let save_root = PathBuf::from(&cfg.save_path);
        let canonical_root_id = super::output::canonical_root_id(&save_root);
        let request_digest = super::output::compute_request_digest(
            &req.clip.av_id,
            req.clip.cid,
            req.clip.page,
            &resource_kind,
            req.qn,
            effective_mode,
            effective_format,
        );
        let owners_key = format!("{canonical_root_id}\0{request_digest}");
        Self {
            save_root,
            request_digest,
            owners_key,
            effective_mode,
            effective_format,
            name_format: cfg.name_format.clone(),
            clip_title_allow_null: cfg.clip_title_allow_null,
            ctime_format: cfg.ctime_format.clone(),
            fav_time_format: cfg.fav_time_format.clone(),
            auto_number_when_exists: cfg.auto_number_when_exists,
            suffix_for_audio_only: cfg.suffix_for_audio_only.clone(),
        }
    }

    pub(crate) fn apply_to_config(&self, cfg: &AppConfig) -> AppConfig {
        let mut out = cfg.clone();
        out.save_path = self.save_root.to_string_lossy().to_string();
        out.download_mode = self.effective_mode;
        out.download_format = self.effective_format;
        out.name_format = self.name_format.clone();
        out.clip_title_allow_null = self.clip_title_allow_null;
        out.ctime_format = self.ctime_format.clone();
        out.fav_time_format = self.fav_time_format.clone();
        out.auto_number_when_exists = self.auto_number_when_exists;
        out.suffix_for_audio_only = self.suffix_for_audio_only.clone();
        out
    }
}

/// Per-generation control and completion signaling.
#[derive(Clone)]
pub(crate) struct ActiveControl {
    pub signal: TaskSignal,
    pub settled_tx: Arc<watch::Sender<Option<DownloadTaskSnapshot>>>,
    pub settled_rx: watch::Receiver<Option<DownloadTaskSnapshot>>,
}

impl ActiveControl {
    pub(crate) fn new(signal: TaskSignal) -> Self {
        let (tx, rx) = watch::channel(None);
        Self {
            signal,
            settled_tx: Arc::new(tx),
            settled_rx: rx,
        }
    }

    pub(crate) fn new_settled(snapshot: DownloadTaskSnapshot) -> Self {
        let (tx, rx) = watch::channel(Some(snapshot));
        Self {
            signal: TaskSignal::new(),
            settled_tx: Arc::new(tx),
            settled_rx: rx,
        }
    }

    pub(crate) fn notify_settled(&self, snapshot: DownloadTaskSnapshot) {
        let _ = self.settled_tx.send(Some(snapshot));
    }
}

/// Single authoritative entry managed inside `QueueState`.
pub(crate) struct TaskEntry {
    pub snapshot: DownloadTaskSnapshot,
    pub request: DownloadRequest,
    pub frozen: FrozenRequestParams,
    pub generation: Generation,
    pub phase: TaskPhase,
    pub control: ActiveControl,
    /// Cross-process workspace lease kept alive while active OR paused.
    pub workspace: Option<Arc<WorkspaceLease>>,
    /// Key held in `QueueState::owners` iff this entry currently owns the logical request.
    pub owner_key: Option<String>,
    /// True while an executor or cleanup task is actively draining this generation.
    pub has_executor: bool,
    /// Publicly exported main output checkpoint for crash recovery across sidecars.
    pub published_main: Option<PublishedMainCheckpoint>,
}

/// Unified queue state protected by ONE `RwLock`, eliminating AB-BA lock inversion.
///
/// Invariants (maintained on every write-lock acquisition):
/// - `order` contains each `TaskId` at most once and matches the exact key set of `entries`.
/// - Every `(k, id)` in `owners` references an existing entry whose `owner_key == Some(k)`
///   and which is either non-settled or `Paused`.
/// - No async `.await`, file I/O, network I/O, FFmpeg wait, or external lock is ever
///   performed while holding this lock.
#[derive(Default)]
pub(crate) struct QueueState {
    pub order: Vec<TaskId>,
    pub entries: HashMap<TaskId, TaskEntry>,
    pub owners: HashMap<String, TaskId>,
}

impl QueueState {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn emit(
        events_tx: &broadcast::Sender<DownloadTaskSnapshot>,
        snap: &DownloadTaskSnapshot,
    ) {
        let _ = events_tx.send(snap.clone());
    }

    pub(crate) fn release_owner(&mut self, task_id: &str) {
        if let Some(entry) = self.entries.get_mut(task_id) {
            if let Some(key) = entry.owner_key.take() {
                if self.owners.get(&key).map(String::as_str) == Some(task_id) {
                    self.owners.remove(&key);
                }
            }
        }
    }

    pub(crate) fn clear_finished(&mut self) -> usize {
        let mut removed = 0usize;
        let entries = &mut self.entries;
        let owners = &mut self.owners;
        self.order.retain(|id| {
            let keep = entries
                .get(id)
                .map(|e| e.phase != TaskPhase::Settled || e.snapshot.status == TaskStatus::Paused)
                .unwrap_or(false);
            if !keep {
                if let Some(e) = entries.remove(id) {
                    if let Some(key) = e.owner_key {
                        if owners.get(&key).map(String::as_str) == Some(id.as_str()) {
                            owners.remove(&key);
                        }
                    }
                    removed += 1;
                }
            }
            keep
        });
        removed
    }

    #[cfg(test)]
    pub(crate) fn assert_invariants(&self) {
        let mut seen = std::collections::HashSet::new();
        for id in &self.order {
            assert!(seen.insert(id.clone()), "duplicate id in order: {id}");
            assert!(self.entries.contains_key(id), "dangling id in order: {id}");
        }
        assert_eq!(
            self.order.len(),
            self.entries.len(),
            "order and entries length mismatch"
        );
        for (id, entry) in &self.entries {
            if let Some(ref k) = entry.owner_key {
                assert_eq!(
                    self.owners.get(k).map(String::as_str),
                    Some(id.as_str()),
                    "owner mismatch for task {id}"
                );
                assert!(
                    entry.phase != TaskPhase::Settled
                        || entry.snapshot.status == TaskStatus::Paused,
                    "settled non-paused task {id} still holds owner key"
                );
            }
        }
        for (k, id) in &self.owners {
            let entry = self
                .entries
                .get(id)
                .unwrap_or_else(|| panic!("dangling owner {k} -> {id}"));
            assert_eq!(
                entry.owner_key.as_deref(),
                Some(k.as_str()),
                "owner back-reference mismatch for {k} -> {id}"
            );
        }
    }
}

pub(crate) struct DynamicConcurrency {
    limit: AtomicUsize,
    active: AtomicUsize,
    notify: Notify,
}

pub(crate) struct ConcurrencyPermit {
    limiter: Arc<DynamicConcurrency>,
}

impl Drop for ConcurrencyPermit {
    fn drop(&mut self) {
        self.limiter.active.fetch_sub(1, Ordering::AcqRel);
        self.limiter.notify.notify_waiters();
    }
}

impl DynamicConcurrency {
    pub(crate) fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit: AtomicUsize::new(limit.max(1)),
            active: AtomicUsize::new(0),
            notify: Notify::new(),
        })
    }

    pub(crate) fn set_limit(&self, new_limit: usize) {
        self.limit.store(new_limit.max(1), Ordering::Release);
        self.notify.notify_waiters();
    }

    #[cfg(test)]
    pub(crate) fn active_count(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }

    pub(crate) async fn acquire(self: &Arc<Self>) -> ConcurrencyPermit {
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
    pub(crate) wake: Arc<Notify>,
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

    pub(crate) fn same_instance(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.cancelled, &other.cancelled)
    }

    pub(crate) fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(BiliError::Cancelled)
        } else if self.is_paused() {
            Err(BiliError::Paused)
        } else {
            Ok(())
        }
    }

    pub async fn wait_cancelled(&self) -> BiliError {
        loop {
            if self.is_cancelled() {
                return BiliError::Cancelled;
            }
            let notified = self.wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_cancelled() {
                return BiliError::Cancelled;
            }
            notified.await;
        }
    }

    pub(crate) async fn race<T, F: Future<Output = T>>(&self, fut: F) -> Result<T> {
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
pub(crate) struct WorkerStop {
    pub signal: TaskSignal,
    peer_failed: Arc<AtomicBool>,
    peer_wake: Arc<Notify>,
}

impl WorkerStop {
    pub(crate) fn new(signal: TaskSignal) -> Self {
        Self {
            signal,
            peer_failed: Arc::new(AtomicBool::new(false)),
            peer_wake: Arc::new(Notify::new()),
        }
    }

    pub(crate) fn abort_peers(&self) {
        self.peer_failed.store(true, Ordering::SeqCst);
        self.peer_wake.notify_waiters();
    }

    pub(crate) fn check(&self) -> Result<()> {
        self.signal.check()?;
        if self.peer_failed.load(Ordering::SeqCst) {
            return Err(BiliError::Other(
                "Aborted because another segment failed".into(),
            ));
        }
        Ok(())
    }

    pub(crate) async fn race<T, F: Future<Output = T>>(&self, fut: F) -> Result<T> {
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
