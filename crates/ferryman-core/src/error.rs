//! Structured domain error types for `ferryman-core`.

use thiserror::Error;

/// Typed validation and format errors returned by core library APIs.
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("invalid API URL: {0}")]
    InvalidUrl(String),

    #[error("invalid model configuration: {0}")]
    InvalidModelConfig(String),

    #[error("invalid translation settings: {0}")]
    InvalidSettings(String),

    #[error("invalid output mode: {0}")]
    InvalidOutputMode(String),

    #[error(
        "unsupported input format {extension:?} ({path}); supported: epub, docx, pdf, srt, vtt, ass, lrc, txt, md"
    )]
    UnsupportedFormat { extension: String, path: String },
}
