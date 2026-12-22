//! Construction of the ASR and polish backends from configuration.
//!
//! Shared by the app entry point and integration examples so both build the
//! exact same backends.

use miril_core::{MirilConfig, MirilError};
pub use miril_polish::select::{build_polish_backend, list_ollama_model_names, ollama_reachable};

/// Create the ASR backend based on configuration.
///
/// - `backend = "cloud"` uses the cloud API (requires an API key).
/// - Any other backend loads the configured model locally via Whisper. The
///   model must be downloaded first.
///
/// Returns an error (rather than a silently non-functional backend) when the
/// requested transcription path is unavailable, so the app fails loudly with an
/// actionable message instead of producing empty transcriptions.
pub fn build_asr_backend(
    config: &MirilConfig,
) -> Result<Box<dyn miril_asr::AsrBackend>, MirilError> {
    // Cloud mode.
    if config.asr.backend == "cloud" {
        let api_key = miril_core::secrets::ASR_CLOUD.resolve(&config.asr.cloud.api_key);
        if api_key.is_empty() {
            return Err(MirilError::Asr(
                "cloud ASR selected but no API key set (OS keychain \"miril\"/\"asr.cloud\" \
                 or MIRIL_ASR_API_KEY)"
                    .to_string(),
            ));
        }
        tracing::info!("using cloud ASR backend (model: {})", config.asr.model);
        return Ok(Box::new(miril_asr::CloudAsrBackend::openai(
            &api_key,
            &config.asr.model,
        )));
    }

    // Local mode: the configured model must be downloaded, then load Whisper.
    let registry = miril_models::ModelRegistry::with_default_models();
    let dm = miril_models::DownloadManager::with_default_dir()
        .map_err(|e| MirilError::Asr(format!("cannot access model directory: {e}")))?;

    let model = registry.by_id(&config.asr.model).ok_or_else(|| {
        MirilError::Asr(format!(
            "unknown ASR model '{}' — run: miril models list",
            config.asr.model
        ))
    })?;

    if !dm.is_downloaded(model) {
        return Err(MirilError::Asr(format!(
            "ASR model '{}' is not downloaded — run: miril models install {}",
            config.asr.model, config.asr.model
        )));
    }

    let path = dm.model_path(model);
    let language = match config.general.language.as_str() {
        "" | "auto" => None,
        lang => Some(lang.to_string()),
    };

    tracing::info!(
        "loading local Whisper model '{}' from {}",
        config.asr.model,
        path.display()
    );
    Ok(Box::new(miril_asr::WhisperBackend::new(&path, language)?))
}
