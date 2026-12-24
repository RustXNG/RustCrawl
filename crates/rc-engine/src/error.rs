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
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;
