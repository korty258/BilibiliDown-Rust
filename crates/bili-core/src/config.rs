use crate::error::{BiliError, Result};
use crate::fs_util::write_atomic_private;
use crate::model::{DownloadFormat, DownloadMode};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const DEFAULT_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:128.0) Gecko/20100101 Firefox/128.0";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConfig {
    pub save_path: String,
    pub ffmpeg_path: String,
    pub download_format: DownloadFormat,
    pub download_mode: DownloadMode,
    pub default_qn: u32,
    pub max_concurrent_downloads: usize,
    pub max_fail_retry: u32,
    #[serde(default = "default_multi_thread_count")]
    pub multi_thread_count: usize,
    #[serde(default = "default_multi_thread_min_mb")]
    pub multi_thread_min_file_size_mb: u64,
    pub name_format: String,
    pub clip_title_allow_null: bool,
    pub ctime_format: String,
    pub fav_time_format: String,
    pub auto_number_when_exists: bool,
    pub use_repo: bool,
    pub save_to_repo: bool,
    pub repo_definition_strict_mode: bool,
    pub video_codec_priority: Vec<u32>,
    pub audio_quality_priority: Vec<i32>,
    pub suffix_for_audio_only: String,
    pub cc_lang: String,
    pub page_size: usize,
    pub user_agent: String,
    pub proxy_url: Option<String>,
    pub allow_insecure_tls: bool,
    pub thumb_up_after_download: bool,
    #[serde(default = "default_true")]
    pub minimize_to_tray: bool,
    #[serde(default)]
    pub close_to_tray: bool,
    #[serde(default)]
    pub push_enabled: bool,
    #[serde(default)]
    pub push_webhook_url: Option<String>,
    #[serde(default = "default_true")]
    pub auto_refresh_cookie_on_startup: bool,
    #[serde(default = "default_theme")]
    pub theme: String,
    pub config_dir: String,
}

fn default_theme() -> String {
    "system".to_string()
}

fn default_multi_thread_count() -> usize {
    4
}

fn default_multi_thread_min_mb() -> u64 {
    5
}

fn default_true() -> bool {
    true
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            save_path: "./download".to_string(),
            ffmpeg_path: detect_default_ffmpeg(),
            download_format: DownloadFormat::Dash,
            download_mode: DownloadMode::All,
            default_qn: 80,
            max_concurrent_downloads: 3,
            max_fail_retry: 3,
            multi_thread_count: 4,
            multi_thread_min_file_size_mb: 5,
            name_format: "(:listName listName/)avTitle-pAv2-(:clipTitle clipTitle-)qn".to_string(),
            clip_title_allow_null: true,
            ctime_format: "%y%m%d".to_string(),
            fav_time_format: "%y%m%d".to_string(),
            auto_number_when_exists: true,
            use_repo: true,
            save_to_repo: true,
            repo_definition_strict_mode: false,
            video_codec_priority: vec![7, 12, 13], // AVC=7, HEVC=12, AV1=13
            audio_quality_priority: vec![30280, 30232, 30216, -1, 30251, 30250],
            suffix_for_audio_only: ".m4a".to_string(),
            cc_lang: "zh-CN".to_string(),
            page_size: 10,
            user_agent: DEFAULT_USER_AGENT.to_string(),
            proxy_url: None,
            allow_insecure_tls: false,
            thumb_up_after_download: false,
            minimize_to_tray: true,
            close_to_tray: false,
            push_enabled: false,
            push_webhook_url: None,
            auto_refresh_cookie_on_startup: true,
            theme: "system".to_string(),
            config_dir: "./config".to_string(),
        }
    }
}

fn detect_default_ffmpeg() -> String {
    crate::ffmpeg::resolve_ffmpeg_path("ffmpeg")
        .to_string_lossy()
        .to_string()
}

impl AppConfig {
    pub fn config_file_path(&self) -> PathBuf {
        Path::new(&self.config_dir).join("bili-rust.json")
    }

    pub fn cookies_file_path(&self) -> PathBuf {
        Path::new(&self.config_dir).join("cookies.config")
    }

    pub fn repo_file_path(&self) -> PathBuf {
        Path::new(&self.config_dir).join("repo.config")
    }

    pub fn history_file_path(&self) -> PathBuf {
        Path::new(&self.config_dir).join("history.json")
    }

