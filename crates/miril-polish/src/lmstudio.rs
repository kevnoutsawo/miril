//! LM Studio polish backend — connects to LM Studio's local
//! OpenAI-compatible endpoint.
//!
//! Very similar to [`CloudPolishBackend`](crate::CloudPolishBackend) but
//! with defaults tuned for LM Studio (localhost:1234) and a separate
//! struct for clarity and LM-Studio-specific configuration.

use miril_core::MirilError;
use serde::{Deserialize, Serialize};

use crate::prompt::build_chat_messages;
use crate::{PolishBackend, PolishContext};

/// Default LM Studio endpoint.
const DEFAULT_ENDPOINT: &str = "http://localhost:1234";

/// Default model name — LM Studio auto-selects the loaded model when
/// the model field is empty or matches the loaded model.
const DEFAULT_MODEL: &str = "default";

/// LM Studio polish backend.
///
/// Connects to a running LM Studio instance via its OpenAI-compatible
/// `/v1/chat/completions` endpoint and uses it for text cleanup.
#[derive(Debug, Clone)]
pub struct LmStudioBackend {
    endpoint: String,
    model: String,
    /// LM Studio typically does not require an API key, but one can
    /// be set if the user has configured authentication.
    api_key: Option<String>,
    /// Maximum tokens to generate.
    max_tokens: u32,
    /// Temperature for generation.
    temperature: f32,
}

/// A single message in the chat completions request.
#[derive(Serialize)]
struct ChatMessage {
    role: String,
    content: String,
}

/// Request body for `/v1/chat/completions`.
#[derive(Serialize)]
struct ChatCompletionRequest {
    model: String,
    messages: Vec<ChatMessage>,
    temperature: f32,
    max_tokens: u32,
}

/// Response from `/v1/chat/completions`.
#[derive(Deserialize)]
struct ChatCompletionResponse {
    choices: Vec<ChatChoice>,
}

/// A single choice in the response.
#[derive(Deserialize)]
struct ChatChoice {
    message: ChatResponseMessage,
}

/// The message content in a choice.
#[derive(Deserialize)]
struct ChatResponseMessage {
    content: String,
}

impl LmStudioBackend {
    /// Create a new LM Studio backend with default settings.
    ///
    /// Defaults to `http://localhost:1234` with no API key required.
    pub fn new() -> Self {
        Self {
            endpoint: DEFAULT_ENDPOINT.to_string(),
            model: DEFAULT_MODEL.to_string(),
            api_key: None,
            max_tokens: 2048,
            temperature: 0.1,
        }
    }

    /// Create a new LM Studio backend with custom endpoint and model.
    pub fn with_config(endpoint: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            model: model.into(),
            api_key: None,
            max_tokens: 2048,
            temperature: 0.1,
        }
    }

    /// Set the API endpoint URL.
    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = endpoint.into();
        self
    }

    /// Set the model name.
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    /// Set an API key (LM Studio usually does not require one).
    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = Some(api_key.into());
        self
    }

    /// Set the maximum number of tokens to generate.
    pub fn with_max_tokens(mut self, max_tokens: u32) -> Self {
        self.max_tokens = max_tokens;
        self
    }

    /// Set the generation temperature.
    pub fn with_temperature(mut self, temperature: f32) -> Self {
        self.temperature = temperature;
        self
    }
}

impl Default for LmStudioBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl PolishBackend for LmStudioBackend {
    fn polish(&self, raw_text: &str, context: &PolishContext) -> Result<String, MirilError> {
        if raw_text.trim().is_empty() {
            return Ok(String::new());
        }

        let chat_messages = build_chat_messages(raw_text, context);

        let messages: Vec<ChatMessage> = chat_messages
            .into_iter()
            .map(|(role, content)| ChatMessage { role, content })
            .collect();

        let url = format!(
            "{}/v1/chat/completions",
            self.endpoint.trim_end_matches('/')
        );

        let request_body = ChatCompletionRequest {
            model: self.model.clone(),
            messages,
            temperature: self.temperature,
            max_tokens: self.max_tokens,
        };

        tracing::debug!(
            "lm-studio polish: sending request to {} (model={})",
            url,
            self.model
        );

        let body = serde_json::to_vec(&request_body)
            .map_err(|e| MirilError::Polish(format!("failed to serialize request: {e}")))?;

        let mut request = crate::http_post(&url).header("Content-Type", "application/json");

        if let Some(ref api_key) = self.api_key {
            request = request.header("Authorization", &format!("Bearer {api_key}"));
        }

        let resp_str = request
            .send(body.as_slice())
            .map_err(|e| MirilError::Polish(format!("LM Studio request failed: {e}")))?
            .into_body()
            .read_to_string()
            .map_err(|e| MirilError::Polish(format!("failed to read LM Studio response: {e}")))?;

        let response: ChatCompletionResponse = serde_json::from_str(&resp_str)
            .map_err(|e| MirilError::Polish(format!("failed to parse LM Studio response: {e}")))?;

        let result = response
            .choices
            .into_iter()
            .next()
            .map(|c| c.message.content.trim().to_string())
            .ok_or_else(|| MirilError::Polish("LM Studio returned no choices".to_string()))?;

        tracing::debug!(
            "lm-studio polish: input {} chars -> output {} chars",
            raw_text.len(),
            result.len()
        );

        Ok(result)
    }

    fn name(&self) -> &str {
        "lm-studio"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_endpoint_is_localhost_1234() {
        let backend = LmStudioBackend::new();
        assert_eq!(backend.endpoint, "http://localhost:1234");
    }

    #[test]
    fn default_model_is_default() {
        let backend = LmStudioBackend::new();
        assert_eq!(backend.model, "default");
    }

    #[test]
    fn no_api_key_by_default() {
        let backend = LmStudioBackend::new();
        assert!(backend.api_key.is_none());
    }

    #[test]
    fn name_is_lm_studio() {
        let backend = LmStudioBackend::new();
        assert_eq!(backend.name(), "lm-studio");
    }

    #[test]
    fn empty_input_returns_empty() {
        let backend = LmStudioBackend::new();
        let ctx = PolishContext::default();
        let result = backend.polish("", &ctx).unwrap();
        assert_eq!(result, "");
    }

    #[test]
    fn whitespace_input_returns_empty() {
        let backend = LmStudioBackend::new();
        let ctx = PolishContext::default();
        let result = backend.polish("   ", &ctx).unwrap();
        assert_eq!(result, "");
    }

    #[test]
    fn with_config_constructor() {
        let backend = LmStudioBackend::with_config("http://host:5678", "my-model");
        assert_eq!(backend.endpoint, "http://host:5678");
        assert_eq!(backend.model, "my-model");
    }

    #[test]
    fn builder_methods() {
        let backend = LmStudioBackend::new()
            .with_endpoint("http://example.com:1234")
            .with_model("phi3")
            .with_api_key("sk-test")
            .with_max_tokens(4096)
            .with_temperature(0.5);
        assert_eq!(backend.endpoint, "http://example.com:1234");
        assert_eq!(backend.model, "phi3");
        assert_eq!(backend.api_key, Some("sk-test".to_string()));
        assert_eq!(backend.max_tokens, 4096);
        assert!((backend.temperature - 0.5).abs() < f32::EPSILON);
    }

    #[test]
    fn default_trait() {
        let backend = LmStudioBackend::default();
        assert_eq!(backend.endpoint, "http://localhost:1234");
        assert_eq!(backend.name(), "lm-studio");
    }
}
