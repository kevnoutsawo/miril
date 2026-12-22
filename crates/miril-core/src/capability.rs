//! Async streaming capability traits and local/cloud routing.
//!
//! These are the provider-facing interfaces `mirild` will serve. The older
//! blocking traits (`AsrBackend`, `PolishBackend`) still drive the desktop
//! pipeline; thin adapters in `miril-asr` / `miril-polish` expose them here.
//!
//! The traits stay dyn-compatible (a daemon holds heterogeneous providers in one
//! registry), so instead of `async fn` they return a boxed future or a
//! `tokio::sync::mpsc` receiver. Streaming methods spawn onto the current Tokio
//! runtime and must be called from inside one.

use std::future::Future;
use std::pin::Pin;

use tokio::sync::mpsc;

use crate::{AudioBuffer, MirilError, Transcription, TranscriptionSegment};

/// A boxed, `Send` future — what `async fn` desugars to, minus the dyn restriction.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A stream of results, delivered over a channel. `None` from `recv()` = end of stream.
pub type ResultStream<T> = mpsc::Receiver<Result<T, MirilError>>;

/// What a provider can do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capability {
    Transcribe,
    Chat,
    Synthesize,
    Vad,
}

/// Rough price signal for the UI and router.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CostHint {
    /// Runs on hardware the user already owns.
    Free,
    /// Billed per request / token / minute by a remote service.
    Metered,
}

/// Static facts about a provider, used for routing and display.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderDescriptor {
    /// Stable identifier (e.g. "whisper-small", "openai").
    pub id: String,
    pub capabilities: Vec<Capability>,
    /// Emits incremental results (partials / tokens / audio chunks) rather than one final result.
    pub streaming: bool,
    /// `true` = data never leaves the device.
    pub local: bool,
    pub cost_hint: CostHint,
}

/// Common supertrait: every provider describes itself.
pub trait Provider: Send + Sync {
    fn descriptor(&self) -> &ProviderDescriptor;

    /// `false` once a subprocess-backed provider has exited and must be replaced.
    fn healthy(&self) -> bool {
        true
    }

    /// Runtime process metadata for subprocess-backed providers (`None` for in-process / cloud).
    fn runner_info(&self) -> Option<crate::runner::RunnerInfo> {
        None
    }
}

impl Provider for ProviderDescriptor {
    fn descriptor(&self) -> &ProviderDescriptor {
        self
    }
}

// ── Transcribe ───────────────────────────────────────────────────────

/// An event from a streaming transcription session.
#[derive(Debug, Clone)]
pub enum TranscriptEvent {
    /// Hypothesis for the in-progress utterance; may be revised.
    Partial(String),
    /// Committed segment; will not change.
    Final(TranscriptionSegment),
}

/// A live transcription session. Push 16 kHz mono f32 chunks into `audio`;
/// drop it to signal end of input. Read results from `events` until `None`.
pub struct TranscribeSession {
    pub audio: mpsc::Sender<Vec<f32>>,
    pub events: ResultStream<TranscriptEvent>,
}

pub trait Transcribe: Provider {
    /// Transcribe a complete buffer. `language`: code to force, "auto" to
    /// detect, `None` for the provider's configured default.
    fn transcribe(
        &self,
        audio: AudioBuffer,
        language: Option<String>,
    ) -> BoxFuture<'_, Result<Transcription, MirilError>>;

    /// Open a streaming session.
    fn start_session(&self) -> TranscribeSession;
}

// ── Chat ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatRole {
    System,
    User,
    Assistant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub content: String,
}

pub trait Chat: Provider {
    /// Stream the reply as text deltas.
    fn chat(&self, messages: Vec<ChatMessage>) -> ResultStream<String>;
}

// ── Synthesize ───────────────────────────────────────────────────────

pub trait Synthesize: Provider {
    /// Stream synthesized audio for `text`, in playback order.
    fn synthesize(&self, text: String) -> ResultStream<AudioBuffer>;
}

// ── Vad ──────────────────────────────────────────────────────────────

/// Voice activity detection. Stateful (models like Silero carry context
/// between frames), so use one instance per audio stream.
pub trait Vad: Provider {
    /// Probability in `[0, 1]` that `frame` contains speech.
    fn speech_probability(&mut self, frame: &[f32]) -> Result<f32, MirilError>;
}