    pub fn queue_file_path(&self) -> PathBuf {
        Path::new(&self.config_dir).join("queue.json")
    }

    pub fn fingerprint_file_path(&self) -> PathBuf {
        Path::new(&self.config_dir).join("fingerprint.config")
    }

    pub fn load_or_default(config_dir: impl AsRef<Path>) -> Result<Self> {
        Self::load_or_default_with_save_dir(config_dir, None)
    }

    pub fn load_or_default_with_save_dir(
        config_dir: impl AsRef<Path>,
        default_save_dir: Option<&Path>,
    ) -> Result<Self> {
        let dir = config_dir.as_ref();
        let json_path = dir.join("bili-rust.json");
        if json_path.exists() {
            let content = fs::read_to_string(&json_path)?;
            match serde_json::from_str::<AppConfig>(&content) {
                Ok(mut cfg) => {
                    cfg.config_dir = dir.to_string_lossy().to_string();
                    return Ok(cfg);
                }
                Err(err) => {
                    let ts = chrono::Utc::now().timestamp();
                    let backup = dir.join(format!("bili-rust.json.corrupt.{ts}"));
                    let _ = fs::copy(&json_path, &backup);
                    tracing::error!(
                        "Corrupted config '{}': {err}. Backed up to '{}' and falling back to defaults.",
                        json_path.display(),
                        backup.display()
                    );
                }
            }
        }

        let mut cfg = AppConfig {
            config_dir: dir.to_string_lossy().to_string(),
            ..AppConfig::default()
        };
        if let Some(save_dir) = default_save_dir {
            cfg.save_path = save_dir.to_string_lossy().to_string();
        }

        let legacy_path = dir.join("app.config");
        if legacy_path.exists() {
            if let Ok(content) = fs::read_to_string(&legacy_path) {
                cfg.apply_legacy_properties(&content);
            }
        }
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        if self.save_path.trim().is_empty() {
            return Err(BiliError::Config("保存路径 save_path 不能为空".into()));
        }
        if self.max_concurrent_downloads < 1 {
            return Err(BiliError::Config(
                "最大并发下载数 max_concurrent_downloads 必须 >= 1".into(),
            ));
        }
        if self.page_size < 1 {
            return Err(BiliError::Config("分页大小 page_size 必须 >= 1".into()));
        }
        if !is_valid_audio_suffix(&self.suffix_for_audio_only) {
            return Err(BiliError::Config(format!(
                "无效的音频后缀 suffix_for_audio_only '{}': 必须匹配 ^\\.[A-Za-z0-9]{{1,8}}$",
                self.suffix_for_audio_only
            )));
        }
        if let Some(ref proxy) = self.proxy_url {
            let trimmed = proxy.trim();
            if !trimmed.is_empty() {
                reqwest::Proxy::all(trimmed).map_err(|e| {
                    let safe = crate::client::sanitize_url_for_log(trimmed);
                    let safe_err = crate::client::sanitize_error_text(&e.to_string());
                    BiliError::Config(format!("无效的代理地址 '{safe}': {safe_err}"))
                })?;
            }
        }
        if self.push_enabled {
            if let Some(ref webhook) = self.push_webhook_url {
                let trimmed = webhook.trim();
                if !trimmed.is_empty() {
                    crate::notifier::validate_webhook_url(trimmed)?;
                }
            }
        }
        Ok(())
    }

    pub fn save(&self) -> Result<()> {
        self.validate()?;
        let content = serde_json::to_string_pretty(self)?;
        write_atomic_private(&self.config_file_path(), content.as_bytes())
    }

