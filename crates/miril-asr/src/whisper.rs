//! Whisper ASR backend using whisper-rs (whisper.cpp bindings).

use std::path::{Path, PathBuf};

use miril_core::{AudioBuffer, LanguageCode, MirilError, Transcription, TranscriptionSegment};
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

use crate::AsrBackend;

/// ASR backend using OpenAI Whisper via whisper.cpp.
pub struct WhisperBackend {
    ctx: WhisperContext,
    model_path: PathBuf,
    language: Option<String>,
}

impl WhisperBackend {
    /// Create a new WhisperBackend by loading a GGML model file.
    ///
    /// - `model_path`: path to the Whisper GGML model file (e.g., `ggml-small.bin`)
    /// - `language`: optional BCP 47 language code to force (None = auto-detect)
    pub fn new(model_path: &Path, language: Option<String>) -> Result<Self, MirilError> {
        // Route whisper.cpp's verbose stderr logging through the `log` facade so
        // it doesn't spam the terminal during dictation (dropped when no `log`
        // subscriber is active). Installed once per process.
        static LOG_INIT: std::sync::Once = std::sync::Once::new();
        LOG_INIT.call_once(whisper_rs::install_whisper_tracing_trampoline);

        let ctx = WhisperContext::new_with_params(
            model_path
                .to_str()
                .ok_or_else(|| MirilError::Asr("invalid model path".to_string()))?,
            WhisperContextParameters::default(),
        )
        .map_err(|e| MirilError::Asr(format!("failed to load Whisper model: {e}")))?;

        tracing::info!("loaded Whisper model from {}", model_path.display());

        Ok(Self {
            ctx,
            model_path: model_path.to_path_buf(),
            language,
        })
    }

    /// Find and load a Whisper model by name from the default model directory.
    ///
    /// Looks for files like `ggml-{model_name}.bin` in the model directory.
    pub fn from_model_name(model_name: &str, language: Option<String>) -> Result<Self, MirilError> {
        let model_dir = crate::default_model_dir();
        let filename = format!("ggml-{model_name}.bin");
        let model_path = model_dir.join(&filename);

        if !model_path.exists() {
            return Err(MirilError::Asr(format!(
                "model file not found: {} (looked in {})",
                filename,
                model_dir.display()
            )));
        }

        Self::new(&model_path, language)
    }
}

impl WhisperBackend {
    /// `language`: code to force, "auto" or `None` to detect.
    fn run(
        &self,
        audio: &AudioBuffer,
        language: Option<&str>,
    ) -> Result<Transcription, MirilError> {
        if audio.is_empty() {
            return Err(MirilError::Asr("empty audio buffer".to_string()));
        }
        let language = language.filter(|l| *l != "auto");
        if let Some(l) = language
            && !whisper_supports_language(l)
        {
            return Err(MirilError::Asr(format!(
                "Whisper does not know language '{l}'"
            )));
        }

        let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
        // "auto" detects then transcribes. Not `set_detect_language(true)`:
        // whisper.cpp returns right after detection in that mode (empty text).
        params.set_language(Some(language.unwrap_or("auto")));

        // Performance settings
        params.set_n_threads(num_threads());
        params.set_no_timestamps(false);
        params.set_print_special(false);
        params.set_print_progress(false);
        params.set_print_realtime(false);
        params.set_print_timestamps(false);
        params.set_single_segment(false);
        params.set_suppress_blank(true);
        // Drop non-speech tokens ("[MUSIC]", "(applause)", …) — they are
        // hallucination-prone on dictation audio and never wanted in text
        // that gets pasted into a document.
        params.set_suppress_non_speech_tokens(true);

        // Run inference
        let mut state = self
            .ctx
            .create_state()
            .map_err(|e| MirilError::Asr(format!("failed to create Whisper state: {e}")))?;

        state
            .full(params, &audio.samples)
            .map_err(|e| MirilError::Asr(format!("Whisper transcription failed: {e}")))?;

        // Collect results
        let num_segments = state
            .full_n_segments()
            .map_err(|e| MirilError::Asr(format!("failed to get segment count: {e}")))?;

        let mut full_text = String::new();
        let mut segments = Vec::new();

        for i in 0..num_segments {
            let text = state
                .full_get_segment_text(i)
                .map_err(|e| MirilError::Asr(format!("failed to get segment {i} text: {e}")))?;
            let start = state
                .full_get_segment_t0(i)
                .map_err(|e| MirilError::Asr(format!("failed to get segment {i} start: {e}")))?;
            let end = state
                .full_get_segment_t1(i)
                .map_err(|e| MirilError::Asr(format!("failed to get segment {i} end: {e}")))?;

            // whisper.cpp timestamps are in centiseconds
            let start_secs = start as f32 / 100.0;
            let end_secs = end as f32 / 100.0;

            full_text.push_str(&text);
            segments.push(TranscriptionSegment {
                start: start_secs,
                end: end_secs,
                text: text.trim().to_string(),
            });
        }

        // Configured language wins; otherwise report what Whisper detected so
        // downstream consumers (e.g. the polish prompt) see the real language.
        let detected_lang = language.map(str::to_string).unwrap_or_else(|| {
            state
                .full_lang_id_from_state()
                .ok()
                .and_then(whisper_rs::get_lang_str)
                .unwrap_or("en")
                .to_string()
        });

        tracing::info!(
            "Whisper transcribed {:.1}s audio → {} chars, {} segments",
            audio.duration_secs(),
            full_text.len(),
            segments.len()
        );

        Ok(Transcription {
            text: full_text.trim().to_string(),
            language: detected_lang,
            segments,
            audio_duration_secs: audio.duration_secs(),
            timings: None,
        })
    }
}

