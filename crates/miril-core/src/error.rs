//! Error types for Miril.

use thiserror::Error;

/// Top-level error type for the Miril pipeline.
#[derive(Debug, Error)]
pub enum MirilError {
    #[error("audio error: {0}")]
    Audio(String),

    #[error("ASR error: {0}")]
    Asr(String),

    #[error("invalid input: {0}")]
    InvalidInput(String),

    #[error("runner crashed: {0}")]
    RunnerCrashed(String),

    #[error("runner timed out: {0}")]
    RunnerTimeout(String),

    #[error("polish error: {0}")]
    Polish(String),

    #[error("text injection error: {0}")]
    Inject(String),

    #[error("model error: {0}")]
    Model(String),

    #[error("configuration error: {0}")]
    Config(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}
