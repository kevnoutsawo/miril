//! TOML-based configuration for Miril.

use serde::{Deserialize, Serialize};

/// Top-level Miril configuration, loaded from `~/.config/miril/config.toml`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MirilConfig {
    #[serde(default)]
    pub general: GeneralConfig,
    #[serde(default)]
    pub asr: AsrConfig,
    #[serde(default)]
    pub polish: PolishConfig,
    #[serde(default)]
    pub dictionary: DictionaryConfig,
    #[serde(default)]
    pub ui: UiConfig,
    #[serde(default)]
    pub inject: InjectConfig,
    #[serde(default)]
    pub daemon: DaemonConfig,
}

impl MirilConfig {
    /// Load configuration from a TOML string.
    pub fn from_toml(s: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(s)
    }

    /// Serialize configuration to a TOML string.
    pub fn to_toml(&self) -> Result<String, toml::ser::Error> {
        toml::to_string_pretty(self)
    }

    /// Load config from the default config file, or return defaults.
    pub fn load_or_default() -> Self {
        let path = config_file_path();
        if path.exists()
            && let Ok(contents) = std::fs::read_to_string(&path)
            && let Ok(mut config) = Self::from_toml(&contents)
        {
            // Move any plaintext API keys into the keychain, then rewrite the
            // file so the plaintext does not linger on disk.
            let asr = crate::secrets::ASR_CLOUD.migrate(&mut config.asr.cloud.api_key);
            let polish = crate::secrets::POLISH_CLOUD.migrate(&mut config.polish.cloud.api_key);
            // Only when nothing is left unmigrated: saving drops `api_key`, so
            // a key the keychain refused would otherwise be lost from disk.
            if (asr || polish)
                && config.asr.cloud.api_key.is_empty()
                && config.polish.cloud.api_key.is_empty()
                && let Err(e) = config.save()
            {
                tracing::warn!("failed to scrub plaintext API key from config: {e}");
            }
            return config;
        }
        Self::default()
    }

    /// Save this config to the default config file, preserving the existing
    /// file's comments and formatting (see [`Self::merge_into`]).
    pub fn save(&self) -> Result<(), std::io::Error> {
        let path = config_file_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let existing = std::fs::read_to_string(&path).unwrap_or_default();
        let toml_str = self
            .merge_into(&existing)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        std::fs::write(&path, toml_str)
    }

    /// Serialize into `existing` TOML: only changed values are rewritten
    /// (keeping their comments), missing keys are added, and keys the config
    /// no longer serializes (e.g. a legacy `api_key`) are removed. Falls back
    /// to a fresh serialization if `existing` is not valid TOML.
    pub fn merge_into(&self, existing: &str) -> Result<String, toml::ser::Error> {
        let fresh = self.to_toml()?;
        let (Ok(mut doc), Ok(new)) = (
            existing.parse::<toml_edit::Document>(),
            fresh.parse::<toml_edit::Document>(),
        ) else {
            return Ok(fresh);
        };
        merge_table(doc.as_table_mut(), new.as_table());
        Ok(doc.to_string())
    }
}

/// Recursively overlay `new` onto `old`, keeping `old`'s decor (comments,
/// whitespace) wherever a value is unchanged or replaced in place.
fn merge_table(old: &mut toml_edit::Table, new: &toml_edit::Table) {
    use toml_edit::Item;
    old.retain(|k, _| new.contains_key(k));
    for (key, new_item) in new.iter() {
        match (old.get_mut(key), new_item) {
            (Some(Item::Table(o)), Item::Table(n)) => merge_table(o, n),
            (Some(Item::Value(o)), Item::Value(n)) => {
                if !same_value(o, n) {
                    let decor = o.decor().clone();
                    *o = n.clone();
                    *o.decor_mut() = decor;
                }
            }
            (Some(o), n) => *o = n.clone(),
            (None, n) => {
                old.insert(key, n.clone());
            }
        }
    }
}

/// Semantic equality of two TOML values, ignoring formatting.
fn same_value(a: &toml_edit::Value, b: &toml_edit::Value) -> bool {
    let parse = |v: &toml_edit::Value| toml::from_str::<toml::Table>(&format!("v = {v}")).ok();
    parse(a) == parse(b)
}