/// Whether Whisper knows `code` ("en", "fr", ...; "auto" = detect).
pub fn whisper_supports_language(code: &str) -> bool {
    code == "auto" || whisper_rs::get_lang_id(code).is_some()
}

impl AsrBackend for WhisperBackend {
    fn transcribe(&self, audio: &AudioBuffer) -> Result<Transcription, MirilError> {
        self.run(audio, self.language.as_deref())
    }

    fn transcribe_with_language(
        &self,
        audio: &AudioBuffer,
        language: Option<&str>,
    ) -> Result<Transcription, MirilError> {
        self.run(audio, language.or(self.language.as_deref()))
    }

    fn name(&self) -> &str {
        // Extract model name from path
        self.model_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("whisper")
    }

    fn supported_languages(&self) -> Vec<LanguageCode> {
        // Whisper supports 100+ languages
        vec![
            "en", "zh", "de", "es", "ru", "ko", "fr", "ja", "pt", "tr", "pl", "ca", "nl", "ar",
            "sv", "it", "id", "hi", "fi", "vi", "he", "uk", "el", "ms", "cs", "ro", "da", "hu",
            "ta", "no", "th", "ur", "hr", "bg", "lt", "la", "mi", "ml", "cy", "sk", "te", "fa",
            "lv", "bn", "sr", "az", "sl", "kn", "et", "mk", "br", "eu", "is", "hy", "ne", "mn",
            "bs", "kk", "sq", "sw", "gl", "mr", "pa", "si", "km", "sn", "yo", "so", "af", "oc",
            "ka", "be", "tg", "sd", "gu", "am", "yi", "lo", "uz", "fo", "ht", "ps", "tk", "nn",
            "mt", "sa", "lb", "my", "bo", "tl", "mg", "as", "tt", "haw", "ln", "ha", "ba", "jw",
            "su",
        ]
        .into_iter()
        .map(String::from)
        .collect()
    }

    fn is_streaming(&self) -> bool {
        false
    }
}

/// Get optimal thread count for inference.
fn num_threads() -> i32 {
    // Calibration knob until the auto-tune sweep (Phase 9) picks this per
    // hardware fingerprint (hybrid CPUs can run faster on fewer threads).
    if let Some(n) = std::env::var("MIRIL_WHISPER_THREADS")
        .ok()
        .and_then(|v| v.parse::<i32>().ok())
        .filter(|n| *n > 0)
    {
        return n;
    }
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    // whisper.cpp scales well to ~8 threads on modern CPUs; leave the rest of
    // the machine alone (dictation runs alongside the user's real work).
    cpus.saturating_sub(2).clamp(2, 8) as i32
}
