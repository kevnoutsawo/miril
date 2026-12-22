//! System prompt construction for the polish pipeline.
//!
//! The prompt instructs any LLM backend to clean up raw speech-to-text
//! output while preserving meaning, vocabulary, and intent.

use std::sync::OnceLock;

use crate::PolishContext;

/// Global user prompt override. When set, replaces the default
/// [`SYSTEM_PROMPT`] in all prompt-building functions.
static USER_PROMPT_OVERRIDE: OnceLock<String> = OnceLock::new();

/// Override the default system prompt with a user-supplied one.
///
/// This should be called early (e.g., during configuration loading).
/// Once set, the override cannot be changed for the lifetime of the process.
///
/// Returns `Ok(())` if the override was set, or `Err(prompt)` if an
/// override was already installed.
pub fn set_prompt_override(prompt: String) -> Result<(), String> {
    USER_PROMPT_OVERRIDE.set(prompt)
}

/// Returns the active system prompt — either the user override or the
/// built-in default.
pub fn active_system_prompt() -> &'static str {
    USER_PROMPT_OVERRIDE
        .get()
        .map(|s| s.as_str())
        .unwrap_or(SYSTEM_PROMPT)
}

/// Core system instruction for the polish task.
pub const SYSTEM_PROMPT: &str = "\
You are a speech-to-text post-processor. Your ONLY job is to clean up raw \
transcription text. Follow these rules strictly:

1. Remove filler words: um, uh, hmm, like (when used as filler), you know, \
   I mean (when used as filler), right (when used as filler), so (when used \
   as sentence-starter filler), well (when used as sentence-starter filler).
2. Collapse self-corrections: when the speaker restarts a thought \
   (\"I went to the -- I drove to the store\"), keep only the final version \
   (\"I drove to the store\"). Markers include \"I mean,\" \"no wait,\" \
   \"actually,\" \"sorry,\" \"let me rephrase,\" \"or rather\".
3. Fix grammar, punctuation, and capitalization. Add periods, commas, and \
   question marks where appropriate. Capitalize sentence beginnings and \
   proper nouns.
4. Preserve the speaker's original intent, meaning, vocabulary, and tone. \
   Do NOT paraphrase, summarize, or add information. Do NOT change technical \
   terms, names, or domain-specific words.
5. Do NOT add any commentary, explanation, or meta-text. Output ONLY the \
   cleaned text.
6. If the input is already clean, return it unchanged.
7. Preserve paragraph breaks if present.";

/// Build the full prompt string sent to the LLM, combining the system
/// instruction with context-specific additions and the raw text.
pub fn build_prompt(raw_text: &str, context: &PolishContext) -> String {
    let mut system = String::from(active_system_prompt());

    // Append language hint if not English.
    if !context.language.is_empty() && context.language != "en" {
        system.push_str(&format!(
            "\n\nThe transcription language is \"{}\". Preserve the language; \
             do not translate.",
            context.language
        ));
    }

    // Append style hint.
    if let Some(ref style) = context.style
        && !style.is_empty()
    {
        system.push_str(&format!("\n\nAdapt the tone to be {}.", style));
    }

    // Append target-application hint.
    if let Some(ref app) = context.target_app
        && !app.is_empty()
    {
        system.push_str(&format!(
            "\n\nThe text will be inserted into \"{}\". Adapt formatting \
                 accordingly (e.g., shorter sentences for chat apps, proper \
                 paragraphs for documents).",
            app
        ));
    }

    // Append custom dictionary.
    if !context.custom_words.is_empty() {
        system.push_str("\n\nCustom dictionary — always preserve these exact spellings: ");
        system.push_str(&context.custom_words.join(", "));
        system.push('.');
    }

    format!("{system}\n\n---\nRaw transcription:\n{raw_text}\n---\nCleaned text:\n")
}

/// Build a chat-style prompt as a vec of (role, content) pairs, suitable
/// for OpenAI-compatible `/v1/chat/completions` endpoints.
pub fn build_chat_messages(raw_text: &str, context: &PolishContext) -> Vec<(String, String)> {
    let mut system = String::from(active_system_prompt());

    if !context.language.is_empty() && context.language != "en" {
        system.push_str(&format!(
            "\n\nThe transcription language is \"{}\". Preserve the language; \
             do not translate.",
            context.language
        ));
    }

    if let Some(ref style) = context.style
        && !style.is_empty()
    {
        system.push_str(&format!("\n\nAdapt the tone to be {}.", style));
    }

    if let Some(ref app) = context.target_app
        && !app.is_empty()
    {
        system.push_str(&format!(
            "\n\nThe text will be inserted into \"{}\". Adapt formatting \
                 accordingly.",
            app
        ));
    }

    if !context.custom_words.is_empty() {
        system.push_str("\n\nCustom dictionary — always preserve these exact spellings: ");
        system.push_str(&context.custom_words.join(", "));
        system.push('.');
    }

    vec![
        ("system".to_string(), system),
        ("user".to_string(), raw_text.to_string()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_prompt_contains_system_instruction() {
        let ctx = PolishContext {
            language: "en".to_string(),
            ..Default::default()
        };
        let prompt = build_prompt("hello world", &ctx);
        assert!(prompt.contains("speech-to-text post-processor"));
        assert!(prompt.contains("hello world"));
    }

    #[test]
    fn prompt_includes_custom_words() {
        let ctx = PolishContext {
            language: "en".to_string(),
            custom_words: vec!["Miril".to_string(), "GGUF".to_string()],
            ..Default::default()
        };
        let prompt = build_prompt("test", &ctx);
        assert!(prompt.contains("Miril, GGUF"));
        assert!(prompt.contains("Custom dictionary"));
    }

    #[test]
    fn prompt_includes_language_hint_for_non_english() {
        let ctx = PolishContext {
            language: "fr".to_string(),
            ..Default::default()
        };
        let prompt = build_prompt("bonjour", &ctx);
        assert!(prompt.contains("transcription language is \"fr\""));
    }

    #[test]
    fn prompt_skips_language_hint_for_english() {
        let ctx = PolishContext {
            language: "en".to_string(),
            ..Default::default()
        };
        let prompt = build_prompt("hello", &ctx);
        assert!(!prompt.contains("transcription language"));
    }

    #[test]
    fn prompt_includes_style_hint() {
        let ctx = PolishContext {
            language: "en".to_string(),
            style: Some("formal".to_string()),
            ..Default::default()
        };
        let prompt = build_prompt("hey", &ctx);
        assert!(prompt.contains("Adapt the tone to be formal"));
    }

    #[test]
    fn prompt_includes_target_app() {
        let ctx = PolishContext {
            language: "en".to_string(),
            target_app: Some("Slack".to_string()),
            ..Default::default()
        };
        let prompt = build_prompt("hey", &ctx);
        assert!(prompt.contains("inserted into \"Slack\""));
    }

    #[test]
    fn active_system_prompt_returns_default_when_no_override() {
        // Without set_prompt_override, the default is used.
        let prompt = active_system_prompt();
        assert!(prompt.contains("speech-to-text post-processor"));
    }

    #[test]
    fn chat_messages_structure() {
        let ctx = PolishContext {
            language: "en".to_string(),
            ..Default::default()
        };
        let msgs = build_chat_messages("hello", &ctx);
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].0, "system");
        assert_eq!(msgs[1].0, "user");
        assert_eq!(msgs[1].1, "hello");
    }
}
