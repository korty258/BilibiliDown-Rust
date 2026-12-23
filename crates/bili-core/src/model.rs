use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Supported Bilibili video & extra stream quality IDs (matches Java `VideoQualityEnum`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VideoQuality {
    Q8K = 127,
    DolbyVision = 126,
    HDR = 125,
    Q4K = 120,
    Q1080P60 = 116,
    Q1080PPlus = 112,
    Q1080P = 80,
    Q720P60 = 74,
    Q720P = 64,
    Q480P = 32,
    Q360P = 16,
    SubtitleCC = 800,
    Danmaku = 801,
}

/// Official Bilibili access tier required for a quality level (per bilibili-API-collect).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QualityRequirement {
    /// Available without login (360P/480P, Danmaku, standard audio)
    Guest,
    /// Requires Bilibili login (720P, 720P60, 1080P, CC subtitle; 64/80 may partially work via try_look=1)
    Login,
    /// Requires Bilibili Big VIP (1080P+, 1080P60, 4K, HDR, Dolby Vision, 8K, FLAC audio)
    Vip,
}

impl VideoQuality {
    pub fn qn(self) -> u32 {
        self as u32
    }

    /// Official permission tier required for a given `qn`.
    pub fn requirement(qn: u32) -> QualityRequirement {
        match qn {
            112 | 116 | 120 | 125 | 126 | 127 | 3 => QualityRequirement::Vip,
            64 | 74 | 80 | 800 => QualityRequirement::Login,
            _ => QualityRequirement::Guest,
        }
    }

    pub fn from_qn(qn: u32) -> Option<Self> {
        match qn {
            127 => Some(Self::Q8K),
            126 => Some(Self::DolbyVision),
            125 => Some(Self::HDR),
            120 => Some(Self::Q4K),
            116 => Some(Self::Q1080P60),
            112 => Some(Self::Q1080PPlus),
            80 => Some(Self::Q1080P),
            74 => Some(Self::Q720P60),
            64 => Some(Self::Q720P),
            32 => Some(Self::Q480P),
            16 => Some(Self::Q360P),
            800 => Some(Self::SubtitleCC),
            801 => Some(Self::Danmaku),
            _ => None,
        }
    }

    pub fn description(qn: u32) -> &'static str {
        match qn {
            127 => "超高清 8K",
            126 => "杜比视界",
            125 => "真彩 HDR",
            120 => "超清 4K",
            116 => "高清 1080P60",
            112 => "高清 1080P+",
            80 => "高清 1080P",
            74 => "高清 720P60",
            64 => "高清 720P",
            32 => "清晰 480P",
            16 => "流畅 360P",
            800 => "CC 字幕",
            801 => "弹幕 (ASS)",
            3 => "FLAC 无损音频",
            2 => "高音质 320K",
            1 => "标准 192K",
            0 => "流畅 128K",
            _ => "未知清晰度",
        }
    }
}

/// Preferred download format (matches `bilibili.format`: 0=DASH/M4S, 1=FLV, 2=MP4 direct).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum DownloadFormat {
    #[default]
    Dash = 0,
    Flv = 1,
    Mp4 = 2,
}

impl DownloadFormat {
    pub fn from_code(code: u8) -> Self {
        match code {
            1 => Self::Flv,
            2 => Self::Mp4,
            _ => Self::Dash,
        }
    }

    pub fn code(self) -> u8 {
        self as u8
    }
}

/// DASH stream selection mode (matches `DownloadModeEnum`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DownloadMode {
    #[default]
    All = 0,
    VideoOnly = 1,
    AudioOnly = 2,
}

