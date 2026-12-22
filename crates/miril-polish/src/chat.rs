//! Adapter exposing a blocking [`PolishBackend`] as an async [`Chat`] provider.

use std::sync::Arc;

use miril_core::capability::{
    Capability, Chat, ChatMessage, ChatRole, CostHint, Provider, ProviderDescriptor, ResultStream,
};
use tokio::sync::mpsc;

use crate::{PolishBackend, PolishContext};

/// Polishes the last user message and emits the result as a single delta.
/// System/assistant turns are ignored: the polish prompt is built by the backend.
pub struct PolishChat {
    backend: Arc<dyn PolishBackend>,
    context: PolishContext,
    descriptor: ProviderDescriptor,
}

impl PolishChat {
    /// `local`: whether `backend` keeps text on-device (the backend itself can't say).
    pub fn new(
        backend: Arc<dyn PolishBackend>,
        context: PolishContext,
        local: bool,
        cost_hint: CostHint,
    ) -> Self {
        let descriptor = ProviderDescriptor {
            id: backend.name().to_string(),
            capabilities: vec![Capability::Chat],
            streaming: false,
            local,
            cost_hint,
        };
        Self {
            backend,
            context,
            descriptor,
        }
    }
}

impl PolishChat {
    /// Expose the provider under a different id (e.g. a stable API model name).
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.descriptor.id = id.into();
        self
    }
}

impl Provider for PolishChat {
    fn descriptor(&self) -> &ProviderDescriptor {
        &self.descriptor
    }
}

impl Chat for PolishChat {
    fn chat(&self, messages: Vec<ChatMessage>) -> ResultStream<String> {
        let (tx, rx) = mpsc::channel(1);
        let text = messages
            .into_iter()
            .rfind(|m| m.role == ChatRole::User)
            .map(|m| m.content)
            .unwrap_or_default();
        let backend = self.backend.clone();
        let context = self.context.clone();
        tokio::task::spawn_blocking(move || {
            let _ = tx.blocking_send(backend.polish(&text, &context));
        });
        rx
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PassthroughBackend;

    #[tokio::test]
    async fn polishes_last_user_message() {
        let chat = PolishChat::new(
            Arc::new(PassthroughBackend::new()),
            PolishContext::default(),
            true,
            CostHint::Free,
        );
        let msg = |role, content: &str| ChatMessage {
            role,
            content: content.into(),
        };
        let mut rx = chat.chat(vec![
            msg(ChatRole::System, "sys"),
            msg(ChatRole::User, "first"),
            msg(ChatRole::Assistant, "reply"),
            msg(ChatRole::User, "second"),
        ]);
        assert_eq!(rx.recv().await.unwrap().unwrap(), "second");
        assert!(rx.recv().await.is_none());
    }
}
