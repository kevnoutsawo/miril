//! Cloud ASR backend for OpenAI-compatible speech-to-text APIs.
//!
//! Supports OpenAI Whisper API, Deepgram, and any OpenAI-compatible endpoint.

use miril_core::{AudioBuffer, LanguageCode, MirilError, Transcription};

use crate::AsrBackend;

/// Known cloud ASR providers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloudProvider {
    /// OpenAI Whisper API (api.openai.com)
    OpenAi,
    /// Deepgram (api.deepgram.com)
    Deepgram,
    /// Custom OpenAI-compatible endpoint
    Custom(String),
}

/// Cloud-based ASR backend that sends audio to an HTTP API.
pub struct CloudAsrBackend {
    provider: CloudProvider,
    api_key: String,
    endpoint: String,
    model: String,
    language: Option<String>,
}

impl CloudAsrBackend {
    /// Create a new OpenAI Whisper API backend.
    pub fn openai(api_key: &str, model: &str) -> Self {
        Self {
            provider: CloudProvider::OpenAi,
            api_key: api_key.to_string(),
            endpoint: "https://api.openai.com/v1/audio/transcriptions".to_string(),
            model: model.to_string(),
            language: None,
        }
    }

    /// Create a new Deepgram API backend.
    pub fn deepgram(api_key: &str, model: &str) -> Self {
        Self {
            provider: CloudProvider::Deepgram,
            api_key: api_key.to_string(),
            endpoint: "https://api.deepgram.com/v1/listen".to_string(),
            model: model.to_string(),
            language: None,
        }
    }

    /// Create a backend for a custom OpenAI-compatible endpoint.
    pub fn custom(endpoint: &str, api_key: &str, model: &str) -> Self {
        Self {
            provider: CloudProvider::Custom(endpoint.to_string()),
            api_key: api_key.to_string(),
            endpoint: endpoint.to_string(),
            model: model.to_string(),
            language: None,
        }
    }

    /// Set the language for transcription.
    pub fn with_language(mut self, language: &str) -> Self {
        self.language = Some(language.to_string());
        self
    }

    /// Encode audio buffer as WAV bytes for upload.
    fn encode_wav(audio: &AudioBuffer) -> Result<Vec<u8>, MirilError> {
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let spec = hound_spec(audio);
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

    fn transcribe_openai(
        &self,
        audio: &AudioBuffer,
        language: Option<&str>,
    ) -> Result<Transcription, MirilError> {
        let wav_bytes = Self::encode_wav(audio)?;

        // Build multipart form
        let boundary = "----MirilBoundary";
        let mut body = Vec::new();

        // File part
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(&wav_bytes);
        body.extend_from_slice(b"\r\n");

        // Model part
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{}\r\n",
                self.model
            )
            .as_bytes(),
        );

        // Language part (optional)
        if let Some(lang) = language.filter(|l| *l != "auto") {
            body.extend_from_slice(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\n{lang}\r\n"
                )
                .as_bytes(),
            );
        }

        // Response format
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"response_format\"\r\n\r\nverbose_json\r\n").as_bytes(),
        );

        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

        let content_type = format!("multipart/form-data; boundary={boundary}");
        let response = ureq::post(&self.endpoint)
            .header("Authorization", &format!("Bearer {}", self.api_key))
            .header("Content-Type", &content_type)
            .send(body.as_slice())
            .map_err(|e| MirilError::Asr(format!("OpenAI API request failed: {e}")))?;

        let body_str = response
            .into_body()
            .read_to_string()
            .map_err(|e| MirilError::Asr(format!("failed to read response body: {e}")))?;
        let json: serde_json::Value = serde_json::from_str(&body_str)
            .map_err(|e| MirilError::Asr(format!("failed to parse OpenAI response: {e}")))?;

        let text = json["text"].as_str().unwrap_or("").trim().to_string();

        let language = json["language"].as_str().unwrap_or("en").to_string();

        let segments: Vec<miril_core::TranscriptionSegment> = json["segments"]
            .as_array()
            .map(|segs| {
                segs.iter()
                    .map(|s| miril_core::TranscriptionSegment {
                        start: s["start"].as_f64().unwrap_or(0.0) as f32,
                        end: s["end"].as_f64().unwrap_or(0.0) as f32,
                        text: s["text"].as_str().unwrap_or("").trim().to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default();

        Ok(Transcription {
            text,
            language,
            segments,
            audio_duration_secs: audio.duration_secs(),
            timings: None,
        })
    }
}

impl AsrBackend for CloudAsrBackend {
    fn transcribe(&self, audio: &AudioBuffer) -> Result<Transcription, MirilError> {
        self.transcribe_with_language(audio, None)
    }

    fn transcribe_with_language(
        &self,
        audio: &AudioBuffer,
        language: Option<&str>,
    ) -> Result<Transcription, MirilError> {
        let language = language.or(self.language.as_deref());
        if audio.is_empty() {
            return Err(MirilError::Asr("empty audio buffer".to_string()));
        }

        match &self.provider {
            CloudProvider::OpenAi | CloudProvider::Custom(_) => {
                self.transcribe_openai(audio, language)
            }
            CloudProvider::Deepgram => {
                // Deepgram uses a different API format but similar concept
                // For now, use the same multipart approach (Deepgram also supports it)
                self.transcribe_openai(audio, language)
            }
        }
    }

    fn name(&self) -> &str {
        match &self.provider {
            CloudProvider::OpenAi => "openai-whisper-api",
            CloudProvider::Deepgram => "deepgram",
            CloudProvider::Custom(_) => "custom-cloud-asr",
        }
    }

    fn supported_languages(&self) -> Vec<LanguageCode> {
        // Cloud APIs generally support many languages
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

fn hound_spec(audio: &AudioBuffer) -> hound::WavSpec {
    hound::WavSpec {
        channels: audio.channels,
        sample_rate: audio.sample_rate,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    }
}

// We need hound for WAV encoding

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_backend_has_correct_name() {
        let backend = CloudAsrBackend::openai("test-key", "whisper-1");
        assert_eq!(backend.name(), "openai-whisper-api");
    }

    #[test]
    fn deepgram_backend_has_correct_name() {
        let backend = CloudAsrBackend::deepgram("test-key", "nova-2");
        assert_eq!(backend.name(), "deepgram");
    }

    #[test]
    fn custom_backend_has_correct_name() {
        let backend = CloudAsrBackend::custom("http://localhost:8080", "key", "model");
        assert_eq!(backend.name(), "custom-cloud-asr");
    }

    #[test]
    fn empty_audio_returns_error() {
        let backend = CloudAsrBackend::openai("test-key", "whisper-1");
        let audio = AudioBuffer::new(vec![]);
        assert!(backend.transcribe(&audio).is_err());
    }

    #[test]
    fn wav_encoding_produces_valid_bytes() {
        let samples: Vec<f32> = (0..16000).map(|i| (i as f32 * 0.001).sin()).collect();
        let audio = AudioBuffer::new(samples);
        let wav = CloudAsrBackend::encode_wav(&audio).unwrap();
        // WAV files start with "RIFF"
        assert_eq!(&wav[0..4], b"RIFF");
    }
}