/// Platform-appropriate config directory for Miril.
///
/// - Linux: `~/.config/miril/`
/// - macOS: `~/Library/Application Support/miril/`
/// - Windows: `%APPDATA%/miril/`
pub fn config_dir() -> std::path::PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("miril")
}

/// Path to the main config file (`config.toml`).
pub fn config_file_path() -> std::path::PathBuf {
    config_dir().join("config.toml")
}

/// Recording mode for audio capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RecordingMode {
    /// Record while the hotkey is held down.
    #[default]
    PushToTalk,
    /// Press hotkey to start, press again to stop.
    Toggle,
    /// Start on hotkey, stop automatically on silence (VAD).
    VadAuto,
}

/// General application settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub language: String,
    pub recording_mode: RecordingMode,
    pub hotkey: String,
    pub polish_enabled: bool,
    pub passthrough_mode: bool,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            language: "en".to_string(),
            recording_mode: RecordingMode::PushToTalk,
            hotkey: "Super+Shift+Space".to_string(),
            polish_enabled: true,
            passthrough_mode: false,
        }
    }
}

/// ASR backend configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AsrConfig {
    pub backend: String,
    pub model: String,
    pub device: String,
    #[serde(default)]
    pub cloud: AsrCloudConfig,
}

impl Default for AsrConfig {
    fn default() -> Self {
        Self {
            backend: "whisper".to_string(),
            model: "whisper-small".to_string(),
            device: "auto".to_string(),
            cloud: AsrCloudConfig::default(),
        }
    }
}

/// Cloud ASR provider configuration.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AsrCloudConfig {
    #[serde(default)]
    pub provider: String,
    /// Legacy plaintext key: read only to migrate it into the OS keychain
    /// (see [`crate::secrets`]), never written back to disk.
    #[serde(default, skip_serializing)]
    pub api_key: String,
    #[serde(default)]
    pub endpoint: String,
}

/// Polish (LLM) backend configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PolishConfig {
    pub backend: String,
    pub model: String,
    pub device: String,
    #[serde(default)]
    pub ollama: OllamaConfig,
    #[serde(default)]
    pub lmstudio: LmStudioConfig,
    #[serde(default)]
    pub cloud: PolishCloudConfig,
}

impl Default for PolishConfig {
    fn default() -> Self {
        Self {
            backend: "llama-cpp".to_string(),
            model: "phi-3-mini-Q4".to_string(),
            device: "auto".to_string(),
            ollama: OllamaConfig::default(),
            lmstudio: LmStudioConfig::default(),
            cloud: PolishCloudConfig::default(),
        }
    }
}

/// Ollama connection settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct OllamaConfig {
    pub host: String,
    pub model: String,
}

impl Default for OllamaConfig {
    fn default() -> Self {
        Self {
            host: "http://localhost:11434".to_string(),
            model: "phi3:mini".to_string(),
        }
    }
}

/// LM Studio connection settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LmStudioConfig {
    pub host: String,
    pub model: String,
}

impl Default for LmStudioConfig {
    fn default() -> Self {
        Self {
            host: "http://localhost:1234".to_string(),
            model: "default".to_string(),
        }
    }
}

/// Cloud LLM provider configuration.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PolishCloudConfig {
    #[serde(default)]
    pub provider: String,
    /// Legacy plaintext key: read only to migrate it into the OS keychain
    /// (see [`crate::secrets`]), never written back to disk.
    #[serde(default, skip_serializing)]
    pub api_key: String,
    #[serde(default)]
    pub model: String,
}

/// Custom dictionary settings.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DictionaryConfig {
    #[serde(default)]
    pub custom_words: Vec<String>,
}

/// Text-injection timing. The defaults are verified end-to-end on GNOME
/// Wayland; tighten them on a fast compositor to shave latency, or raise
/// them if pastes land in the wrong window or drop characters.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct InjectConfig {
    /// Wait after hiding the overlay before pasting, so the compositor can
    /// return keyboard focus to the target text field. Skipped when the
    /// overlay is an unmanaged X11/XWayland window, which never takes focus.
    pub focus_delay_ms: u64,
    /// Wait after setting the clipboard before synthesizing the paste
    /// keystroke, so the focused app observes the new selection.
    pub clipboard_settle_ms: u64,
    /// Wait after pasting before restoring the user's previous clipboard.
    pub restore_delay_ms: u64,
}

