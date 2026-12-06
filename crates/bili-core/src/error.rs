use thiserror::Error;

pub type Result<T> = std::result::Result<T, BiliError>;

#[derive(Debug, Error)]
pub enum BiliError {
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON parse error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("Bilibili API error (code={code}): {message}")]
    Api { code: i64, message: String },

    #[error("Unsupported or invalid input: {0}")]
    UnsupportedInput(String),

    #[error("Invalid BV/AV identifier: {0}")]
    InvalidId(String),

    #[error("No subtitle found: {0}")]
    NoSubtitle(String),

    #[error("Requested quality {requested} is higher than available {actual}")]
    QualityTooLow { requested: u32, actual: u32 },

    #[error("Download paused")]
    Paused,

    #[error("Download cancelled")]
    Cancelled,

    #[error("FFmpeg execution failed: {0}")]
    Ffmpeg(String),

    #[error("Authentication required or login failed: {0}")]
    Auth(String),

    #[error("Configuration error: {0}")]
    Config(String),

    #[error("{0}")]
    Other(String),
}
