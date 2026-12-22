//! Ollama backend — connects to a running Ollama instance via HTTP.
//!
//! Sends the polish prompt to Ollama's `/api/generate` endpoint and
//! returns the cleaned text.

use miril_core::MirilError;
use serde::{Deserialize, Serialize};

use crate::prompt::build_prompt;
use crate::{PolishBackend, PolishContext};

/// Default Ollama host address.
const DEFAULT_HOST: &str = "http://localhost:11434";

/// Default model to use with Ollama.
const DEFAULT_MODEL: &str = "phi3:mini";

/// Ollama-based polish backend.
///
/// Connects to a running Ollama instance and uses it for text cleanup.
#[derive(Debug, Clone)]
pub struct OllamaBackend {
    host: String,
    model: String,
}

/// Request body for Ollama's `/api/generate` endpoint.
#[derive(Serialize)]
struct OllamaGenerateRequest<'a> {
    model: &'a str,
    prompt: &'a str,
    stream: bool,
    options: OllamaOptions,
}

/// Generation options for Ollama.
#[derive(Serialize)]
struct OllamaOptions {
    temperature: f32,
    num_predict: i32,
}

/// Response from Ollama's `/api/generate` endpoint (non-streaming).
#[derive(Deserialize)]
struct OllamaGenerateResponse {
    response: String,
}

impl OllamaBackend {
    /// Create a new Ollama backend with default settings.
    pub fn new() -> Self {
        Self {
            host: DEFAULT_HOST.to_string(),
            model: DEFAULT_MODEL.to_string(),
        }
    }

    /// Create a new Ollama backend with custom host and model.
    pub fn with_config(host: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            model: model.into(),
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
}

impl Default for OllamaBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl PolishBackend for OllamaBackend {
    fn polish(&self, raw_text: &str, context: &PolishContext) -> Result<String, MirilError> {
        if raw_text.trim().is_empty() {
            return Ok(String::new());
        }

        let prompt = build_prompt(raw_text, context);

        let url = format!("{}/api/generate", self.host.trim_end_matches('/'));

        let request_body = OllamaGenerateRequest {
            model: &self.model,
            prompt: &prompt,
            stream: false,
            options: OllamaOptions {
                temperature: 0.1,
                num_predict: 2048,
            },
        };

        tracing::debug!(
            "ollama polish: sending request to {} (model={})",
            url,
            self.model
        );

        let body = serde_json::to_vec(&request_body)
            .map_err(|e| MirilError::Polish(format!("failed to serialize request: {e}")))?;
        let resp_str = crate::http_post(&url)
            .header("Content-Type", "application/json")
            .send(body.as_slice())
            .map_err(|e| MirilError::Polish(format!("ollama request failed: {e}")))?
            .into_body()
            .read_to_string()
            .map_err(|e| MirilError::Polish(format!("failed to read ollama response: {e}")))?;
        let response: OllamaGenerateResponse = serde_json::from_str(&resp_str)
            .map_err(|e| MirilError::Polish(format!("failed to parse ollama response: {e}")))?;

        let result = response.response.trim().to_string();

        tracing::debug!(
            "ollama polish: input {} chars -> output {} chars",
            raw_text.len(),
            result.len()
        );

        Ok(result)
    }

    fn name(&self) -> &str {
        "ollama"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_input_returns_empty() {
        let backend = OllamaBackend::new();
        let ctx = PolishContext::default();
        let result = backend.polish("", &ctx).unwrap();
        assert_eq!(result, "");
    }

    #[test]
    fn whitespace_input_returns_empty() {
        let backend = OllamaBackend::new();
        let ctx = PolishContext::default();
        let result = backend.polish("   ", &ctx).unwrap();
        assert_eq!(result, "");
    }

    #[test]
    fn builder_methods() {
        let backend = OllamaBackend::new()
            .with_host("http://example.com:11434")
            .with_model("llama3");
        assert_eq!(backend.host, "http://example.com:11434");
        assert_eq!(backend.model, "llama3");
    }

    #[test]
    fn with_config_constructor() {
        let backend = OllamaBackend::with_config("http://host:1234", "mymodel");
        assert_eq!(backend.host, "http://host:1234");
        assert_eq!(backend.model, "mymodel");
    }

    #[test]
    fn name_is_ollama() {
        let backend = OllamaBackend::new();
        assert_eq!(backend.name(), "ollama");
    }
}
