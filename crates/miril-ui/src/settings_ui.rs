//! Glue between the Slint `SettingsWindow` and `MirilConfig`.
//!
//! Lives in the binary (not the lib) because the Slint-generated types are
//! produced by `slint::include_modules!()` at the binary crate root.

use std::cell::RefCell;
use std::rc::Rc;

use miril_core::MirilConfig;
use miril_core::config::RecordingMode;
use miril_core::secrets;
use miril_models::{
    HardwareProfile, HardwareProfiler, ModelKind, ModelRegistry, RecommendationTier,
    registry::asr_backend_for_model,
};
use slint::{ComponentHandle, ModelRc, VecModel};

use miril_ui::cli::display::format_ram;

use crate::SettingsWindow;

/// Languages offered in the dropdown: (BCP-47 code, display name). The first
/// entry is auto-detect (empty/"auto" in config).
const LANGUAGES: &[(&str, &str)] = &[
    ("auto", "Auto-detect"),
    ("en", "English"),
    ("fr", "French"),
    ("de", "German"),
    ("es", "Spanish"),
    ("it", "Italian"),
    ("pt", "Portuguese"),
    ("nl", "Dutch"),
    ("ru", "Russian"),
    ("zh", "Chinese"),
    ("ja", "Japanese"),
    ("ko", "Korean"),
    ("ar", "Arabic"),
    ("hi", "Hindi"),
    ("tr", "Turkish"),
];

/// Shared state the backend-change callbacks mutate: the model ids parallel to
/// each dropdown's display labels (so Save can map the selected index → id).
#[derive(Default)]
struct ModelIds {
    asr: Vec<String>,
    polish: Vec<String>,
}

struct Shared {
    registry: ModelRegistry,
    hw: HardwareProfile,
    ids: RefCell<ModelIds>,
    /// Ollama server URL, for listing installed models live.
    ollama_host: String,
}

/// Create a settings window populated from the on-disk config, with the Save
/// button wired to write it back. The caller decides what Close does
/// (hide vs. quit) via `on_close_settings`.
pub fn create() -> Result<SettingsWindow, slint::PlatformError> {
    let win = SettingsWindow::new()?;
    let config = MirilConfig::load_or_default();

    let shared = Rc::new(Shared {
        registry: ModelRegistry::with_default_models(),
        hw: HardwareProfiler::detect(),
        ids: RefCell::new(ModelIds::default()),
        ollama_host: config.polish.ollama.host.clone(),
    });

    populate(&win, &config, &shared);

    // Repopulate the model dropdown when a backend changes.
    {
        let weak = win.as_weak();
        let shared = shared.clone();
        win.on_asr_backend_changed(move |backend| {
            if let Some(win) = weak.upgrade() {
                let (labels, ids, idx) = model_choices(&shared, ModelKind::Asr, &backend, "");
                shared.ids.borrow_mut().asr = ids;
                win.set_asr_models(string_model(labels));
                win.set_asr_model_index(idx);
            }
        });
    }
    {
        let weak = win.as_weak();
        let shared = shared.clone();
        win.on_polish_backend_changed(move |backend| {
            if let Some(win) = weak.upgrade() {
                let (labels, ids, idx) = model_choices(&shared, ModelKind::Polish, &backend, "");
                shared.ids.borrow_mut().polish = ids;
                win.set_polish_models(string_model(labels));
                win.set_polish_model_index(idx);
            }
        });
    }

    // Live hotkey capture: split the combo into caps for display.
    {
        let weak = win.as_weak();
        win.on_hotkey_captured(move |combo| {
            if let Some(win) = weak.upgrade() {
                win.set_hotkey_keys(string_model(hotkey_caps(&combo)));
            }
        });
    }

    // Play the matching cue when a sound toggle is switched on, so the user
    // learns to recognize it.
    win.on_preview_start_sound(|| {
        miril_audio::feedback::play(miril_audio::feedback::Cue::Start);
    });
    win.on_preview_complete_sound(|| {
        miril_audio::feedback::play(miril_audio::feedback::Cue::Complete);
    });

    let weak = win.as_weak();
    let shared_save = shared.clone();
    win.on_save_settings(move || {
        let Some(win) = weak.upgrade() else { return };
        // Re-load and overlay the edited fields, so settings the UI doesn't
        // expose (cloud endpoints, inject timing, …) survive the round-trip.
        let mut config = MirilConfig::load_or_default();
        collect(&win, &mut config, &shared_save);
        match config
            .save()
            .map_err(|e| e.to_string())
            .and_then(|()| save_keys(&win))
        {
            Ok(()) => {
                tracing::info!("settings saved");
                win.set_status_text("Saved — restart Miril to apply.".into());
            }
            Err(e) => {
                tracing::error!("failed to save settings: {e}");
                win.set_status_text(format!("Save failed: {e}").into());
            }
        }
    });

    Ok(win)
}

