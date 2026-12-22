//! Adapter exposing a blocking [`AsrBackend`] as an async [`Transcribe`] provider.

use std::sync::Arc;

use miril_core::capability::{
    BoxFuture, Capability, CostHint, Provider, ProviderDescriptor, Transcribe, TranscribeSession,
    TranscriptEvent,
};
use miril_core::{AudioBuffer, MirilError, Transcription, TranscriptionSegment};
use tokio::sync::mpsc;

use crate::AsrBackend;

/// Runs a blocking backend on Tokio's blocking pool. Streaming sessions
/// buffer all audio and emit a single `Final` segment once input ends.
pub struct AsrTranscriber {
    backend: Arc<dyn AsrBackend>,
    descriptor: ProviderDescriptor,
}

impl AsrTranscriber {
    /// `local`: whether `backend` keeps audio on-device (the backend itself can't say).
    pub fn new(backend: Arc<dyn AsrBackend>, local: bool, cost_hint: CostHint) -> Self {
        let descriptor = ProviderDescriptor {
            id: backend.name().to_string(),
            capabilities: vec![Capability::Transcribe],
            streaming: false,
            local,
            cost_hint,
        };
        Self {
            backend,
            descriptor,
        }
    }
}

async fn run(
    backend: Arc<dyn AsrBackend>,
    audio: AudioBuffer,
    language: Option<String>,
) -> Result<Transcription, MirilError> {
    tokio::task::spawn_blocking(move || {
        backend.transcribe_with_language(&audio, language.as_deref())
    })
    .await
    .map_err(|e| MirilError::Asr(format!("transcription task failed: {e}")))?
}

impl Provider for AsrTranscriber {
    fn descriptor(&self) -> &ProviderDescriptor {
        &self.descriptor
    }
}

impl Transcribe for AsrTranscriber {
    fn transcribe(
        &self,
        audio: AudioBuffer,
        language: Option<String>,
    ) -> BoxFuture<'_, Result<Transcription, MirilError>> {
        Box::pin(run(self.backend.clone(), audio, language))
    }

    fn start_session(&self) -> TranscribeSession {
        let (audio_tx, mut audio_rx) = mpsc::channel::<Vec<f32>>(64);
        let (events_tx, events_rx) = mpsc::channel(1);
        let backend = self.backend.clone();
        tokio::spawn(async move {
            let mut samples = Vec::new();
            while let Some(chunk) = audio_rx.recv().await {
                samples.extend(chunk);
            }
            let event = run(backend, AudioBuffer::new(samples), None)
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
    use miril_core::LanguageCode;

    /// Echoes the sample count so tests can see all chunks arrived.
    struct CountBackend;

    impl AsrBackend for CountBackend {
        fn transcribe(&self, audio: &AudioBuffer) -> Result<Transcription, MirilError> {
            Ok(Transcription {
                text: audio.samples.len().to_string(),
                language: "en".into(),
                segments: vec![],
                audio_duration_secs: audio.duration_secs(),
                timings: None,
            })
        }
        fn name(&self) -> &str {
            "count"
        }
        fn supported_languages(&self) -> Vec<LanguageCode> {
            vec![]
        }
        fn is_streaming(&self) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn batch_and_session() {
        let t = AsrTranscriber::new(Arc::new(CountBackend), true, CostHint::Free);
        assert_eq!(t.descriptor().id, "count");
        let batch = t
            .transcribe(AudioBuffer::new(vec![0.0; 5]), None)
            .await
            .unwrap();
        assert_eq!(batch.text, "5");
        // A backend that cannot force a language refuses rather than ignores.
        let forced = t.transcribe(AudioBuffer::new(vec![0.0; 5]), Some("fr".into()));
        assert!(
            forced
                .await
                .unwrap_err()
                .to_string()
                .contains("cannot force")
        );

        let mut s = t.start_session();
        s.audio.send(vec![0.0; 8000]).await.unwrap();
        s.audio.send(vec![0.0; 8000]).await.unwrap();
        drop(s.audio);
        match s.events.recv().await.unwrap().unwrap() {
            TranscriptEvent::Final(seg) => {
                assert_eq!(seg.text, "16000");
                assert_eq!(seg.end, 1.0);
            }
            other => panic!("expected Final, got {other:?}"),
        }
        assert!(s.events.recv().await.is_none());
    }
}
