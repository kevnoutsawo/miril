//! Thin transcription adapter (`RunnerTranscriber`) built on top of the
//! shared [`RunnerProcess`] supervisor (docs/RUNNER.md D3/D4/D6).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use miril_core::capability::{
    BoxFuture, Capability, CostHint, Provider, ProviderDescriptor, Transcribe, TranscribeSession,
    TranscriptEvent,
};
use miril_core::runner::{
    FrameError, MAX_FRAME_LEN, ReadyOk, RunnerError, RunnerErrorKind, RunnerInfo, RunnerRequest,
    TranscribeOk,
};
use miril_core::{AudioBuffer, MirilError, Transcription, TranscriptionSegment};
use miril_models::ModelInfo;
use tokio::sync::mpsc;

pub use crate::runner_process::{
    DEFAULT_DEADLINE_BASE, DEFAULT_READY_TIMEOUT, ProcessReply, RequestBinary, RunnerProcess,
    RunnerProcessConfig, read_frame_async, runner_binary_path, write_json_async,
};

/// Executable basename for the `transcribe.cpp` runner subprocess.
pub const TRANSCRIBE_RUNNER_BIN: &str = "miril-runner-transcribe";

/// Options controlling how `mirild` locates, spawns, and supervises a
/// transcription runner subprocess.
#[derive(Debug, Clone)]
pub struct RunnerSpawnOptions {
    /// Override directory containing runner binaries; `None` or empty uses the
    /// directory of `mirild`'s own executable (never `PATH`).
    pub runner_dir: Option<PathBuf>,
    /// CPU thread count passed via `--threads`.
    pub threads: u32,
    /// Compute backend passed via `--backend` (`auto | cpu | vulkan`).
    pub backend: String,
    /// Base request deadline before adding 1x audio duration (default 10 s).
    pub deadline_base: Duration,
    /// Startup handshake timeout (default 60 s).
    pub ready_timeout: Duration,
    /// Extra CLI arguments appended after standard flags (used by tests for `--fake*`).
    pub extra_args: Vec<String>,
}

impl Default for RunnerSpawnOptions {
    fn default() -> Self {
        Self {
            runner_dir: None,
            threads: 0,
            backend: "auto".to_string(),
            deadline_base: DEFAULT_DEADLINE_BASE,
            ready_timeout: DEFAULT_READY_TIMEOUT,
            extra_args: Vec::new(),
        }
    }
}

fn map_runner_error(error: RunnerError) -> MirilError {
    match error.kind {
        RunnerErrorKind::InvalidInput => MirilError::InvalidInput(error.message),
        RunnerErrorKind::Inference | RunnerErrorKind::Cancelled => MirilError::Asr(error.message),
    }
}

/// Reject audio exceeding the single-frame PCM wire ceiling before writing so
/// oversized clips return HTTP 400 (`InvalidInput`) instead of looking like a
/// runner crash.
fn check_audio_frame_size(sample_count: usize, sample_rate: u32) -> Result<(), MirilError> {
    let max_samples = MAX_FRAME_LEN / 4;
    if sample_count > max_samples {
        let rate = u64::from(sample_rate.max(1));
        let max_minutes = (max_samples as u64) / (rate * 60);
        let got_minutes = sample_count as f64 / (rate as f64 * 60.0);
        return Err(MirilError::InvalidInput(format!(
            "audio too long ({got_minutes:.1} minutes; maximum is {max_minutes} minutes)"
        )));
    }
    Ok(())
}

/// Resolve the `language` field sent on the wire from the per-request override,
/// the daemon's configured default, and the runner's advertised capabilities.
fn effective_language(
    ready: &ReadyOk,
    default_language: Option<&str>,
    requested: Option<String>,
) -> Option<String> {
    if let Some(lang) = requested {
        let trimmed = lang.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
            return None;
        }
        return Some(trimmed.to_string());
    }
    if ready.can_force_language
        && let Some(default) = default_language
        && (ready.languages.is_empty() || ready.languages.iter().any(|l| l == default))
    {
        return Some(default.to_string());
    }
    None
}

