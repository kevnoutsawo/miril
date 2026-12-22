//! `mirild` — Miril's engine daemon.
//!
//! Serves the capability providers over an OpenAI-compatible API
//! (`/v1/audio/transcriptions`, `/v1/chat/completions`, `/v1/models`) and an
//! Ollama-style model API (`/api/pull`, `/api/ps`, `/api/delete`). Local
//! transcription models (Parakeet GGUF and Whisper `.bin`) run through the
//! `miril-runner-transcribe` subprocess supervised by [`runner_process::RunnerProcess`];
//! chat currently serves the configured polish backend (`miril-polish`) until
//! the `llama.cpp` runner lands.

pub mod api;
pub mod openapi;
pub mod runner;
pub mod runner_process;
pub mod scheduler;
pub mod security;
pub mod serve;

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::routing::{delete, get, post};
use miril_core::capability::{
    Capability, Chat, ProviderDescriptor, RoutePolicy, Transcribe, select_provider,
};
use miril_core::config::RoutingConfig;
use miril_models::{DownloadManager, HardwareProfile, ModelRegistry};

use crate::scheduler::Scheduler;
use crate::security::Security;

/// Model name the polish-backed chat provider is served under.
pub const POLISH_MODEL: &str = "miril-polish";

/// Deployment profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Profile {
    /// Loopback TCP + per-user unix socket; for one user's machine.
    Desktop,
    /// Explicit bind address; no auth yet (API key planned for Phase 5).
    Server,
}

pub struct AppState {
    pub profile: Profile,
    pub registry: ModelRegistry,
    pub downloads: DownloadManager,
    pub hw: HardwareProfile,
    pub scheduler: Arc<Scheduler>,
    pub routing: RoutingConfig,
    /// Transcription model tried first for default requests (`asr.model`).
    pub preferred_asr: String,
    /// Remote transcription, present only when routing may use the cloud.
    pub cloud_asr: Option<Arc<dyn Transcribe>>,
    /// Chat provider served as [`POLISH_MODEL`].
    pub chat: Option<Arc<dyn Chat>>,
    /// References with a pull in flight.
    pub pulls: Mutex<HashSet<String>>,
    pub max_upload_bytes: usize,
    pub security: Security,
}

/// The HTTP API. Every route sits behind the Host/Origin guard; JSON bodies
/// are capped at 1 MiB, audio uploads at `max_upload_bytes`.
pub fn router(state: Arc<AppState>) -> Router {
    let upload = DefaultBodyLimit::max(state.max_upload_bytes);
    let security = state.security.clone();
    Router::new()
        .route("/healthz", get(api::healthz))
        .route("/openapi.json", get(openapi::spec))
        .route("/v1/models", get(api::list_models))
        .route(
            "/v1/audio/transcriptions",
            post(api::transcriptions).layer(upload),
        )
        .route("/v1/chat/completions", post(api::chat_completions))
        .route("/api/pull", post(api::pull))
        .route("/api/ps", get(api::ps))
        .route("/api/delete", delete(api::delete_model))
        .layer(DefaultBodyLimit::max(1024 * 1024))
        .layer(axum::middleware::from_fn_with_state(
            security,
            security::guard,
        ))
        .with_state(state)
}

/// Why no provider could serve a request.
#[derive(Debug, PartialEq)]
pub enum RouteError {
    /// The requested model is not available here.
    NotFound(String),
    /// It exists, but the routing policy forbids it (local/cloud boundary).
    Denied { id: String, policy: RoutePolicy },
    /// No model was named and none is available under the policy.
    NoneAvailable(RoutePolicy),
}

/// Pick a provider: the named one if the policy allows it, otherwise the
/// policy's first choice. Never crosses the local/cloud boundary silently:
/// a named model the policy forbids is an error, not a substitution.
pub fn route<'a>(
    candidates: &'a [ProviderDescriptor],
    requested: Option<&str>,
    capability: Capability,
    policy: RoutePolicy,
) -> Result<&'a ProviderDescriptor, RouteError> {
    match requested {
        None => {
            select_provider(candidates, capability, policy).ok_or(RouteError::NoneAvailable(policy))
        }
        Some(id) => {
            let d = candidates
                .iter()
                .find(|d| d.id == id && d.capabilities.contains(&capability))
                .ok_or_else(|| RouteError::NotFound(id.to_string()))?;
            if policy.allows(d.local) {
                Ok(d)
            } else {
                Err(RouteError::Denied {
                    id: id.to_string(),
                    policy,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use miril_core::capability::CostHint;

    fn d(id: &str, cap: Capability, local: bool) -> ProviderDescriptor {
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

    #[test]
    fn routing() {
        use Capability::Transcribe as T;
        use RoutePolicy::*;
        let c = [d("openai", T, false), d("whisper:tiny", T, true)];
        let id = |r: Result<&ProviderDescriptor, RouteError>| r.map(|d| d.id.clone());

        assert_eq!(id(route(&c, None, T, LocalOnly)), Ok("whisper:tiny".into()));
        assert_eq!(id(route(&c, None, T, Cloud)), Ok("openai".into()));
        assert_eq!(
            id(route(&c, Some("openai"), T, PreferLocal)),
            Ok("openai".into())
        );
        // Named model outside the policy: refused, never swapped for another.
        assert_eq!(
            route(&c, Some("openai"), T, LocalOnly),
            Err(RouteError::Denied {
                id: "openai".into(),
                policy: LocalOnly
            })
        );
        assert_eq!(
            route(&c, Some("whisper:tiny"), T, Cloud),
            Err(RouteError::Denied {
                id: "whisper:tiny".into(),
                policy: Cloud
            })
        );
        assert_eq!(
            route(&c, Some("nope"), T, PreferLocal),
            Err(RouteError::NotFound("nope".into()))
        );
        assert_eq!(
            route(&c, Some("whisper:tiny"), Capability::Chat, PreferLocal),
            Err(RouteError::NotFound("whisper:tiny".into()))
        );
        let remote_only = [d("openai", T, false)];
        assert_eq!(
            route(&remote_only, None, T, LocalOnly),
            Err(RouteError::NoneAvailable(LocalOnly))
        );
    }
}
