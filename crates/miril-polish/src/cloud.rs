//! Cloud polish backend — connects to any OpenAI-compatible API.
//!
//! Sends the polish prompt to a `/v1/chat/completions` endpoint and
//! returns the cleaned text. Works with OpenAI, Azure OpenAI, Groq,
//! Together, LM Studio, and other compatible providers.

use miril_core::MirilError;
use serde::{Deserialize, Serialize};

use crate::prompt::build_chat_messages;
use crate::{PolishBackend, PolishContext};

/// Default endpoint for OpenAI.
const DEFAULT_ENDPOINT: &str = "https://api.openai.com";

/// Default model.
const DEFAULT_MODEL: &str = "gpt-4o-mini";

/// Cloud-based polish backend using the OpenAI-compatible chat completions API.
#[derive(Debug, Clone)]
pub struct CloudPolishBackend {
    endpoint: String,
    api_key: String,
    model: String,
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

impl CloudPolishBackend {
    /// Create a new cloud backend with the given API key.
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            endpoint: DEFAULT_ENDPOINT.to_string(),
            api_key: api_key.into(),
            model: DEFAULT_MODEL.to_string(),
        }
    }

    /// Create a new cloud backend with full configuration.
    pub fn with_config(
        endpoint: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            endpoint: endpoint.into(),
            api_key: api_key.into(),
            model: model.into(),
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
}

impl PolishBackend for CloudPolishBackend {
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
            temperature: 0.1,
            max_tokens: 2048,
        };

        tracing::debug!(
            "cloud polish: sending request to {} (model={})",
            url,
            self.model
        );

        let body = serde_json::to_vec(&request_body)
            .map_err(|e| MirilError::Polish(format!("failed to serialize request: {e}")))?;
        let resp_str = crate::http_post(&url)
            .header("Content-Type", "application/json")
            .header("Authorization", &format!("Bearer {}", self.api_key))
            .send(body.as_slice())
            .map_err(|e| MirilError::Polish(format!("cloud API request failed: {e}")))?
            .into_body()
            .read_to_string()
            .map_err(|e| MirilError::Polish(format!("failed to read cloud response: {e}")))?;
        let response: ChatCompletionResponse = serde_json::from_str(&resp_str)
            .map_err(|e| MirilError::Polish(format!("failed to parse cloud API response: {e}")))?;

        let result = response
            .choices
            .into_iter()
            .next()
            .map(|c| c.message.content.trim().to_string())
            .ok_or_else(|| MirilError::Polish("cloud API returned no choices".to_string()))?;

        tracing::debug!(
            "cloud polish: input {} chars -> output {} chars",
            raw_text.len(),
            result.len()
        );

        Ok(result)
    }

    fn name(&self) -> &str {
        "cloud"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_input_returns_empty() {
        let backend = CloudPolishBackend::new("test-key");
        let ctx = PolishContext::default();
        let result = backend.polish("", &ctx).unwrap();
        assert_eq!(result, "");
    }

    #[test]
    fn whitespace_input_returns_empty() {
        let backend = CloudPolishBackend::new("test-key");
        let ctx = PolishContext::default();
        let result = backend.polish("   ", &ctx).unwrap();
        assert_eq!(result, "");
    }

    #[test]
    fn builder_methods() {
        let backend = CloudPolishBackend::new("key123")
            .with_endpoint("http://localhost:1234")
            .with_model("local-model");
        assert_eq!(backend.endpoint, "http://localhost:1234");
        assert_eq!(backend.model, "local-model");
        assert_eq!(backend.api_key, "key123");
    }

    #[test]
    fn with_config_constructor() {
        let backend = CloudPolishBackend::with_config("http://api.example.com", "sk-abc", "gpt-4o");
        assert_eq!(backend.endpoint, "http://api.example.com");
        assert_eq!(backend.api_key, "sk-abc");
        assert_eq!(backend.model, "gpt-4o");
    }

    #[test]
    fn name_is_cloud() {
        let backend = CloudPolishBackend::new("key");
        assert_eq!(backend.name(), "cloud");
    }
}