async fn transcribe_on_process(
    process: RunnerProcess,
    default_language: Option<String>,
    audio: AudioBuffer,
    language: Option<String>,
) -> Result<Transcription, MirilError> {
    check_audio_frame_size(audio.samples.len(), audio.sample_rate)?;
    let lang = effective_language(process.ready_info(), default_language.as_deref(), language);
    let duration_secs = audio.duration_secs().max(0.0);
    // ponytail: this deadline also counts time spent queued inside the
    // runner. Harmless with `parallel = 1` (the default); with more, start
    // the timer when the runner begins the job, or cap in-flight requests
    // per runner at 1.
    let deadline = process.deadline_base() + Duration::from_secs_f32(duration_secs);

    let reply = process
        .request(
            |id| {
                serde_json::to_vec(&RunnerRequest::Transcribe { id, language: lang })
                    .map_err(FrameError::from)
            },
            Some(RequestBinary::Pcm(audio.samples)),
            deadline,
        )
        .await?;

    match reply {
        ProcessReply::Ok(payload) => match serde_json::from_slice::<TranscribeOk>(&payload) {
            Ok(output) => Ok(Transcription {
                text: output.text,
                language: output.language,
                segments: output.segments,
                audio_duration_secs: output.duration_s,
                timings: Some(output.timings),
            }),
            Err(e) => {
                let msg = format!("runner protocol error (invalid JSON response: {e})");
                process.fail_protocol(msg.clone()).await;
                Err(MirilError::RunnerCrashed(msg))
            }
        },
        ProcessReply::Err(error) => Err(map_runner_error(error)),
    }
}

/// Transcription provider backed by a dedicated `miril-runner-transcribe` child process.
pub struct RunnerTranscriber {
    descriptor: ProviderDescriptor,
    process: RunnerProcess,
    default_language: Option<String>,
}

impl RunnerTranscriber {
    /// Spawn `miril-runner-transcribe` for `info` at `model_path` and wait for its
    /// `ready` handshake (with `opts.ready_timeout`, default 60 s).
    pub async fn spawn(
        info: &ModelInfo,
        model_path: &Path,
        default_language: Option<String>,
        opts: &RunnerSpawnOptions,
    ) -> Result<Self, MirilError> {
        let mut args = vec![
            OsString::from("--model"),
            model_path.as_os_str().to_os_string(),
            OsString::from("--threads"),
            OsString::from(opts.threads.to_string()),
            OsString::from("--backend"),
            OsString::from(&opts.backend),
        ];
        args.extend(opts.extra_args.iter().map(OsString::from));

        let process = RunnerProcess::spawn(RunnerProcessConfig {
            bin_name: TRANSCRIBE_RUNNER_BIN,
            runner_dir: opts.runner_dir.as_deref(),
            label: &info.reference,
            args,
            extra_env_prefixes: &["TRANSCRIBE_"],
            ready_timeout: opts.ready_timeout,
            deadline_base: opts.deadline_base,
        })
        .await?;

        let descriptor = ProviderDescriptor {
            id: info.reference.clone(),
            capabilities: vec![Capability::Transcribe],
            streaming: false,
            local: true,
            cost_hint: CostHint::Free,
        };

        Ok(Self {
            descriptor,
            process,
            default_language,
        })
    }

    /// `false` once the runner subprocess has exited or been killed.
    pub fn is_healthy(&self) -> bool {
        self.process.is_healthy()
    }

    /// Metadata reported by the runner in its startup handshake.
    pub fn info(&self) -> &RunnerInfo {
        self.process.info()
    }

    /// Full `ready` handshake payload from this runner.
    pub fn ready_info(&self) -> &ReadyOk {
        self.process.ready_info()
    }
}

impl Provider for RunnerTranscriber {
    fn descriptor(&self) -> &ProviderDescriptor {
        &self.descriptor
    }

    fn healthy(&self) -> bool {
        self.is_healthy()
    }