/// Message the dictation process passes to `miril settings` when it can't
/// start, shown in the status line.
pub const STATUS_ENV: &str = "MIRIL_SETTINGS_STATUS";

/// Run the settings window standalone (`miril settings`). Blocks until the
/// window is closed. Stays native on Wayland (crisp under fractional
/// scaling); only the dictation process moves to XWayland for its overlay.
pub fn run_standalone() -> Result<(), Box<dyn std::error::Error>> {
    let start = std::time::Instant::now();
    miril_ui::overlay::select_backend(false)?;
    let win = create()?;
    if let Ok(status) = std::env::var(STATUS_ENV) {
        win.set_status_text(status.into());
    }
    win.on_close_settings(|| {
        slint::quit_event_loop().ok();
    });
    // Startup cost, logged once. The software renderer has no notifier.
    let mut logged = false;
    let _ = win.window().set_rendering_notifier(move |state, _| {
        if !logged && matches!(state, slint::RenderingState::AfterRendering) {
            logged = true;
            tracing::info!(
                "settings: first frame {:.0} ms after start",
                start.elapsed().as_secs_f64() * 1e3
            );
        }
    });
    win.show()?;
    slint::run_event_loop()?;
    Ok(())
}

/// Copy config values into the window's properties.
fn populate(win: &SettingsWindow, config: &MirilConfig, shared: &Rc<Shared>) {
    win.set_version(env!("CARGO_PKG_VERSION").into());
    win.set_languages(string_model(
        LANGUAGES
            .iter()
            .map(|(_, name)| (*name).to_string())
            .collect(),
    ));
    win.set_language_index(language_index(&config.general.language));

    win.set_hotkey_keys(string_model(hotkey_caps(&config.general.hotkey)));

    win.set_current_recording_mode(match config.general.recording_mode {
        RecordingMode::PushToTalk => 0,
        RecordingMode::Toggle => 1,
        RecordingMode::VadAuto => 2,
    });
    win.set_polish_enabled(config.general.polish_enabled);

    win.set_asr_backend(config.asr.backend.clone().into());
    let (labels, ids, idx) = model_choices(
        shared,
        ModelKind::Asr,
        &config.asr.backend,
        &config.asr.model,
    );
    shared.ids.borrow_mut().asr = ids;
    win.set_asr_models(string_model(labels));
    win.set_asr_model_index(idx);

    win.set_polish_backend(config.polish.backend.clone().into());
    let (labels, ids, idx) = model_choices(
        shared,
        ModelKind::Polish,
        &config.polish.backend,
        &config.polish.model,
    );
    shared.ids.borrow_mut().polish = ids;
    win.set_polish_models(string_model(labels));
    win.set_polish_model_index(idx);

    win.set_custom_words(config.dictionary.custom_words.join(", ").into());
    win.set_overlay_opacity(config.ui.overlay_opacity as f32);
    win.set_sound_on_start(config.ui.sound_on_start);
    win.set_sound_on_complete(config.ui.sound_on_complete);

    win.set_asr_key_saved(secrets::ASR_CLOUD.is_stored());
    win.set_polish_key_saved(secrets::POLISH_CLOUD.is_stored());
}

