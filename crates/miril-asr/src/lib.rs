//! # miril-asr
//!
//! Model-agnostic ASR (Automatic Speech Recognition) for Miril.
//!
//! Provides a trait-based backend abstraction so that any ASR engine
//! (Whisper, Moonshine, Parakeet, Qwen, cloud APIs) can be plugged in.

mod cloud;
mod external;
mod ollama;
#[cfg(feature = "onnx")]
mod onnx;
mod streaming;
#[cfg(feature = "whisper")]
mod whisper;

pub use cloud::CloudAsrBackend;
pub use external::ExternalHttpAdapter;
pub use ollama::OllamaAsrAdapter;
#[cfg(feature = "onnx")]
pub use onnx::{OnnxAsrBackend, OnnxModelKind};
pub use streaming::AsrTranscriber;
#[cfg(feature = "whisper")]
pub use whisper::{WhisperBackend, whisper_supports_language};

use miril_core::{AudioBuffer, LanguageCode, MirilError, Transcription};

/// Whether this build was compiled with the local Whisper backend (`whisper`
/// feature). Used by diagnostics and backend selection to avoid promising local
/// transcription that isn't available.
pub const WHISPER_COMPILED: bool = cfg!(feature = "whisper");

/// Trait that all ASR backends must implement.
pub trait AsrBackend: Send + Sync {
    /// Transcribe the given audio buffer into text.
    fn transcribe(&self, audio: &AudioBuffer) -> Result<Transcription, MirilError>;

    /// Transcribe forcing `language` (BCP 47 code, or "auto" to detect);
    /// `None` = the backend's configured language. Backends that cannot
    /// force a language refuse an override rather than silently ignore it.
    fn transcribe_with_language(
        &self,
        audio: &AudioBuffer,
        language: Option<&str>,
    ) -> Result<Transcription, MirilError> {
        match language {
            None => self.transcribe(audio),
            Some(l) => Err(MirilError::Asr(format!(
                "backend '{}' cannot force language '{l}'",
                self.name()
            ))),
        }
    }

    /// Human-readable name of this backend (e.g., "whisper-small").
    fn name(&self) -> &str;

    /// Languages supported by this backend.
    fn supported_languages(&self) -> Vec<LanguageCode>;

    /// Whether this backend supports streaming (partial results).
    fn is_streaming(&self) -> bool;
}

/// Standard model directory for ASR models.
///
/// Returns the platform-appropriate path:
/// - Linux: `~/.local/share/miril/models/`
/// - macOS: `~/Library/Application Support/miril/models/`
/// - Windows: `%APPDATA%/miril/models/`
pub fn default_model_dir() -> std::path::PathBuf {
    let base = if cfg!(target_os = "macos") {
        dirs_path("Library/Application Support")
    } else if cfg!(target_os = "windows") {
        std::env::var("APPDATA")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| dirs_path(".config"))
    } else {
        dirs_path(".local/share")
    };
    base.join("miril").join("models")
}

fn dirs_path(subdir: &str) -> std::path::PathBuf {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".to_string());
    std::path::PathBuf::from(home).join(subdir)
}
