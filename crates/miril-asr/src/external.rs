//! External HTTP ASR adapter — generic adapter for any local HTTP endpoint
//! that exposes an ASR API.
//!
//! Sends audio as a POST request with the WAV body to a configurable URL
//! and expects a JSON response containing a `text` field.

use miril_core::{AudioBuffer, LanguageCode, MirilError, Transcription};

use crate::AsrBackend;

/// Default content type for the audio POST request.
const DEFAULT_CONTENT_TYPE: &str = "audio/wav";

/// Generic HTTP adapter for external ASR services.
///
/// Sends a POST request with the audio body (WAV format) to the configured
/// URL and parses the JSON response for a `text` field.
///
/// # Response format
///
/// The endpoint is expected to return JSON with at least a `text` field:
///
/// ```json
/// {
///   "text": "the transcribed text",
///   "language": "en"        // optional
/// }
/// ```
#[derive(Debug, Clone)]
pub struct ExternalHttpAdapter {
    /// URL of the ASR endpoint.
    url: String,
    /// Content-Type header to send with the audio.
    content_type: String,
    /// Optional Authorization header value (e.g., "Bearer <token>").
    auth_header: Option<String>,
    /// Optional language hint to send as a query parameter.
    language: Option<String>,
}

impl ExternalHttpAdapter {
    /// Create a new external HTTP adapter pointing at the given URL.
    ///
    /// The URL should accept POST requests with audio body and return JSON.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            content_type: DEFAULT_CONTENT_TYPE.to_string(),
            auth_header: None,
            language: None,
        }
    }

    /// Set the Content-Type header for the audio request.
    pub fn with_content_type(mut self, content_type: impl Into<String>) -> Self {
        self.content_type = content_type.into();
        self
    }

    /// Set an Authorization header value.
    pub fn with_auth(mut self, auth: impl Into<String>) -> Self {
        self.auth_header = Some(auth.into());
        self
    }

    /// Set the language hint.
    pub fn with_language(mut self, language: impl Into<String>) -> Self {
        self.language = Some(language.into());
        self
    }

    /// Get the configured URL.
    pub fn url(&self) -> &str {
        &self.url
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
}

impl AsrBackend for ExternalHttpAdapter {
    fn transcribe(&self, audio: &AudioBuffer) -> Result<Transcription, MirilError> {
        if audio.is_empty() {
            return Err(MirilError::Asr("empty audio buffer".to_string()));
        }

        let wav_bytes = Self::encode_wav(audio)?;

        // Build URL, optionally appending language as a query parameter
        let url = if let Some(ref lang) = self.language {
            if self.url.contains('?') {
                format!("{}&language={lang}", self.url)
            } else {
                format!("{}?language={lang}", self.url)
            }
        } else {
            self.url.clone()
        };

        tracing::debug!(
            "external ASR: sending {} bytes of audio to {}",
            wav_bytes.len(),
            url
        );

        let mut request = ureq::post(&url).header("Content-Type", &self.content_type);

        if let Some(ref auth) = self.auth_header {
            request = request.header("Authorization", auth);
        }

        let resp_str = request
            .send(wav_bytes.as_slice())
            .map_err(|e| MirilError::Asr(format!("external ASR request failed: {e}")))?
            .into_body()
            .read_to_string()
            .map_err(|e| MirilError::Asr(format!("failed to read external ASR response: {e}")))?;

        let json: serde_json::Value = serde_json::from_str(&resp_str)
            .map_err(|e| MirilError::Asr(format!("failed to parse external ASR response: {e}")))?;

        let text = json["text"]
            .as_str()
            .ok_or_else(|| {
                MirilError::Asr("external ASR response missing 'text' field".to_string())
            })?
            .trim()
            .to_string();

        let language = json["language"]
            .as_str()
            .map(|s| s.to_string())
            .or_else(|| self.language.clone())
            .unwrap_or_else(|| "en".to_string());

        tracing::debug!(
            "external ASR: transcribed {:.1}s audio -> {} chars",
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
        "external-http"
    }

    fn supported_languages(&self) -> Vec<LanguageCode> {
        // Unknown — depends on the external service
        vec!["en".to_string()]
    }

    fn is_streaming(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn has_correct_name() {
        let adapter = ExternalHttpAdapter::new("http://localhost:8080/asr");
        assert_eq!(adapter.name(), "external-http");
    }

    #[test]
    fn url_accessor() {
        let adapter = ExternalHttpAdapter::new("http://localhost:9000/transcribe");
        assert_eq!(adapter.url(), "http://localhost:9000/transcribe");
    }

    #[test]
    fn empty_audio_returns_error() {
        let adapter = ExternalHttpAdapter::new("http://localhost:8080/asr");
        let audio = AudioBuffer::new(vec![]);
        let result = adapter.transcribe(&audio);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("empty audio buffer"), "got: {err}");
    }

    #[test]
    fn builder_methods() {
        let adapter = ExternalHttpAdapter::new("http://localhost:8080/asr")
            .with_content_type("audio/pcm")
            .with_auth("Bearer token123")
            .with_language("fr");
        assert_eq!(adapter.url, "http://localhost:8080/asr");
        assert_eq!(adapter.content_type, "audio/pcm");
        assert_eq!(adapter.auth_header, Some("Bearer token123".to_string()));
        assert_eq!(adapter.language, Some("fr".to_string()));
    }

    #[test]
    fn is_not_streaming() {
        let adapter = ExternalHttpAdapter::new("http://localhost:8080/asr");
        assert!(!adapter.is_streaming());
    }

    #[test]
    fn default_content_type_is_wav() {
        let adapter = ExternalHttpAdapter::new("http://localhost:8080/asr");
        assert_eq!(adapter.content_type, "audio/wav");
    }

    #[test]
    fn wav_encoding_produces_valid_bytes() {
        let samples: Vec<f32> = (0..16000).map(|i| (i as f32 * 0.001).sin()).collect();
        let audio = AudioBuffer::new(samples);
        let wav = ExternalHttpAdapter::encode_wav(&audio).unwrap();
        assert_eq!(&wav[0..4], b"RIFF");
    }
}
