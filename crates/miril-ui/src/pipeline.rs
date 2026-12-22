//! Pipeline orchestration — wires audio capture, ASR, polish, and injection.

use miril_asr::AsrBackend;
use miril_audio::{AudioCapture, EnergyVad, RecordingMode, Vad};
use std::time::Instant;

use miril_core::timing::ms_since;
use miril_core::{
    AudioBuffer, MirilConfig, MirilError, PipelineState, StageTimings, TranscriptionResult,
};
use miril_inject::{self, TextInjector};
use miril_polish::{PolishBackend, PolishContext};

/// Orchestrates the full dictation pipeline.
pub struct DictationPipeline {
    capture: AudioCapture,
    asr: Box<dyn AsrBackend>,
    polish: Box<dyn PolishBackend>,
    injector: Box<dyn TextInjector>,
    vad: EnergyVad,
    config: MirilConfig,
    state: PipelineState,
    /// When the hotkey was released (recording stopped) for the current dictation.
    released: Option<Instant>,
    timings: StageTimings,
}

impl DictationPipeline {
    /// Create a new pipeline with the given backends.
    pub fn new(
        asr: Box<dyn AsrBackend>,
        polish: Box<dyn PolishBackend>,
        config: MirilConfig,
    ) -> Result<Self, MirilError> {
        let capture = AudioCapture::default_device()?;
        let injector = miril_inject::create_injector_with_timing(miril_inject::InjectTiming {
            clipboard_settle: std::time::Duration::from_millis(config.inject.clipboard_settle_ms),
            restore_delay: std::time::Duration::from_millis(config.inject.restore_delay_ms),
        });
        let vad = EnergyVad::default_for_dictation();

        Ok(Self {
            capture,
            asr,
            polish,
            injector,
            vad,
            config,
            state: PipelineState::Idle,
            released: None,
            timings: StageTimings::default(),
        })
    }

    /// Get the current pipeline state.
    pub fn state(&self) -> PipelineState {
        self.state
    }

    /// A shared handle to the live microphone input level (RMS, `f32::to_bits`),
    /// for driving a UI level meter while recording.
    pub fn audio_level_handle(&self) -> std::sync::Arc<std::sync::atomic::AtomicU32> {
        self.capture.level_handle()
    }

    /// Start recording audio.
    pub fn start_recording(&mut self) -> Result<(), MirilError> {
        self.state = PipelineState::Listening;
        self.vad.reset();
        self.capture.start()?;
        tracing::info!("pipeline: recording started");
        Ok(())
    }

    /// Stop recording, transcribe, and polish — but do **not** inject.
    ///
    /// Injection is separated so the caller can hide the overlay first (which
    /// returns keyboard focus to the user's text field) before the synthesized
    /// paste keystroke fires. Otherwise the overlay window can receive the
    /// Ctrl+V instead of the target application.
    pub fn stop_and_transcribe(&mut self) -> Result<TranscriptionResult, MirilError> {
        self.stop_and_transcribe_with(|_| {})
    }

    /// Like [`stop_and_transcribe`](Self::stop_and_transcribe), reporting each
    /// stage through `progress` as it begins — so a UI can show
    /// Transcribing/Polishing while the blocking work runs.
    pub fn stop_and_transcribe_with(
        &mut self,
        mut progress: impl FnMut(PipelineState),
    ) -> Result<TranscriptionResult, MirilError> {
        // Stop recording
        self.released = Some(Instant::now());
        self.state = PipelineState::Transcribing;
        progress(PipelineState::Transcribing);
        let audio = self.capture.stop()?;
        tracing::info!("pipeline: captured {:.1}s of audio", audio.duration_secs());

        let state = &mut self.state;
        let (result, timings) = transcribe_and_polish(
            self.asr.as_ref(),
            self.polish.as_ref(),
            &self.config,
            &audio,
            |stage| {
                *state = stage;
                progress(stage);
            },
        )?;
        self.timings = timings;
        Ok(result)
    }

    /// Inject text into the currently focused field. Records `inject_ms` and
    /// `total_ms` (release -> injected) into [`timings`](Self::timings).
    pub fn inject(&mut self, text: &str) -> Result<(), MirilError> {
        self.state = PipelineState::Injecting;
        let start = Instant::now();
        self.injector.inject(text)?;
        self.timings.inject_ms = Some(ms_since(start));
        self.timings.total_ms = self.released.map(ms_since);
        tracing::info!("pipeline: text injected into focused field");
        self.state = PipelineState::Idle;
        Ok(())
    }

    /// Stage timings of the most recent dictation.
    pub fn timings(&self) -> &StageTimings {
        &self.timings
    }

    /// Cancel the current operation and return to idle.
    pub fn cancel(&mut self) {
        if self.capture.is_recording() {
            let _ = self.capture.stop();
        }
        self.state = PipelineState::Idle;
        tracing::info!("pipeline: cancelled");
    }

    /// Get recording mode from config.
    pub fn recording_mode(&self) -> RecordingMode {
        match self.config.general.recording_mode {
            miril_core::config::RecordingMode::PushToTalk => RecordingMode::PushToTalk,
            miril_core::config::RecordingMode::Toggle => RecordingMode::Toggle,
            miril_core::config::RecordingMode::VadAuto => RecordingMode::VadAuto,
        }
    }
}

/// ASR then (optional) polish on captured audio, timing each stage. Shared by
/// the live pipeline and `miril bench`. `progress` is told when polishing starts.
pub fn transcribe_and_polish(
    asr: &dyn AsrBackend,
    polish: &dyn PolishBackend,
    config: &MirilConfig,
    audio: &AudioBuffer,
    mut progress: impl FnMut(PipelineState),
) -> Result<(TranscriptionResult, StageTimings), MirilError> {
    let mut timings = StageTimings::default();

    let start = Instant::now();
    let transcription = asr.transcribe(audio)?;
    timings.asr_ms = ms_since(start);
    tracing::info!(
        word_count = transcription.text.split_whitespace().count(),
        "pipeline: transcription complete"
    );

    // Polish. A polish failure must never block dictation — fall back to the
    // raw transcription so the user still gets their text injected.
    let (polished_text, was_polished) =
        if config.general.polish_enabled && !config.general.passthrough_mode {
            progress(PipelineState::Polishing);
            let ctx = PolishContext {
                language: transcription.language.clone(),
                custom_words: config.dictionary.custom_words.clone(),
                ..Default::default()
            };
            let start = Instant::now();
            let polished = polish.polish(&transcription.text, &ctx);
            timings.polish_ms = Some(ms_since(start));
            match polished {
                // A too-weak model can return empty/whitespace — don't inject
                // nothing; fall back to the raw transcription.
                Ok(polished) if !polished.trim().is_empty() => {
                    tracing::info!(
                        word_count = polished.split_whitespace().count(),
                        "pipeline: polish complete"
                    );
                    (polished, true)
                }
                Ok(_) => {
                    tracing::warn!("pipeline: polish returned empty; injecting raw transcription");
                    (transcription.text.clone(), false)
                }
                Err(e) => {
                    tracing::warn!("pipeline: polish failed ({e}); injecting raw transcription");
                    (transcription.text.clone(), false)
                }
            }
        } else {
            (transcription.text.clone(), false)
        };

    Ok((
        TranscriptionResult {
            raw: transcription,
            polished_text,
            was_polished,
        },
        timings,
    ))
}
