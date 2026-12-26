use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidInput,
    BlockedAddress,
    RobotsDenied,
    Timeout,
    UpstreamStatus,
    RedirectLimit,
    BodyLimit,
    ParseLimit,
    Network,
    UnsupportedMedia,
}

impl ErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidInput => "invalid_input",
            Self::BlockedAddress => "blocked_address",
            Self::RobotsDenied => "robots_denied",
            Self::Timeout => "timeout",
            Self::UpstreamStatus => "upstream_status",
            Self::RedirectLimit => "redirect_limit",
            Self::BodyLimit => "body_limit",
            Self::ParseLimit => "parse_limit",
            Self::Network => "network",
            Self::UnsupportedMedia => "unsupported_media",
        }
    }
}

#[derive(Debug, Error)]
pub enum Error {
    #[error("{0}")]
    InvalidInput(String),
    #[error("blocked non-public address: {0}")]
    BlockedAddress(String),
    #[error("blocked by robots.txt: {0}")]
    RobotsDenied(String),
    #[error("request timed out after {0}ms")]
    Timeout(u64),
    #[error("upstream returned HTTP {status}{}", retry_after.map(|s| format!(" (retry-after {s}s)")).unwrap_or_default())]
    UpstreamStatus {
        status: u16,
        retry_after: Option<u64>,
    },
    #[error("redirect error: {0}")]
    RedirectLimit(String),
    #[error("body error: {0}")]
    BodyLimit(String),
    #[error("parse limit: {0}")]
    ParseLimit(String),
    #[error("network error: {0}")]
    Network(String),
    #[error("unsupported media: {0}")]
    UnsupportedMedia(String),
}

impl Error {
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::InvalidInput(_) => ErrorCode::InvalidInput,
            Self::BlockedAddress(_) => ErrorCode::BlockedAddress,
            Self::RobotsDenied(_) => ErrorCode::RobotsDenied,
            Self::Timeout(_) => ErrorCode::Timeout,
            Self::UpstreamStatus { .. } => ErrorCode::UpstreamStatus,
            Self::RedirectLimit(_) => ErrorCode::RedirectLimit,
            Self::BodyLimit(_) => ErrorCode::BodyLimit,
            Self::ParseLimit(_) => ErrorCode::ParseLimit,
            Self::Network(_) => ErrorCode::Network,
            Self::UnsupportedMedia(_) => ErrorCode::UnsupportedMedia,
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_media_has_a_stable_code() {
        let err = Error::UnsupportedMedia("image/png".into());
        assert_eq!(err.code(), ErrorCode::UnsupportedMedia);
        assert_eq!(err.to_string(), "unsupported media: image/png");
        assert_eq!(
            serde_json::to_string(&err.code()).unwrap(),
            "\"unsupported_media\""
        );
    }
}