// ── Routing ──────────────────────────────────────────────────────────

/// Per-capability routing policy. Never falls back silently across the
/// local/cloud boundary beyond what the policy itself allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutePolicy {
    /// Only on-device providers. Never returns a non-local provider.
    #[default]
    LocalOnly,
    /// On-device if available, otherwise remote.
    PreferLocal,
    /// Remote only; the user chose cloud explicitly, so no local substitute.
    Cloud,
}

impl RoutePolicy {
    /// Whether this policy may use a provider with the given locality.
    pub fn allows(self, local: bool) -> bool {
        match self {
            RoutePolicy::LocalOnly => local,
            RoutePolicy::PreferLocal => true,
            RoutePolicy::Cloud => !local,
        }
    }
}

/// Pick the first provider offering `capability` that `policy` allows.
/// Order of `providers` is the user's preference order within each tier.
pub fn select_provider<'a, P: Provider + ?Sized + 'a>(
    providers: impl IntoIterator<Item = &'a P>,
    capability: Capability,
    policy: RoutePolicy,
) -> Option<&'a P> {
    let mut fallback = None;
    for p in providers {
        let d = p.descriptor();
        if !d.capabilities.contains(&capability) {
            continue;
        }
        match (policy, d.local) {
            (RoutePolicy::LocalOnly | RoutePolicy::PreferLocal, true)
            | (RoutePolicy::Cloud, false) => return Some(p),
            (RoutePolicy::PreferLocal, false) => {
                fallback.get_or_insert(p);
            }
            _ => {}
        }
    }
    fallback
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desc(id: &str, cap: Capability, local: bool) -> ProviderDescriptor {
        ProviderDescriptor {
            id: id.into(),
            capabilities: vec![cap],
            streaming: false,
            local,
            cost_hint: if local {
                CostHint::Free
            } else {
                CostHint::Metered
            },
        }
    }

    fn pick(ps: &[ProviderDescriptor], cap: Capability, policy: RoutePolicy) -> Option<&str> {
        select_provider(ps, cap, policy).map(|d| d.id.as_str())
    }

    #[test]
    fn local_only_never_returns_remote() {
        let ps = [desc("cloud", Capability::Transcribe, false)];
        assert_eq!(
            pick(&ps, Capability::Transcribe, RoutePolicy::LocalOnly),
            None
        );
    }

    #[test]
    fn local_only_picks_local_even_if_listed_after_remote() {
        let ps = [
            desc("cloud", Capability::Transcribe, false),
            desc("whisper", Capability::Transcribe, true),
        ];
        assert_eq!(
            pick(&ps, Capability::Transcribe, RoutePolicy::LocalOnly),
            Some("whisper")
        );
    }

    #[test]
    fn prefer_local_falls_back_to_first_remote() {
        let ps = [
            desc("cloud-a", Capability::Chat, false),
            desc("cloud-b", Capability::Chat, false),
            desc("whisper", Capability::Transcribe, true),
        ];
        assert_eq!(
            pick(&ps, Capability::Chat, RoutePolicy::PreferLocal),
            Some("cloud-a")
        );
        let ps = [ps[0].clone(), desc("ollama", Capability::Chat, true)];
        assert_eq!(
            pick(&ps, Capability::Chat, RoutePolicy::PreferLocal),
            Some("ollama")
        );
    }

    #[test]
    fn cloud_never_substitutes_local() {
        let ps = [desc("whisper", Capability::Transcribe, true)];
        assert_eq!(pick(&ps, Capability::Transcribe, RoutePolicy::Cloud), None);
        let ps = [ps[0].clone(), desc("openai", Capability::Transcribe, false)];
        assert_eq!(
            pick(&ps, Capability::Transcribe, RoutePolicy::Cloud),
            Some("openai")
        );
    }

    #[test]
    fn allows_matrix() {
        use RoutePolicy::*;
        assert!(LocalOnly.allows(true) && !LocalOnly.allows(false));
        assert!(PreferLocal.allows(true) && PreferLocal.allows(false));
        assert!(!Cloud.allows(true) && Cloud.allows(false));
    }

    #[test]
    fn capability_filter() {
        let ps = [desc("kokoro", Capability::Synthesize, true)];
        assert_eq!(pick(&ps, Capability::Vad, RoutePolicy::PreferLocal), None);
    }
}
