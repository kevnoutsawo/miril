//! Ollama ASR adapter — connects to a running Ollama instance that serves
//! ASR-capable models.
//!
//! Sends audio as base64-encoded WAV data to Ollama's `/api/generate`
//! endpoint.
//!
//! # Non-functional
//!
//! Ollama does **not** expose a speech-to-text API — `/api/generate` is
//! text/image only and ignores audio payloads. This adapter therefore cannot
//! transcribe and must never be used as an automatic fallback (doing so
//! silently produces empty/garbage transcriptions). It is retained only for a
//! hypothetical future Ollama audio API. Use [`crate::WhisperBackend`] (the
//! `whisper` feature) or [`crate::CloudAsrBackend`] for real transcription.

use miril_core::{AudioBuffer, LanguageCode, MirilError, Transcription};

use crate::AsrBackend;

/// Default Ollama host address.
const DEFAULT_HOST: &str = "http://localhost:11434";

/// Default model to use with Ollama for ASR.
const DEFAULT_MODEL: &str = "whisper";

/// Ollama ASR adapter.
///
/// Connects to a running Ollama instance and uses it for speech-to-text
/// by sending base64-encoded WAV audio to the `/api/generate` endpoint.
#[derive(Debug, Clone)]
pub struct OllamaAsrAdapter {
    host: String,
    model: String,
    language: Option<String>,
}

impl OllamaAsrAdapter {
    /// Create a new Ollama ASR adapter with default settings.
    pub fn new() -> Self {
        Self {
            host: DEFAULT_HOST.to_string(),
            model: DEFAULT_MODEL.to_string(),
            language: None,
        }
    }

    /// Create a new Ollama ASR adapter with custom host and model.
    pub fn with_config(host: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            model: model.into(),
            language: None,
        }
    }

    /// Set the Ollama host URL.
    pub fn with_host(mut self, host: impl Into<String>) -> Self {
        self.host = host.into();
        self
    }

    /// Set the model name.
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    /// Set the language for transcription.
    pub fn with_language(mut self, language: impl Into<String>) -> Self {
        self.language = Some(language.into());
        self
    }

    /// Encode audio buffer as WAV bytes.
    fn encode_wav(audio: &AudioBuffer) -> Result<Vec<u8>, MirilError> {
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let spec = hound::WavSpec {
                channels: audio.channels,
                sample_rate: audio.sample_rate,
                bits_per_sample: 32,
                sample_format: hound::SampleFormat::Float,
            };
            let mut writer = hound::WavWriter::new(&mut cursor, spec)
                .map_err(|e| MirilError::Asr(format!("failed to encode WAV: {e}")))?;
            for &sample in &audio.samples {
                writer
                    .write_sample(sample)
                    .map_err(|e| MirilError::Asr(format!("WAV write error: {e}")))?;
            }
            writer
                .finalize()
                .map_err(|e| MirilError::Asr(format!("WAV finalize error: {e}")))?;
        }
        Ok(cursor.into_inner())
    }

    /// Simple base64 encoding (no external dependency).
    fn base64_encode(data: &[u8]) -> String {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

        let mut result = String::with_capacity(data.len().div_ceil(3) * 4);
        let chunks = data.chunks(3);

        for chunk in chunks {
            let b0 = chunk[0] as u32;
            let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
            let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
            let triple = (b0 << 16) | (b1 << 8) | b2;

            result.push(ALPHABET[((triple >> 18) & 0x3F) as usize] as char);
            result.push(ALPHABET[((triple >> 12) & 0x3F) as usize] as char);

            if chunk.len() > 1 {
                result.push(ALPHABET[((triple >> 6) & 0x3F) as usize] as char);
            } else {
                result.push('=');
            }

            if chunk.len() > 2 {
                result.push(ALPHABET[(triple & 0x3F) as usize] as char);
            } else {
                result.push('=');
            }
        }

        result
    }
}

