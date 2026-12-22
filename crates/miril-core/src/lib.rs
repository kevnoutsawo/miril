//! # miril-core
//!
//! Pipeline orchestrator, state machine, configuration, and routing for Miril.
//!
//! This crate defines the shared types used across all Miril crates,
//! the pipeline state machine, and the TOML-based configuration system.

pub mod capability;
pub mod config;
mod error;
pub mod hotkey;
mod pipeline;
pub mod runner;
pub mod secrets;
pub mod timing;
mod types;

pub use config::{MirilConfig, RecordingMode, config_dir, config_file_path};
pub use error::MirilError;
pub use hotkey::{HotkeyEvent, HotkeyManager};
pub use pipeline::PipelineState;
pub use timing::StageTimings;
pub use types::{
    AudioBuffer, LanguageCode, Transcription, TranscriptionResult, TranscriptionSegment,
};