impl Default for InjectConfig {
    fn default() -> Self {
        Self {
            focus_delay_ms: 180,
            clipboard_settle_ms: 150,
            restore_delay_ms: 300,
        }
    }
}

/// `mirild` settings (`[daemon]`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DaemonConfig {
    /// TCP port. The desktop profile always binds 127.0.0.1.
    pub port: u16,
    /// Host header values accepted besides localhost / 127.0.0.1 / [::1]
    /// (DNS-rebinding guard). Add the server's DNS name for `--profile server`.
    pub allowed_hosts: Vec<String>,
    /// Browser origins allowed to call the API (CORS), e.g.
    /// "http://localhost:5173". Empty = browsers are refused.
    pub cors_origins: Vec<String>,
    /// How long an idle model stays loaded: "5m", "30s", "0" (unload after
    /// each request) or "-1" (never unload).
    pub keep_alive: String,
    /// Local inferences run at once (they compete for the same cores).
    pub parallel: usize,
    /// Upload limit for /v1/audio/transcriptions, in MB.
    pub max_upload_mb: usize,
    /// RAM left free for the rest of the system when loading models, in MB.
    pub memory_reserve_mb: u64,
    /// CPU threads for runner subprocesses. `0` = auto (physical core count).
    pub runner_threads: u32,
    /// Compute backend for runners: `"auto"`, `"cpu"`, or `"vulkan"`.
    pub runner_backend: String,
    /// Directory containing runner binaries. Empty = next to the `mirild` executable.
    pub runner_dir: String,
    /// Preload `asr.model` at daemon start when it resolves to a pulled runner
    /// model. Omitted (`None`) = `true` in desktop profile, `false` in server profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preload: Option<bool>,
    pub routing: RoutingConfig,
}

impl DaemonConfig {
    /// Effective preload setting for the active deployment profile.
    pub fn should_preload(&self, desktop: bool) -> bool {
        self.preload.unwrap_or(desktop)
    }
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            port: 7341,
            allowed_hosts: Vec::new(),
            cors_origins: Vec::new(),
            keep_alive: "5m".to_string(),
            parallel: 1,
            max_upload_mb: 25,
            memory_reserve_mb: 1024,
            runner_threads: 0,
            runner_backend: "auto".to_string(),
            runner_dir: String::new(),
            preload: None,
            routing: RoutingConfig::default(),
        }
    }
}

/// Per-capability local/cloud policy (`[daemon.routing]`). Default: local only.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RoutingConfig {
    pub transcribe: crate::capability::RoutePolicy,
    pub chat: crate::capability::RoutePolicy,
}

/// Overlay position on screen.
///
/// `None` disables the overlay entirely. The others place it on the primary
/// monitor (`CursorFollow` falls back to bottom-center). On native Wayland
/// (`MIRIL_NATIVE_WAYLAND=1`) the compositor decides instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OverlayPosition {
    #[default]
    BottomCenter,
    TopRight,
    CursorFollow,
    None,
}