impl DownloadMode {
    pub fn from_code(code: u8) -> Self {
        match code {
            1 => Self::VideoOnly,
            2 => Self::AudioOnly,
            _ => Self::All,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserInfo {
    pub uid: u64,
    pub name: String,
    pub face: String,
    pub is_vip: bool,
    pub vip_label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QrLoginSession {
    pub qrcode_key: String,
    pub url: String,
    pub qr_svg: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum QrPollStatus {
    Waiting,
    Scanned,
    Expired,
    Success { user: UserInfo },
    Error { code: i64, message: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CookieRefreshResult {
    NotLoggedIn,
    NoRefreshToken,
    NotNeeded,
    Refreshed { user: UserInfo },
    Failed { reason: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityOption {
    pub qn: u32,
    pub label: String,
    pub requirement: QualityRequirement,
    /// `Some(true)` if the current session actually received a playable stream for this qn;
    /// `Some(false)` if advertised in `accept_quality` but locked for the current account;
    /// `None` if not probed yet (e.g. paginated batch list).
    #[serde(default)]
    pub available_now: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipInfo {
    pub av_id: String,
    pub cid: u64,
    pub av_title: String,
    pub title: String,
    pub page: u32,
    pub remark: u32,
    pub pic_preview: String,
    pub up_name: String,
    pub up_id: String,
    pub list_name: Option<String>,
    pub list_owner_name: Option<String>,
    pub list_owner_id: Option<String>,
    pub fav_time_ms: Option<i64>,
    pub ctime_ms: Option<i64>,
    pub duration_sec: Option<u64>,
    pub available_qualities: Vec<QualityOption>,
    /// Optional pre-resolved links keyed by qn.
    #[serde(default)]
    pub links: BTreeMap<u32, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoInfo {
    pub video_id: String,
    pub parser_name: String,
    pub video_name: String,
    pub brief: String,
    pub author: String,
    pub author_id: String,
    pub video_preview: String,
    pub page: u32,
    pub has_more: bool,
    pub clips: Vec<ClipInfo>,
}

/// Resolved media URLs ready for download.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResolvedMedia {
    Dash {
        video_urls: Vec<String>,
        audio_urls: Vec<String>,
        real_qn: u32,
    },
    Direct {
        urls: Vec<String>,
        extension: String,
        real_qn: u32,
    },
    Audio {
        url: String,
        extension: String,
        real_qn: u32,
    },
    Subtitle {
        url: String,
        lang: String,
    },
    Danmaku {
        url: String,
    },
    Cover {
        url: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Queued,
    Resolving,
    Downloading,
    Muxing,
    Paused,
    Completed,
    Skipped,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadTaskSnapshot {
    pub id: String,
    pub av_id: String,
    pub cid: u64,
    pub page: u32,
    pub title: String,
    pub requested_qn: u32,
    pub real_qn: u32,
    #[serde(default)]
    pub mode: DownloadMode,
    pub status: TaskStatus,
    pub stage_label: String,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub speed_bytes_per_sec: u64,
    pub progress: f64,
    pub output_path: Option<String>,
    #[serde(default)]
    pub content_uri: Option<String>,
    pub notice: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadRequest {
    pub clip: ClipInfo,
    pub qn: u32,
    #[serde(default)]
    pub format: Option<DownloadFormat>,
    #[serde(default)]
    pub mode: Option<DownloadMode>,
    #[serde(default)]
    pub download_danmaku: bool,
    #[serde(default)]
    pub download_subtitle: bool,
    #[serde(default)]
    pub download_cover: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_official_bilibili_quality_requirements() {
        // Guest (no login required)
        assert_eq!(VideoQuality::requirement(16), QualityRequirement::Guest);
        assert_eq!(VideoQuality::requirement(32), QualityRequirement::Guest);
        assert_eq!(VideoQuality::requirement(801), QualityRequirement::Guest);

        // Login required (720P, 720P60, 1080P, CC subtitle)
        assert_eq!(VideoQuality::requirement(64), QualityRequirement::Login);
        assert_eq!(VideoQuality::requirement(74), QualityRequirement::Login);
        assert_eq!(VideoQuality::requirement(80), QualityRequirement::Login);
        assert_eq!(VideoQuality::requirement(800), QualityRequirement::Login);

        // Big VIP required (1080P+, 1080P60, 4K, HDR, Dolby Vision, 8K, FLAC)
        for qn in [112, 116, 120, 125, 126, 127, 3] {
            assert_eq!(VideoQuality::requirement(qn), QualityRequirement::Vip);
        }
    }
}
