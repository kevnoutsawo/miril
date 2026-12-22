//! Pipeline state machine for Miril.
//!
//! ```text
//! Idle → Listening → Transcribing → Polishing → Injecting → Idle
//!            │                          │
//!            └──► Cancelled ◄───────────┘
//! ```

use serde::{Deserialize, Serialize};

/// The current state of the Miril dictation pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PipelineState {
    /// Waiting for user activation (hotkey press).
    Idle,
    /// Recording audio from the microphone.
    Listening,
    /// Running ASR on the recorded audio.
    Transcribing,
    /// Running LLM polish on the raw transcription.
    Polishing,
    /// Injecting the final text into the focused text field.
    Injecting,
    /// Pipeline run completed successfully.
    Done,
    /// User cancelled the current operation.
    Cancelled,
    /// An error occurred during the pipeline run.
    Error,
}

impl std::fmt::Display for PipelineState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Idle => write!(f, "Idle"),
            Self::Listening => write!(f, "Listening"),
            Self::Transcribing => write!(f, "Transcribing"),
            Self::Polishing => write!(f, "Polishing"),
            Self::Injecting => write!(f, "Injecting"),
            Self::Done => write!(f, "Done"),
            Self::Cancelled => write!(f, "Cancelled"),
            Self::Error => write!(f, "Error"),
        }
    }
}
