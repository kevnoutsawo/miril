//! # miril-polish
//!
//! LLM text cleanup and formatting for Miril dictation mode.
//!
//! Provides a trait-based backend abstraction so that any LLM
//! (llama-cpp, Ollama, LM Studio, cloud APIs) can be used for
//! cleaning up raw transcriptions.
//!
//! ## Backends
//!
//! - [`PassthroughBackend`] — returns text unchanged (always available)
//! - [`OllamaBackend`] — connects to a running Ollama instance via HTTP
//! - [`CloudPolishBackend`] — connects to any OpenAI-compatible API
//! - `LlamaCppBackend` — local GGUF model inference (requires `llama-cpp` feature)

use miril_core::MirilError;

// ── Modules ──────────────────────────────────────────────────────────

pub mod prompt;

mod chat;
pub use chat::PolishChat;

pub mod select;

/// Hard cap on a polish HTTP round-trip. Polish is optional: past this the
/// pipeline injects the raw transcription instead of making the user wait.
// ponytail: fixed cap; make it a config key if slow CPU-only users need longer.
const HTTP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);

/// POST request with the polish timeout applied.
fn http_post(url: &str) -> ureq::RequestBuilder<ureq::typestate::WithBody> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(HTTP_TIMEOUT))
        .build()
        .into();
    agent.post(url)
}

mod passthrough;
pub use passthrough::PassthroughBackend;

mod ollama;
pub use ollama::OllamaBackend;

mod cloud;
pub use cloud::CloudPolishBackend;

mod lmstudio;
pub use lmstudio::LmStudioBackend;

#[cfg(feature = "llama-cpp")]
mod llamacpp;
#[cfg(feature = "llama-cpp")]
pub use llamacpp::LlamaCppBackend;

// ── Core types ───────────────────────────────────────────────────────

/// Context provided to the polish backend for tone/style adaptation.
#[derive(Debug, Clone, Default)]
pub struct PolishContext {
    /// Name of the currently focused application (if detectable).
    pub target_app: Option<String>,
    /// Language of the transcription.
    pub language: String,
    /// User style preferences (e.g., "formal", "casual").
    pub style: Option<String>,
    /// Custom dictionary words to preserve.
    pub custom_words: Vec<String>,
}

/// Trait that all polish (LLM) backends must implement.
pub trait PolishBackend: Send + Sync {
    /// Polish the raw transcription text, removing filler words,
    /// fixing grammar, and adapting tone to context.
    fn polish(&self, raw_text: &str, context: &PolishContext) -> Result<String, MirilError>;

    /// Human-readable name of this backend.
    fn name(&self) -> &str;
}

// ── Backend selection ────────────────────────────────────────────────

/// Which polish backend to use.
#[derive(Debug, Clone)]
pub enum PolishBackendKind {
    /// No LLM processing — return raw text.
    Passthrough,

    /// Local llama.cpp inference from a GGUF model file.
    /// Fields: (model_path, n_gpu_layers)
    #[cfg(feature = "llama-cpp")]
    LlamaCpp {
        model_path: String,
        n_gpu_layers: u32,
    },

    /// Ollama HTTP backend.
    /// Fields: (host, model)
    Ollama { host: String, model: String },

    /// OpenAI-compatible cloud API.
    /// Fields: (endpoint, api_key, model)
    Cloud {
        endpoint: String,
        api_key: String,
        model: String,
    },

    /// LM Studio local backend.
    /// Fields: (endpoint, model)
    LmStudio { endpoint: String, model: String },
}

impl PolishBackendKind {
    /// Whether text stays on this machine: no cloud API, a loopback host,
    /// and not an Ollama cloud-proxied model (`*:cloud`, `*-cloud`).
    // ponytail: name heuristic for Ollama remote models; use /api/show's
    // remote_host if Ollama adds other remote naming schemes.
    pub fn is_local(&self) -> bool {
        match self {
            Self::Passthrough => true,
            #[cfg(feature = "llama-cpp")]
            Self::LlamaCpp { .. } => true,
            Self::Ollama { host, model } => is_loopback_url(host) && !model.ends_with("cloud"),
            Self::LmStudio { endpoint, .. } => is_loopback_url(endpoint),
            Self::Cloud { .. } => false,
        }
    }
}