    /// Parse legacy Java key=value `app.config` properties and apply supported keys.
    pub fn apply_legacy_properties(&mut self, content: &str) {
        let mut map = HashMap::new();
        for raw_line in content.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                map.insert(k.trim().to_string(), v.trim().to_string());
            }
        }

        if let Some(v) = map.get("bilibili.savePath") {
            self.save_path = v.clone();
        }
        if let Some(v) = map.get("bilibili.ffmpegPath") {
            self.ffmpeg_path = v.clone();
        }
        if let Some(v) = map
            .get("bilibili.format")
            .and_then(|s| s.parse::<u8>().ok())
        {
            self.download_format = DownloadFormat::from_code(v);
        }
        if let Some(v) = map
            .get("bilibili.dash.download.mode")
            .and_then(|s| s.parse::<u8>().ok())
        {
            self.download_mode = DownloadMode::from_code(v);
        }
        if let Some(v) = map
            .get("bilibili.download.poolSize")
            .and_then(|s| s.parse::<usize>().ok())
        {
            self.max_concurrent_downloads = v.max(1);
        }
        if let Some(v) = map
            .get("bilibili.download.maxFailRetry")
            .and_then(|s| s.parse::<u32>().ok())
        {
            self.max_fail_retry = v;
        }
        if let Some(v) = map
            .get("bilibili.download.multiThread.count")
            .and_then(|s| s.parse::<usize>().ok())
        {
            self.multi_thread_count = v;
        }
        if let Some(v) = map
            .get("bilibili.download.multiThread.minFileSize")
            .and_then(|s| s.parse::<u64>().ok())
        {
            self.multi_thread_min_file_size_mb = v;
        }
        if let Some(v) = map.get("bilibili.name.format") {
            self.name_format = v.clone();
        }
        if let Some(v) = map.get("bilibili.name.date.cTime.pattern") {
            self.ctime_format = java_date_pattern_to_strftime(v);
        }
        if let Some(v) = map.get("bilibili.name.date.favTime.pattern") {
            self.fav_time_format = java_date_pattern_to_strftime(v);
        }
        if let Some(v) = map.get("bilibili.repo") {
            self.use_repo = v.eq_ignore_ascii_case("on") || v.eq_ignore_ascii_case("true");
        }
        if let Some(v) = map.get("bilibili.repo.save") {
            self.save_to_repo = v.eq_ignore_ascii_case("on") || v.eq_ignore_ascii_case("true");
        }
        if let Some(v) = map.get("bilibili.repo.definitionStrictMode") {
            self.repo_definition_strict_mode =
                v.eq_ignore_ascii_case("on") || v.eq_ignore_ascii_case("true");
        }
        if let Some(v) = map
            .get("bilibili.pageSize")
            .and_then(|s| s.parse::<usize>().ok())
        {
            self.page_size = v.max(1);
        }
        if let Some(v) = map.get("bilibili.userAgent.pc") {
            if !v.is_empty() {
                self.user_agent = v.clone();
            }
        }
        if let Some(v) = map.get("bilibili.cc.lang") {
            self.cc_lang = v.clone();
        }
        if let Some(v) = map.get("bilibili.https.allowInsecure") {
            self.allow_insecure_tls = v.eq_ignore_ascii_case("true");
        }
        if let Some(v) = map.get("bilibili.download.thumbUp") {
            self.thumb_up_after_download = v.eq_ignore_ascii_case("true");
        }
        if let (Some(host), Some(port)) = (map.get("proxyHost"), map.get("proxyPort")) {
            if !host.is_empty() && !port.is_empty() {
                self.proxy_url = Some(format!("http://{host}:{port}"));
            }
        }
    }
}

fn is_valid_audio_suffix(s: &str) -> bool {
    let bytes = s.as_bytes();
    (2..=9).contains(&bytes.len())
        && bytes[0] == b'.'
        && bytes[1..].iter().all(|b| b.is_ascii_alphanumeric())
}

/// Convert common Java SimpleDateFormat tokens to chrono `strftime` format.
pub fn java_date_pattern_to_strftime(pattern: &str) -> String {
    pattern
        .replace("yyyy", "%Y")
        .replace("yy", "%y")
        .replace("MM", "%m")
        .replace("dd", "%d")
        .replace("HH", "%H")
        .replace("mm", "%M")
        .replace("ss", "%S")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_legacy_app_config() {
        let sample = r#"
            # Comment
            bilibili.savePath = ./my_downloads/
            bilibili.download.poolSize = 4
            bilibili.format = 0
            bilibili.repo = off
            bilibili.name.date.cTime.pattern = yyyy-MM-dd HH-mm-ss
            bilibili.name.format = UpName/avTitle-pAv2-qn
        "#;
        let mut cfg = AppConfig::default();
        cfg.apply_legacy_properties(sample);
        assert_eq!(cfg.save_path, "./my_downloads/");
        assert_eq!(cfg.max_concurrent_downloads, 4);
        assert!(!cfg.use_repo);
        assert_eq!(cfg.ctime_format, "%Y-%m-%d %H-%M-%S");
        assert_eq!(cfg.name_format, "UpName/avTitle-pAv2-qn");
    }
}
