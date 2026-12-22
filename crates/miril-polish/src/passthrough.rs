//! Passthrough backend — returns text unchanged.
//!
//! Used when the user wants raw transcription without any LLM processing.

use miril_core::MirilError;

use crate::{PolishBackend, PolishContext};

/// A no-op polish backend that returns the input text unchanged.
#[derive(Debug, Clone, Default)]
pub struct PassthroughBackend;

impl PassthroughBackend {
    /// Create a new passthrough backend.
    pub fn new() -> Self {
        Self
    }
}

impl PolishBackend for PassthroughBackend {
    fn polish(&self, raw_text: &str, _context: &PolishContext) -> Result<String, MirilError> {
        tracing::debug!(
            "passthrough: returning text unchanged ({} chars)",
            raw_text.len()
        );
        Ok(raw_text.to_string())
    }

    fn name(&self) -> &str {
        "passthrough"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn returns_text_unchanged() {
        let backend = PassthroughBackend::new();
        let ctx = PolishContext::default();
        let input = "um so like I went to the store you know";
        let result = backend.polish(input, &ctx).unwrap();
        assert_eq!(result, input);
    }

    #[test]
    fn preserves_empty_string() {
        let backend = PassthroughBackend::new();
        let ctx = PolishContext::default();
        let result = backend.polish("", &ctx).unwrap();
        assert_eq!(result, "");
    }

    #[test]
    fn preserves_unicode() {
        let backend = PassthroughBackend::new();
        let ctx = PolishContext::default();
        let input = "Bonjour, je suis alle au magasin";
        let result = backend.polish(input, &ctx).unwrap();
        assert_eq!(result, input);
    }

    #[test]
    fn name_is_passthrough() {
        let backend = PassthroughBackend::new();
        assert_eq!(backend.name(), "passthrough");
    }
}
