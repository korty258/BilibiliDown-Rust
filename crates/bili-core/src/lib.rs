pub mod auth;
pub mod batch;
pub mod client;
pub mod config;
pub mod convert;
pub mod danmuku;
pub mod downloader;
pub mod error;
pub mod ffmpeg;
pub mod fs_util;
pub mod history;
pub mod model;
pub mod naming;
pub mod notifier;
pub mod parsers;
pub mod platform;
pub mod repo;
pub mod wbi;

use crate::batch::{BatchRunReport, DEFAULT_BATCH_TEMPLATE};
use crate::client::BiliClient;
use crate::config::AppConfig;
use crate::downloader::DownloadManager;
use crate::error::Result;
use crate::history::{DownloadHistory, DownloadHistoryEntry};
use crate::model::{
    CookieRefreshResult, DownloadMode, DownloadRequest, DownloadTaskSnapshot, QrLoginSession,
    QrPollStatus, UserInfo, VideoInfo,
};
use crate::platform::{DesktopPlatform, DownloadPlatform};
use crate::repo::DownloadRepo;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{broadcast, RwLock};

/// High-level facade combining HTTP client, auth, parsers, repo, history, config, batch, notifier, and download manager.
#[derive(Clone)]
pub struct BiliEngine {
    pub config: Arc<RwLock<AppConfig>>,
    pub client: BiliClient,
    pub repo: Arc<RwLock<DownloadRepo>>,
    pub history: Arc<RwLock<DownloadHistory>>,
    pub downloads: DownloadManager,
    config_update_lock: Arc<tokio::sync::Mutex<()>>,
}

impl BiliEngine {
    pub async fn init(config_dir: impl AsRef<Path>) -> Result<Self> {
        Self::init_with_defaults(config_dir, None).await
    }

    pub async fn init_with_defaults(
        config_dir: impl AsRef<Path>,
        default_save_dir: Option<&Path>,
    ) -> Result<Self> {
        Self::init_with_platform(
            config_dir.as_ref().to_path_buf(),
            default_save_dir.map(Path::to_path_buf),
            Arc::new(DesktopPlatform),
        )
        .await
    }