/// Write typed API keys to the keychain (never to config) and apply pending
/// clears, then reset the fields so the keys don't linger in the UI.
fn save_keys(win: &SettingsWindow) -> Result<(), String> {
    let asr = (
        secrets::ASR_CLOUD,
        win.get_asr_api_key(),
        win.get_asr_key_clear(),
    );
    let polish = (
        secrets::POLISH_CLOUD,
        win.get_polish_api_key(),
        win.get_polish_key_clear(),
    );
    let mut result = Ok(());
    for (secret, typed, clear) in [asr, polish] {
        let typed = typed.trim();
        let r = if !typed.is_empty() {
            secret.set(typed)
        } else if clear {
            secret.delete()
        } else {
            Ok(())
        };
        result = result.and(r.map_err(|e| format!("keychain: {e}")));
    }
    win.set_asr_api_key("".into());
    win.set_polish_api_key("".into());
    win.set_asr_key_clear(false);
    win.set_polish_key_clear(false);
    win.set_asr_key_saved(secrets::ASR_CLOUD.is_stored());
    win.set_polish_key_saved(secrets::POLISH_CLOUD.is_stored());
    result
}

/// Copy the window's (possibly edited) properties back into the config.
fn collect(win: &SettingsWindow, config: &mut MirilConfig, shared: &Rc<Shared>) {
    let lang = LANGUAGES
        .get(win.get_language_index().max(0) as usize)
        .map(|(code, _)| *code)
        .unwrap_or("auto");
    config.general.language = if lang == "auto" {
        String::new()
    } else {
        lang.to_string()
    };

    config.general.recording_mode = match win.get_current_recording_mode() {
        1 => RecordingMode::Toggle,
        2 => RecordingMode::VadAuto,
        _ => RecordingMode::PushToTalk,
    };
    config.general.polish_enabled = win.get_polish_enabled();
    // The hotkey is stored as the joined caps (already the config format).
    config.general.hotkey = hotkey_string(win);

    config.asr.backend = win.get_asr_backend().trim().to_string();
    if let Some(id) = shared
        .ids
        .borrow()
        .asr
        .get(win.get_asr_model_index().max(0) as usize)
    {
        config.asr.model = id.clone();
    }

    config.polish.backend = win.get_polish_backend().trim().to_string();
    if let Some(id) = shared
        .ids
        .borrow()
        .polish
        .get(win.get_polish_model_index().max(0) as usize)
    {
        config.polish.model = id.clone();
    }

    config.dictionary.custom_words = parse_custom_words(&win.get_custom_words());
    config.ui.overlay_opacity = f64::from(win.get_overlay_opacity());
    config.ui.sound_on_start = win.get_sound_on_start();
    config.ui.sound_on_complete = win.get_sound_on_complete();
}

