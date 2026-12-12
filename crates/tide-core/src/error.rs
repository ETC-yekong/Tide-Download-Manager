//! Error type for the engine. `msg` is for humans, the variants are for code.

use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("network error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("file error: {0}")]
    Io(#[from] std::io::Error),

    #[error("invalid URL: {0}")]
    Url(#[from] url::ParseError),

    #[error("corrupt metadata: {0}")]
    Json(#[from] serde_json::Error),

    #[error("server ignored the Range header (HTTP 200 for a partial request)")]
    RangeIgnored,

    #[error("the server does not support ranged requests")]
    RangesUnsupported,

    #[error("download was paused or cancelled")]
    Cancelled,

    #[error("{0}")]
    Message(String),

    #[error("invalid request: {0}")]
    Invalid(String),

    #[error("no such job: {0}")]
    NotFound(String),
}

impl Error {
    pub fn msg(message: impl Into<String>) -> Self {
        Error::Message(message.into())
    }

    /// Short, user-facing classification used in `JobView::error`.
    pub fn kind(&self) -> &'static str {
        match self {
            Error::Http(_) => "network",
            Error::Io(_) => "io",
            Error::Url(_) => "url",
            Error::Json(_) => "metadata",
            Error::RangeIgnored | Error::RangesUnsupported => "range",
            Error::Cancelled => "cancelled",
            Error::Message(_) => "server",
            Error::Invalid(_) => "invalid",
            Error::NotFound(_) => "not_found",
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Attach the path a filesystem failure happened on; `io::Error` alone rarely
/// says which file broke.
pub fn io_context(path: impl Into<PathBuf>, err: std::io::Error) -> Error {
    let path = path.into();
    Error::Io(std::io::Error::new(
        err.kind(),
        format!("{}: {err}", path.display()),
    ))
}
