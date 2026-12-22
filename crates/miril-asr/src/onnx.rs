//! ONNX Runtime ASR backend stubs for future model support.
//!
//! This module provides an [`OnnxAsrBackend`] that will eventually support
//! ONNX-exported ASR models such as Moonshine, Parakeet, and Qwen3-ASR.
//!
//! **Status:** stub — attempting to transcribe will return an error until
//! the model loading logic is implemented.

use std::path::PathBuf;

use miril_core::{AudioBuffer, LanguageCode, MirilError, Transcription};

use crate::AsrBackend;

/// Which ONNX model family to use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OnnxModelKind {
    /// Moonshine — lightweight ASR model.
    Moonshine,
    /// NVIDIA Parakeet — high-accuracy ASR model.
    Parakeet,
    /// Qwen3-ASR — multilingual ASR model.
    Qwen3Asr,
    /// Custom ONNX model with a user-supplied name.
    Custom(String),
}

impl OnnxModelKind {
    /// Human-readable name for the model kind.
    pub fn name(&self) -> &str {
        match self {
            Self::Moonshine => "moonshine",
            Self::Parakeet => "parakeet",
            Self::Qwen3Asr => "qwen3-asr",
            Self::Custom(name) => name,
        }
    }
}

/// ONNX Runtime-based ASR backend.
///
/// Uses the `ort` crate to run ONNX models locally. Currently a stub
/// that will error if transcription is attempted without a valid model.
pub struct OnnxAsrBackend {
    /// Path to the ONNX model file or directory.
    model_path: PathBuf,
    /// Which model family this backend is configured for.
    model_kind: OnnxModelKind,
    /// Optional language override.
    language: Option<String>,
}

impl OnnxAsrBackend {
    /// Create a new ONNX ASR backend.
    ///
    /// - `model_path`: path to the `.onnx` model file or model directory
    /// - `model_kind`: which model family this represents
    pub fn new(model_path: impl Into<PathBuf>, model_kind: OnnxModelKind) -> Self {
        Self {
            model_path: model_path.into(),
            model_kind,
            language: None,
        }
    }

    /// Set the language for transcription.
    pub fn with_language(mut self, language: impl Into<String>) -> Self {
        self.language = Some(language.into());
        self
    }

    /// Get the configured model path.
    pub fn model_path(&self) -> &PathBuf {
        &self.model_path
    }

    /// Get the configured model kind.
    pub fn model_kind(&self) -> &OnnxModelKind {
        &self.model_kind
    }
}

impl AsrBackend for OnnxAsrBackend {
    fn transcribe(&self, audio: &AudioBuffer) -> Result<Transcription, MirilError> {
        if audio.is_empty() {
            return Err(MirilError::Asr("empty audio buffer".to_string()));
        }

        if !self.model_path.exists() {
            return Err(MirilError::Asr(format!(
                "ONNX model file not found: {}. \
                 Download or export a {} ONNX model and place it at this path.",
                self.model_path.display(),
                self.model_kind.name()
            )));
        }

        // Stub: model loading and inference not yet implemented.
        Err(MirilError::Asr(format!(
            "ONNX {} inference is not yet implemented. \
             The model file exists at {} but the runtime integration is pending.",
            self.model_kind.name(),
            self.model_path.display()
        )))
    }

    fn name(&self) -> &str {
        match &self.model_kind {
            OnnxModelKind::Moonshine => "onnx-moonshine",
            OnnxModelKind::Parakeet => "onnx-parakeet",
            OnnxModelKind::Qwen3Asr => "onnx-qwen3-asr",
            OnnxModelKind::Custom(name) => name,
        }
    }

    fn supported_languages(&self) -> Vec<LanguageCode> {
        match &self.model_kind {
            OnnxModelKind::Moonshine => vec!["en".to_string()],
            OnnxModelKind::Parakeet => vec!["en".to_string()],
            OnnxModelKind::Qwen3Asr => {
                // Qwen3-ASR supports many languages
                vec![
                    "en".to_string(),
                    "zh".to_string(),
                    "fr".to_string(),
                    "de".to_string(),
                    "es".to_string(),
                    "ja".to_string(),
                    "ko".to_string(),
                ]
            }
            OnnxModelKind::Custom(_) => vec!["en".to_string()],
        }
    }

    fn is_streaming(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moonshine_backend_has_correct_name() {
        let backend = OnnxAsrBackend::new("/tmp/moonshine.onnx", OnnxModelKind::Moonshine);
        assert_eq!(backend.name(), "onnx-moonshine");
    }

    #[test]
    fn parakeet_backend_has_correct_name() {
        let backend = OnnxAsrBackend::new("/tmp/parakeet.onnx", OnnxModelKind::Parakeet);
        assert_eq!(backend.name(), "onnx-parakeet");
    }

    #[test]
    fn qwen3_backend_has_correct_name() {
        let backend = OnnxAsrBackend::new("/tmp/qwen3.onnx", OnnxModelKind::Qwen3Asr);
        assert_eq!(backend.name(), "onnx-qwen3-asr");
    }

    #[test]
    fn custom_backend_has_correct_name() {
        let backend =
            OnnxAsrBackend::new("/tmp/custom.onnx", OnnxModelKind::Custom("my-model".into()));
        assert_eq!(backend.name(), "my-model");
    }

    #[test]
    fn empty_audio_returns_error() {
        let backend = OnnxAsrBackend::new("/tmp/model.onnx", OnnxModelKind::Moonshine);
        let audio = AudioBuffer::new(vec![]);
        let result = backend.transcribe(&audio);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("empty audio buffer"), "got: {err}");
    }

    #[test]
    fn missing_model_returns_error() {
        let backend = OnnxAsrBackend::new(
            "/tmp/nonexistent_miril_model.onnx",
            OnnxModelKind::Moonshine,
        );
        let samples: Vec<f32> = (0..16000).map(|i| (i as f32 * 0.001).sin()).collect();
        let audio = AudioBuffer::new(samples);
        let result = backend.transcribe(&audio);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("not found"), "got: {err}");
    }

    #[test]
    fn with_language_sets_language() {
        let backend =
            OnnxAsrBackend::new("/tmp/model.onnx", OnnxModelKind::Moonshine).with_language("fr");
        assert_eq!(backend.language, Some("fr".to_string()));
    }

    #[test]
    fn moonshine_supports_english() {
        let backend = OnnxAsrBackend::new("/tmp/model.onnx", OnnxModelKind::Moonshine);
        let langs = backend.supported_languages();
        assert!(langs.contains(&"en".to_string()));
    }

    #[test]
    fn qwen3_supports_multiple_languages() {
        let backend = OnnxAsrBackend::new("/tmp/model.onnx", OnnxModelKind::Qwen3Asr);
        let langs = backend.supported_languages();
        assert!(langs.len() > 1);
        assert!(langs.contains(&"zh".to_string()));
    }

    #[test]
    fn is_not_streaming() {
        let backend = OnnxAsrBackend::new("/tmp/model.onnx", OnnxModelKind::Moonshine);
        assert!(!backend.is_streaming());
    }

    #[test]
    fn model_path_accessor() {
        let backend = OnnxAsrBackend::new("/tmp/my_model.onnx", OnnxModelKind::Parakeet);
        assert_eq!(backend.model_path(), &PathBuf::from("/tmp/my_model.onnx"));
    }

    #[test]
    fn model_kind_accessor() {
        let backend = OnnxAsrBackend::new("/tmp/model.onnx", OnnxModelKind::Parakeet);
        assert_eq!(backend.model_kind(), &OnnxModelKind::Parakeet);
    }
}