    pub async fn init_with_platform(
        config_dir: PathBuf,
        default_save_dir: Option<PathBuf>,
        platform: Arc<dyn DownloadPlatform>,
    ) -> Result<Self> {
        let cfg =
            AppConfig::load_or_default_with_save_dir(&config_dir, default_save_dir.as_deref())?;
        let max_concurrent = cfg.max_concurrent_downloads;
        let repo_path = cfg.repo_file_path();
        let history_path = cfg.history_file_path();
        let strict = cfg.repo_definition_strict_mode;

        let config_arc = Arc::new(RwLock::new(cfg.clone()));
        let client = BiliClient::new(config_arc.clone(), &cfg)?;
        let _ = client.load_persisted_cookies().await;

        let repo = Arc::new(RwLock::new(DownloadRepo::open(repo_path, strict)?));
        let history = Arc::new(RwLock::new(DownloadHistory::open(history_path)?));
        let downloads = DownloadManager::new_with_platform(
            client.clone(),
            config_arc.clone(),
            repo.clone(),
            history.clone(),
            max_concurrent,
            platform,
        );
        if let Err(err) = downloads.enable_persistence(cfg.queue_file_path()).await {
            eprintln!("Warning: failed to restore persisted download queue: {err}");
        }

        Ok(Self {
            config: config_arc,
            client,
            repo,
            history,
            downloads,
            config_update_lock: Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    pub async fn get_config(&self) -> AppConfig {
        self.config.read().await.clone()
    }

    pub async fn update_config(&self, new_cfg: AppConfig) -> Result<AppConfig> {
        let _update_guard = self.config_update_lock.lock().await;
        new_cfg.validate()?;
        let prev_cfg = self.config.read().await.clone();
        let need_repo_reload = prev_cfg.repo_file_path() != new_cfg.repo_file_path()
            || prev_cfg.repo_definition_strict_mode != new_cfg.repo_definition_strict_mode;

        // Pre-validate/build HTTP clients BEFORE persisting or mutating memory.
        let prepared_clients = self.client.prepare_http_clients(&new_cfg)?;
        if need_repo_reload {
            // Hold repo write lock across reload + persist + swap so concurrent completed downloads
            // cannot race against the reloaded repo snapshot.
            let mut repo_guard = self.repo.write().await;
            let repo_path = new_cfg.repo_file_path();
            let strict = new_cfg.repo_definition_strict_mode;
            let new_repo =
                tokio::task::spawn_blocking(move || DownloadRepo::open(repo_path, strict))
                    .await
                    .map_err(|e| error::BiliError::Other(format!("重载去重库任务异常: {e}")))??;

            let cfg_to_save = new_cfg.clone();
            tokio::task::spawn_blocking(move || cfg_to_save.save())
                .await
                .map_err(|e| error::BiliError::Other(format!("保存配置任务异常: {e}")))??;

            let mut cfg_guard = self.config.write().await;
            *repo_guard = new_repo;
            self.client.install_http_clients(prepared_clients);
            *cfg_guard = new_cfg.clone();
        } else {
            let cfg_to_save = new_cfg.clone();
            tokio::task::spawn_blocking(move || cfg_to_save.save())
                .await
                .map_err(|e| error::BiliError::Other(format!("保存配置任务异常: {e}")))??;

            let mut cfg_guard = self.config.write().await;
            self.client.install_http_clients(prepared_clients);
            *cfg_guard = new_cfg.clone();
        }
        self.downloads
            .set_max_concurrent(new_cfg.max_concurrent_downloads);
        Ok(new_cfg)
    }

    pub async fn parse(&self, input: &str, page: u32) -> Result<VideoInfo> {
        parsers::parse_input(&self.client, input, page).await
    }

    pub async fn enqueue_download(&self, req: DownloadRequest) -> DownloadTaskSnapshot {
        self.downloads.enqueue(req).await
    }

    pub async fn enqueue_download_or_resume_paused(
        &self,
        req: DownloadRequest,
    ) -> DownloadTaskSnapshot {
        self.downloads.enqueue_or_resume_paused(req).await
    }

    pub async fn download_and_wait(&self, req: DownloadRequest) -> Result<DownloadTaskSnapshot> {
        self.downloads.download_and_wait(req).await
    }

    pub async fn run_exclusive_save_root_cleanup<F, T>(
        &self,
        save_root: &Path,
        clean_fn: F,
    ) -> Result<T>
    where
        F: FnOnce(&Path) -> T + Send + 'static,
        T: Send + 'static,
    {
        self.downloads
            .run_exclusive_save_root_cleanup(save_root, clean_fn)
            .await
    }

    pub async fn list_tasks(&self) -> Vec<DownloadTaskSnapshot> {
        self.downloads.list_tasks().await
    }

    pub async fn pause_task(&self, task_id: &str) -> bool {
        self.downloads.pause_task(task_id).await
    }

    pub async fn resume_or_retry_task(&self, task_id: &str) -> bool {
        self.downloads.resume_or_retry_task(task_id).await
    }

    pub async fn cancel_task(&self, task_id: &str) -> bool {
        self.downloads.cancel_task(task_id).await
    }

    pub async fn pause_all_tasks(&self) -> usize {
        self.downloads.pause_all_tasks().await
    }

    pub async fn resume_or_retry_all_tasks(&self) -> usize {
        self.downloads.resume_or_retry_all_tasks().await
    }

    pub async fn cancel_all_tasks(&self) -> usize {
        self.downloads.cancel_all_tasks().await
    }

    pub async fn clear_finished_tasks(&self) {
        self.downloads.clear_finished().await
    }

    pub fn subscribe_downloads(&self) -> broadcast::Receiver<DownloadTaskSnapshot> {
        self.downloads.subscribe()
    }

    pub async fn get_user_info(&self) -> Result<Option<UserInfo>> {
        self.client.get_user_info().await
    }

    pub async fn generate_qr_login(&self) -> Result<QrLoginSession> {
        auth::generate_qr_login(&self.client).await
    }

    pub async fn poll_qr_login(&self, qrcode_key: &str) -> Result<QrPollStatus> {
        auth::poll_qr_login(&self.client, qrcode_key).await
    }

    pub async fn set_cookies(&self, cookie_str: &str) -> Result<Option<UserInfo>> {
        // Record session epoch before network probe so a concurrent logout/login/refresh
        // cannot be overwritten by a slow probe response.
        let start_epoch = self.client.session_epoch();
        // Validate against an isolated ephemeral client FIRST so invalid cookies never
        // overwrite an existing valid session on disk or in memory.
        let cfg = self.config.read().await.clone();
        let probe_client = BiliClient::new_ephemeral_with_cookies(&cfg, cookie_str).await?;
        let user = probe_client.get_user_info().await?;
        if user.is_some() {
            let _session_guard = self.client.lock_session().await;
            if self.client.session_epoch() != start_epoch {
                return Err(error::BiliError::Auth(
                    "登录会话已变更，请重新提交 Cookie".into(),
                ));
            }
            self.client.set_cookie_string(cookie_str, None).await?;
            self.client.bump_session_epoch();
        }
        Ok(user)
    }

    pub async fn check_and_refresh_cookie(&self, force: bool) -> Result<CookieRefreshResult> {
        auth::check_and_refresh_cookie(&self.client, force).await
    }

    pub async fn logout(&self) -> Result<()> {
        self.client.logout().await
    }

    pub async fn check_ffmpeg(&self) -> Result<String> {
        let path = self.config.read().await.ffmpeg_path.clone();
        ffmpeg::check_ffmpeg(&path).await
    }

    pub async fn repo_count(&self) -> usize {
        self.repo.read().await.count()
    }

    pub async fn list_history(&self, keyword: Option<&str>) -> Vec<DownloadHistoryEntry> {
        self.history.read().await.list(keyword)
    }

    pub async fn delete_history_entry(&self, id: &str, also_remove_repo: bool) -> Result<bool> {
        let hist_guard = self.history.clone().read_owned().await;
        let id_owned = id.to_string();
        let removed = tokio::task::spawn_blocking(move || hist_guard.remove(&id_owned))
            .await
            .map_err(|e| error::BiliError::Other(format!("删除历史记录任务异常: {e}")))??;
        if let Some(entry) = removed {
            if also_remove_repo {
                let rec = DownloadRepo::make_record(&entry.av_id, entry.qn, entry.page);
                let repo_guard = self.repo.clone().read_owned().await;
                let _ = tokio::task::spawn_blocking(move || repo_guard.remove_record(&rec)).await;
            }
            return Ok(true);
        }
        Ok(false)
    }

    pub async fn clear_history(&self, also_clear_repo: bool) -> Result<()> {
        let hist_guard = self.history.clone().read_owned().await;
        tokio::task::spawn_blocking(move || hist_guard.clear())
            .await
            .map_err(|e| error::BiliError::Other(format!("清空历史记录任务异常: {e}")))??;
        if also_clear_repo {
            let repo_guard = self.repo.clone().read_owned().await;
            tokio::task::spawn_blocking(move || repo_guard.clear())
                .await
                .map_err(|e| error::BiliError::Other(format!("清空去重库任务异常: {e}")))??;
        }
        Ok(())
    }

    pub async fn batch_config_path(&self) -> PathBuf {
        Path::new(&self.config.read().await.config_dir).join("batchDownload.config")
    }

    pub async fn load_batch_config_text(&self) -> Result<String> {
        let path = self.batch_config_path().await;
        if path.exists() {
            Ok(std::fs::read_to_string(path)?)
        } else {
            Ok(DEFAULT_BATCH_TEMPLATE.to_string())
        }
    }

    pub async fn save_batch_config_text(&self, content: &str) -> Result<()> {
        let path = self.batch_config_path().await;
        fs_util::write_atomic(&path, content.as_bytes())?;
        Ok(())
    }

    pub async fn run_batch(
        &self,
        content: &str,
        default_qn: Option<u32>,
        default_mode: Option<DownloadMode>,
    ) -> Result<BatchRunReport> {
        batch::run_batch_config(self, content, default_qn, default_mode, false).await
    }

    pub async fn run_batch_resumable(
        &self,
        content: &str,
        default_qn: Option<u32>,
        default_mode: Option<DownloadMode>,
    ) -> Result<BatchRunReport> {
        batch::run_batch_config(self, content, default_qn, default_mode, true).await
    }

    pub async fn test_webhook(&self, webhook_url: &str) -> Result<()> {
        let proxy_url = self.config.read().await.proxy_url.clone();
        let http = notifier::build_webhook_client(proxy_url.as_deref())?;
        notifier::send_webhook(
            &http,
            webhook_url,
            "BilibiliDown Rust 推送测试",
            "Webhook 连接正常！下载完成后将自动发送通知到此渠道。",
        )
        .await
    }
}

/// Render a compact UTF-8 block QR code suitable for terminal display.
pub fn qrcode_ascii(data: &str) -> Result<String> {
    let code = qrcode::QrCode::new(data.as_bytes())
        .map_err(|e| error::BiliError::Auth(format!("Failed to build QR code: {e}")))?;
    Ok(code
        .render::<qrcode::render::unicode::Dense1x2>()
        .quiet_zone(true)
        .build())
}