/// `http(s)://localhost|127.x.y.z|[::1][:port][/...]`.
pub fn is_loopback_url(url: &str) -> bool {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .unwrap_or(url);
    let authority = rest.split('/').next().unwrap_or_default();
    let host = if let Some(v6) = authority.strip_prefix('[') {
        v6.split(']').next().unwrap_or_default()
    } else {
        authority.split(':').next().unwrap_or_default()
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Factory function: create a boxed [`PolishBackend`] from a [`PolishBackendKind`].
pub fn create_polish_backend(
    kind: PolishBackendKind,
) -> Result<Box<dyn PolishBackend>, MirilError> {
    match kind {
        PolishBackendKind::Passthrough => {
            tracing::info!("using passthrough polish backend (no LLM)");
            Ok(Box::new(PassthroughBackend::new()))
        }

        #[cfg(feature = "llama-cpp")]
        PolishBackendKind::LlamaCpp {
            model_path,
            n_gpu_layers,
        } => {
            tracing::info!(
                "using llama-cpp polish backend: model={}, gpu_layers={}",
                model_path,
                n_gpu_layers
            );
            let backend = LlamaCppBackend::new(&model_path, n_gpu_layers)?;
            Ok(Box::new(backend))
        }

        PolishBackendKind::Ollama { host, model } => {
            tracing::info!(
                "using ollama polish backend: host={}, model={}",
                host,
                model
            );
            let backend = OllamaBackend::with_config(host, model);
            Ok(Box::new(backend))
        }

        PolishBackendKind::Cloud {
            endpoint,
            api_key,
            model,
        } => {
            tracing::info!(
                "using cloud polish backend: endpoint={}, model={}",
                endpoint,
                model
            );
            let backend = CloudPolishBackend::with_config(endpoint, api_key, model);
            Ok(Box::new(backend))
        }

        PolishBackendKind::LmStudio { endpoint, model } => {
            tracing::info!(
                "using lm-studio polish backend: endpoint={}, model={}",
                endpoint,
                model
            );
            let backend = LmStudioBackend::with_config(endpoint, model);
            Ok(Box::new(backend))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factory_creates_passthrough() {
        let backend = create_polish_backend(PolishBackendKind::Passthrough).unwrap();
        assert_eq!(backend.name(), "passthrough");
        let ctx = PolishContext::default();
        let result = backend.polish("hello world", &ctx).unwrap();
        assert_eq!(result, "hello world");
    }

    #[test]
    fn factory_creates_ollama() {
        let backend = create_polish_backend(PolishBackendKind::Ollama {
            host: "http://localhost:11434".to_string(),
            model: "phi3:mini".to_string(),
        })
        .unwrap();
        assert_eq!(backend.name(), "ollama");
    }

    #[test]
    fn factory_creates_cloud() {
        let backend = create_polish_backend(PolishBackendKind::Cloud {
            endpoint: "https://api.openai.com".to_string(),
            api_key: "sk-test".to_string(),
            model: "gpt-4o-mini".to_string(),
        })
        .unwrap();
        assert_eq!(backend.name(), "cloud");
    }

    #[test]
    fn factory_creates_lmstudio() {
        let backend = create_polish_backend(PolishBackendKind::LmStudio {
            endpoint: "http://localhost:1234".to_string(),
            model: "phi3".to_string(),
        })
        .unwrap();
        assert_eq!(backend.name(), "lm-studio");
    }

    #[test]
    fn locality() {
        let ollama = |host: &str, model: &str| PolishBackendKind::Ollama {
            host: host.into(),
            model: model.into(),
        };
        assert!(ollama("http://localhost:11434", "phi3:mini").is_local());
        assert!(ollama("http://[::1]:11434", "phi3:mini").is_local());
        assert!(!ollama("http://localhost:11434", "glm-4.7:cloud").is_local());
        assert!(!ollama("http://gpu-box:11434", "phi3:mini").is_local());
        assert!(!ollama("http://127.0.0.1.evil.com", "phi3").is_local());
        assert!(PolishBackendKind::Passthrough.is_local());
        assert!(
            !PolishBackendKind::Cloud {
                endpoint: "https://api.openai.com".into(),
                api_key: String::new(),
                model: String::new()
            }
            .is_local()
        );
    }

    #[test]
    fn polish_context_default_has_empty_language() {
        let ctx = PolishContext::default();
        assert_eq!(ctx.language, "");
        assert!(ctx.target_app.is_none());
        assert!(ctx.style.is_none());
        assert!(ctx.custom_words.is_empty());
    }

    #[test]
    fn polish_backend_trait_is_object_safe() {
        // Verify we can create a trait object — this is a compile-time check.
        fn _accepts_dyn(_b: &dyn PolishBackend) {}
    }
}
