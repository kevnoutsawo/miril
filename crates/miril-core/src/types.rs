//! Shared types used across Miril crates.

use serde::{Deserialize, Serialize};

/// BCP 47 language code (e.g., "en", "fr", "de").
pub type LanguageCode = String;

/// Raw audio data captured from the microphone.
#[derive(Debug, Clone)]
pub struct AudioBuffer {
    /// PCM samples as 32-bit floats, mono, 16kHz.
    pub samples: Vec<f32>,
    /// Sample rate in Hz (always 16000 for Miril).
    pub sample_rate: u32,
    /// Number of audio channels (always 1 for Miril).
    pub channels: u16,
}

impl AudioBuffer {
    /// Create a new audio buffer with the given samples.
    pub fn new(samples: Vec<f32>) -> Self {
        Self {
            samples,
            sample_rate: 16000,
            channels: 1,
        }
    }

    /// Duration of the audio in seconds.
    pub fn duration_secs(&self) -> f32 {
        self.samples.len() as f32 / self.sample_rate as f32
    }

    /// Returns true if the buffer contains no samples.
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }
}

/// A segment within a transcription, with timing information.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscriptionSegment {
    /// Start time in seconds.
    pub start: f32,
    /// End time in seconds.
    pub end: f32,
    /// Transcribed text for this segment.
    pub text: String,
}

/// The output of an ASR engine.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Transcription {
    /// The full transcribed text.
    pub text: String,
    /// Detected or configured language.
    pub language: LanguageCode,
    /// Optional word/segment-level timing.
    pub segments: Vec<TranscriptionSegment>,
    /// Duration of the source audio in seconds.
    pub audio_duration_secs: f32,
    /// Per-stage compute timings reported by a runner subprocess, if available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timings: Option<crate::runner::RunnerTimings>,
}

/// The final result emitted by the pipeline, ready for downstream consumers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptionResult {
    /// Raw transcription from ASR.
    pub raw: Transcription,
    /// Polished text (if polish is enabled), or the raw text.
    pub polished_text: String,
    /// Whether the text was polished by an LLM.
    pub was_polished: bool,
}