/// UI configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    pub overlay_position: OverlayPosition,
    pub overlay_opacity: f64,
    pub theme: String,
    pub sound_on_start: bool,
    pub sound_on_complete: bool,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            overlay_position: OverlayPosition::BottomCenter,
            overlay_opacity: 0.85,
            theme: "auto".to_string(),
            sound_on_start: true,
            sound_on_complete: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_roundtrips_through_toml() {
        let config = MirilConfig::default();
        let toml_str = config.to_toml().expect("serialize");
        let parsed = MirilConfig::from_toml(&toml_str).expect("deserialize");
        assert_eq!(parsed.general.language, "en");
        assert_eq!(parsed.general.hotkey, "Super+Shift+Space");
        assert_eq!(parsed.asr.backend, "whisper");
        assert_eq!(parsed.polish.backend, "llama-cpp");
        assert_eq!(parsed.inject.focus_delay_ms, 180);
        assert_eq!(parsed.inject.clipboard_settle_ms, 150);
        assert_eq!(parsed.inject.restore_delay_ms, 300);
    }

    #[test]
    fn config_without_inject_section_gets_defaults() {
        let config = MirilConfig::from_toml("[general]\nlanguage = \"fr\"").expect("parse");
        assert_eq!(config.general.language, "fr");
        assert_eq!(config.inject.focus_delay_ms, 180);
    }

    #[test]
    fn api_keys_are_read_but_never_serialized() {
        let config = MirilConfig::from_toml(
            "[asr.cloud]\napi_key = \"sk-asr\"\n[polish.cloud]\napi_key = \"sk-pol\"",
        )
        .expect("parse");
        assert_eq!(config.asr.cloud.api_key, "sk-asr");
        assert_eq!(config.polish.cloud.api_key, "sk-pol");
        let out = config.to_toml().expect("serialize");
        assert!(!out.contains("api_key") && !out.contains("sk-"), "{out}");
    }

    #[test]
    fn save_preserves_comments_and_scrubs_api_key() {
        let existing = "# my settings\n[general]\n# keep me\nlanguage = \"fr\" # trailing\n\n[asr.cloud]\napi_key = \"sk-old\"\n";
        let mut config = MirilConfig::from_toml(existing).expect("parse");
        config.general.polish_enabled = false;
        let out = config.merge_into(existing).expect("merge");
        assert!(out.starts_with("# my settings\n"), "{out}");
        assert!(
            out.contains("# keep me\nlanguage = \"fr\" # trailing"),
            "{out}"
        );
        assert!(!out.contains("api_key") && !out.contains("sk-"), "{out}");
        let reparsed = MirilConfig::from_toml(&out).expect("reparse");
        assert!(!reparsed.general.polish_enabled);
        assert_eq!(reparsed.general.language, "fr");
    }

    #[test]
    fn daemon_section_parses() {
        let c = MirilConfig::from_toml(
            "[daemon]\nport = 9000\ncors_origins = [\"http://localhost:5173\"]\n\
             runner_threads = 6\nrunner_backend = \"cpu\"\nrunner_dir = \"/opt/miril\"\n\
             preload = false\n[daemon.routing]\nchat = \"prefer_local\"\n",
        )
        .expect("parse");
        assert_eq!(c.daemon.port, 9000);
        assert_eq!(c.daemon.keep_alive, "5m");
        assert_eq!(c.daemon.runner_threads, 6);
        assert_eq!(c.daemon.runner_backend, "cpu");
        assert_eq!(c.daemon.runner_dir, "/opt/miril");
        assert_eq!(c.daemon.preload, Some(false));
        assert!(!c.daemon.should_preload(true));
        assert!(!c.daemon.should_preload(false));
        assert_eq!(
            c.daemon.routing.chat,
            crate::capability::RoutePolicy::PreferLocal
        );
        assert_eq!(
            c.daemon.routing.transcribe,
            crate::capability::RoutePolicy::LocalOnly
        );
    }

    #[test]
    fn daemon_defaults_match_default_toml() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/default.toml");
        let src = std::fs::read_to_string(&path).expect("read config/default.toml");
        let from_file = MirilConfig::from_toml(&src).expect("parse config/default.toml");
        let def = DaemonConfig::default();
        assert_eq!(from_file.daemon.port, def.port);
        assert_eq!(from_file.daemon.allowed_hosts, def.allowed_hosts);
        assert_eq!(from_file.daemon.cors_origins, def.cors_origins);
        assert_eq!(from_file.daemon.keep_alive, def.keep_alive);
        assert_eq!(from_file.daemon.parallel, def.parallel);
        assert_eq!(from_file.daemon.max_upload_mb, def.max_upload_mb);
        assert_eq!(from_file.daemon.memory_reserve_mb, def.memory_reserve_mb);
        assert_eq!(from_file.daemon.runner_threads, def.runner_threads);
        assert_eq!(from_file.daemon.runner_backend, def.runner_backend);
        assert_eq!(from_file.daemon.runner_dir, def.runner_dir);
        assert_eq!(from_file.daemon.preload, def.preload);
        assert!(def.should_preload(true));
        assert!(!def.should_preload(false));
        assert_eq!(from_file.daemon.routing.transcribe, def.routing.transcribe);
        assert_eq!(from_file.daemon.routing.chat, def.routing.chat);
    }

    #[test]
    fn empty_toml_uses_defaults() {
        let config = MirilConfig::from_toml("").expect("parse empty");
        assert_eq!(config.general.language, "en");
        assert!(config.general.polish_enabled);
    }
}