impl Default for OllamaAsrAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl AsrBackend for OllamaAsrAdapter {
    fn transcribe(&self, audio: &AudioBuffer) -> Result<Transcription, MirilError> {
        if audio.is_empty() {
            return Err(MirilError::Asr("empty audio buffer".to_string()));
        }

        let wav_bytes = Self::encode_wav(audio)?;
        let audio_b64 = Self::base64_encode(&wav_bytes);

        let url = format!("{}/api/generate", self.host.trim_end_matches('/'));

        let prompt = if let Some(ref lang) = self.language {
            format!("Transcribe this audio in {lang}. Output only the transcription text.")
        } else {
            "Transcribe this audio. Output only the transcription text.".to_string()
        };

        // Build JSON body manually to include the images array (base64 audio).
        // Ollama uses the "images" field for binary data input.
        let request_body = serde_json::json!({
            "model": self.model,
            "prompt": prompt,
            "images": [audio_b64],
            "stream": false,
            "options": {
                "temperature": 0.0,
                "num_predict": 2048
            }
        });

        tracing::debug!(
            "ollama ASR: sending request to {} (model={})",
            url,
            self.model
        );

        let body = serde_json::to_vec(&request_body)
            .map_err(|e| MirilError::Asr(format!("failed to serialize request: {e}")))?;
        let resp_str = ureq::post(&url)
            .header("Content-Type", "application/json")
            .send(body.as_slice())
            .map_err(|e| MirilError::Asr(format!("ollama ASR request failed: {e}")))?
            .into_body()
            .read_to_string()
            .map_err(|e| MirilError::Asr(format!("failed to read ollama response: {e}")))?;

        let json: serde_json::Value = serde_json::from_str(&resp_str)
            .map_err(|e| MirilError::Asr(format!("failed to parse ollama response: {e}")))?;

        let text = json["response"].as_str().unwrap_or("").trim().to_string();

        let language = self.language.clone().unwrap_or_else(|| "en".to_string());

        tracing::debug!(
            "ollama ASR: transcribed {:.1}s audio -> {} chars",
            audio.duration_secs(),
            text.len()
        );

        Ok(Transcription {
            text,
            language,
            segments: Vec::new(),
            audio_duration_secs: audio.duration_secs(),
            timings: None,
        })
    }

    fn name(&self) -> &str {
        "ollama-asr"
    }

    fn supported_languages(&self) -> Vec<LanguageCode> {
        // Depends on the model loaded in Ollama
        vec![
            "en".to_string(),
            "fr".to_string(),
            "de".to_string(),
            "es".to_string(),
        ]
    }

    fn is_streaming(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_host_and_model() {
        let adapter = OllamaAsrAdapter::new();
        assert_eq!(adapter.host, "http://localhost:11434");
        assert_eq!(adapter.model, "whisper");
    }

    #[test]
    fn with_config_constructor() {
        let adapter = OllamaAsrAdapter::with_config("http://host:1234", "mymodel");
        assert_eq!(adapter.host, "http://host:1234");
        assert_eq!(adapter.model, "mymodel");
    }

    #[test]
    fn builder_methods() {
        let adapter = OllamaAsrAdapter::new()
            .with_host("http://example.com:11434")
            .with_model("llama3")
            .with_language("fr");
        assert_eq!(adapter.host, "http://example.com:11434");
        assert_eq!(adapter.model, "llama3");
        assert_eq!(adapter.language, Some("fr".to_string()));
    }

    #[test]
    fn name_is_ollama_asr() {
        let adapter = OllamaAsrAdapter::new();
        assert_eq!(adapter.name(), "ollama-asr");
    }

    #[test]
    fn empty_audio_returns_error() {
        let adapter = OllamaAsrAdapter::new();
        let audio = AudioBuffer::new(vec![]);
        let result = adapter.transcribe(&audio);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("empty audio buffer"), "got: {err}");
    }

    #[test]
    fn is_not_streaming() {
        let adapter = OllamaAsrAdapter::new();
        assert!(!adapter.is_streaming());
    }

    #[test]
    fn supports_multiple_languages() {
        let adapter = OllamaAsrAdapter::new();
        let langs = adapter.supported_languages();
        assert!(langs.contains(&"en".to_string()));
        assert!(langs.len() > 1);
    }

    #[test]
    fn base64_encode_roundtrip() {
        // Test that our base64 encoder works correctly
        let input = b"Hello, World!";
        let encoded = OllamaAsrAdapter::base64_encode(input);
        assert_eq!(encoded, "SGVsbG8sIFdvcmxkIQ==");
    }

    #[test]
    fn base64_encode_empty() {
        let encoded = OllamaAsrAdapter::base64_encode(b"");
        assert_eq!(encoded, "");
    }

    #[test]
    fn wav_encoding_produces_valid_bytes() {
        let samples: Vec<f32> = (0..16000).map(|i| (i as f32 * 0.001).sin()).collect();
        let audio = AudioBuffer::new(samples);
        let wav = OllamaAsrAdapter::encode_wav(&audio).unwrap();
        assert_eq!(&wav[0..4], b"RIFF");
    }
}