/// Build the model dropdown for `kind` on `backend`: hardware-annotated
/// display labels, the parallel model ids, and the index of `configured`
/// (or 0). Returns runnable models first.
///
/// Only local backends have a curated model list; server/cloud backends keep
/// whatever the config holds, since their models are provided remotely.
fn model_choices(
    shared: &Shared,
    kind: ModelKind,
    backend: &str,
    configured: &str,
) -> (Vec<String>, Vec<String>, i32) {
    let is_local_asr = backend == "whisper";
    let is_local_polish = backend == "llama-cpp";
    let local = matches!(kind, ModelKind::Asr if is_local_asr)
        || matches!(kind, ModelKind::Polish if is_local_polish);

    // Ollama: list what's actually installed on the server.
    if kind == ModelKind::Polish && backend == "ollama" {
        let installed = miril_ui::backends::list_ollama_model_names(&shared.ollama_host);
        if installed.is_empty() {
            return (
                vec![format!("(Ollama unreachable at {})", shared.ollama_host)],
                vec![configured.to_string()],
                0,
            );
        }
        let index = installed.iter().position(|m| m == configured).unwrap_or(0) as i32;
        return (installed.clone(), installed, index);
    }

    if !local {
        // Other server/cloud/none backends: a single entry reflecting the
        // configured model (their catalogs aren't enumerable here).
        let shown = if configured.is_empty() {
            "(none)".to_string()
        } else {
            configured.to_string()
        };
        return (vec![shown], vec![configured.to_string()], 0);
    }

    let mut models: Vec<_> = shared
        .registry
        .by_kind(kind)
        .into_iter()
        .filter(|m| match kind {
            ModelKind::Asr => asr_backend_for_model(&m.id) == backend,
            ModelKind::Polish => true,
        })
        .collect();

    // Runnable first, then by size (smaller = faster).
    models.sort_by_key(|m| {
        let tier = match shared.registry.recommend(m, &shared.hw) {
            RecommendationTier::Recommended => 0,
            RecommendationTier::Possible => 1,
            RecommendationTier::CloudOnly => 2,
        };
        (tier, m.size_bytes)
    });

    if models.is_empty() {
        let shown = if configured.is_empty() {
            "(none)".to_string()
        } else {
            configured.to_string()
        };
        return (vec![shown], vec![configured.to_string()], 0);
    }

    let mut labels = Vec::new();
    let mut ids = Vec::new();
    let mut index = 0;
    for (i, m) in models.iter().enumerate() {
        let fit = match shared.registry.recommend(m, &shared.hw) {
            RecommendationTier::Recommended => "runs well",
            RecommendationTier::Possible => "may be slow",
            RecommendationTier::CloudOnly => "too heavy",
        };
        labels.push(format!(
            "{}  ·  {} RAM  ·  {}",
            m.name,
            format_ram(m.min_ram_mb),
            fit
        ));
        if m.id == configured {
            index = i as i32;
        }
        ids.push(m.id.clone());
    }
    (labels, ids, index)
}

/// The index of `code` in [`LANGUAGES`] (0 = auto for empty/"auto").
fn language_index(code: &str) -> i32 {
    if code.is_empty() || code == "auto" {
        return 0;
    }
    LANGUAGES.iter().position(|(c, _)| *c == code).unwrap_or(0) as i32
}

/// Split a hotkey combo ("Super+Shift+Space") into display caps, upper-casing
/// bare single letters ("v" → "V").
fn hotkey_caps(combo: &str) -> Vec<String> {
    combo
        .split('+')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.chars().count() == 1 {
                s.to_uppercase()
            } else {
                s.to_string()
            }
        })
        .collect()
}

/// Re-join the displayed caps into the config hotkey string.
fn hotkey_string(win: &SettingsWindow) -> String {
    use slint::Model;
    win.get_hotkey_keys()
        .iter()
        .map(|s| s.to_string())
        .collect::<Vec<_>>()
        .join("+")
}

/// Wrap owned strings in a Slint string model.
fn string_model(items: Vec<String>) -> ModelRc<slint::SharedString> {
    let shared: Vec<slint::SharedString> = items.into_iter().map(Into::into).collect();
    ModelRc::new(VecModel::from(shared))
}

/// Split a comma- (or newline-) separated word list, trimming blanks.
fn parse_custom_words(s: &str) -> Vec<String> {
    s.split([',', '\n'])
        .map(str::trim)
        .filter(|w| !w.is_empty())
        .map(String::from)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_comma_separated_words() {
        assert_eq!(
            parse_custom_words("Miril, Yaoundé,NestJS"),
            vec!["Miril", "Yaoundé", "NestJS"]
        );
    }

    #[test]
    fn ignores_blanks_and_extra_separators() {
        assert_eq!(parse_custom_words(" , a,, \n b \n"), vec!["a", "b"]);
        assert!(parse_custom_words("").is_empty());
    }

    #[test]
    fn hotkey_caps_uppercases_single_letters() {
        assert_eq!(hotkey_caps("Ctrl+Alt+v"), vec!["Ctrl", "Alt", "V"]);
        assert_eq!(hotkey_caps("F9"), vec!["F9"]);
        assert_eq!(
            hotkey_caps("Super+Shift+Space"),
            vec!["Super", "Shift", "Space"]
        );
    }

    #[test]
    fn language_index_maps_codes() {
        assert_eq!(language_index(""), 0);
        assert_eq!(language_index("auto"), 0);
        assert_eq!(language_index("en"), 1);
        assert_eq!(language_index("zz"), 0);
    }
}