    fn runner_info(&self) -> Option<RunnerInfo> {
        Some(self.info().clone())
    }
}

impl Transcribe for RunnerTranscriber {
    fn transcribe(
        &self,
        audio: AudioBuffer,
        language: Option<String>,
    ) -> BoxFuture<'_, Result<Transcription, MirilError>> {
        let process = self.process.clone();
        let default_language = self.default_language.clone();
        Box::pin(
            async move { transcribe_on_process(process, default_language, audio, language).await },
        )
    }

    fn start_session(&self) -> TranscribeSession {
        let (audio_tx, mut audio_rx) = mpsc::channel::<Vec<f32>>(64);
        let (events_tx, events_rx) = mpsc::channel(1);
        let process = self.process.clone();
        let default_language = self.default_language.clone();
        tokio::spawn(async move {
            let mut samples = Vec::new();
            while let Some(chunk) = audio_rx.recv().await {
                samples.extend(chunk);
            }
            let event =
                transcribe_on_process(process, default_language, AudioBuffer::new(samples), None)
                    .await
                    .map(|t| {
                        TranscriptEvent::Final(TranscriptionSegment {
                            start: 0.0,
                            end: t.audio_duration_secs,
                            text: t.text,
                        })
                    });
            let _ = events_tx.send(event).await;
        });
        TranscribeSession {
            audio: audio_tx,
            events: events_rx,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_past_pcm_frame_limit_returns_invalid_input_naming_minutes() {
        let max_samples = MAX_FRAME_LEN / 4;
        assert!(check_audio_frame_size(max_samples, 16_000).is_ok());

        let err = check_audio_frame_size(max_samples + 1, 16_000).unwrap_err();
        match err {
            MirilError::InvalidInput(msg) => {
                assert!(
                    msg.contains("139 minutes"),
                    "expected limit in minutes in error message, got: {msg}"
                );
            }
            other => panic!("expected MirilError::InvalidInput, got {other:?}"),
        }
    }

    #[test]
    fn runner_error_kind_maps_invalid_input_and_inference() {
        let invalid = map_runner_error(RunnerError {
            kind: RunnerErrorKind::InvalidInput,
            message: "empty PCM audio".into(),
        });
        assert!(matches!(invalid, MirilError::InvalidInput(m) if m == "empty PCM audio"));

        let inference = map_runner_error(RunnerError {
            kind: RunnerErrorKind::Inference,
            message: "decoder failed".into(),
        });
        assert!(matches!(inference, MirilError::Asr(m) if m == "decoder failed"));
    }

    #[test]
    fn effective_language_respects_capabilities_and_auto_override() {
        let whisper_ready: ReadyOk = serde_json::from_value(serde_json::json!({
            "protocol": 1,
            "languages": ["en", "fr", "de"],
            "can_force_language": true
        }))
        .unwrap();
        // Default language applies when model can force language and supports it.
        assert_eq!(
            effective_language(&whisper_ready, Some("en"), None),
            Some("en".into())
        );
        // Explicit "auto" overrides the configured default.
        assert_eq!(
            effective_language(&whisper_ready, Some("en"), Some("auto".into())),
            None
        );
        // Explicit request language overrides default.
        assert_eq!(
            effective_language(&whisper_ready, Some("en"), Some("fr".into())),
            Some("fr".into())
        );
        // Default outside runtime language list does not force an unsupported code.
        assert_eq!(effective_language(&whisper_ready, Some("yue"), None), None);

        let parakeet_ready: ReadyOk = serde_json::from_value(serde_json::json!({
            "protocol": 1,
            "languages": ["en", "fr"],
            "can_force_language": false
        }))
        .unwrap();
        // Model that cannot force language ignores configured default.
        assert_eq!(effective_language(&parakeet_ready, Some("en"), None), None);
        // Explicit request hint is still forwarded.
        assert_eq!(
            effective_language(&parakeet_ready, Some("en"), Some("fr".into())),
            Some("fr".into())
        );
    }
}
