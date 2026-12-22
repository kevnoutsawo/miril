//! Choosing and constructing the polish backend from configuration, shared
//! by the desktop app (`miril`) and the daemon (`mirild`).

use miril_core::MirilConfig;

use crate::{PassthroughBackend, PolishBackend, PolishBackendKind, create_polish_backend};

/// Probe whether an Ollama server is reachable at `host` (short timeout).
pub fn ollama_reachable(host: &str) -> bool {
    let url = format!("{}/api/tags", host.trim_end_matches('/'));
    ureq::get(&url)
        .config()
        .timeout_global(Some(std::time::Duration::from_millis(500)))
        .build()
        .call()
        .is_ok()
}

/// A model installed in Ollama.
struct OllamaModel {
    name: String,
    size: u64,
    /// True for cloud/remote-backed models (e.g. `*:cloud`) — heavier and
    /// network-bound, so deprioritized for local polish.
    remote: bool,
}

/// Fetch the models installed in the Ollama instance at `host`.
fn fetch_ollama_models(host: &str) -> Vec<OllamaModel> {
    let url = format!("{}/api/tags", host.trim_end_matches('/'));
    let body = match ureq::get(&url)
        .config()
        .timeout_global(Some(std::time::Duration::from_millis(800)))
        .build()
        .call()
        .and_then(|mut r| r.body_mut().read_to_string())
    {
        Ok(body) => body,
        Err(_) => return Vec::new(),
    };

    let json: serde_json::Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };

    json.get("models")
        .and_then(|m| m.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    let name = m.get("name")?.as_str()?.to_string();
                    let size = m.get("size").and_then(|s| s.as_u64()).unwrap_or(u64::MAX);
                    let remote = m.get("remote_host").is_some() || name.ends_with(":cloud");
                    Some(OllamaModel { name, size, remote })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// List generation-capable Ollama models installed at `host`, local models
/// first then remote/cloud, embedding/reranker models excluded (they can't
/// polish text). Empty if the server is unreachable. Used by the settings UI
/// to populate the polish-model dropdown.
pub fn list_ollama_model_names(host: &str) -> Vec<String> {
    let mut models: Vec<OllamaModel> = fetch_ollama_models(host)
        .into_iter()
        .filter(|m| can_generate(&m.name))
        .collect();
    models.sort_by_key(|m| (m.remote, m.name.clone()));
    models.into_iter().map(|m| m.name).collect()
}

/// Choose an Ollama model for polish: the configured one if installed,
/// otherwise the best-suited installed model. Polish just cleans up grammar and
/// punctuation, so we want a small, fast, general instruct model — not an
/// embedding model (can't generate) and preferably not a reasoning/coder/vision
/// model (wrong output shape or overkill). Returns `None` if nothing usable is
/// installed.
fn pick_ollama_model(host: &str, configured: &str) -> Option<String> {
    choose_ollama_model(&fetch_ollama_models(host), configured)
}

fn choose_ollama_model(models: &[OllamaModel], configured: &str) -> Option<String> {
    // Exact match, or the configured bare name against a tagged install
    // (e.g. configured "phi3" matches installed "phi3:mini").
    if let Some(m) = models
        .iter()
        .find(|m| m.name == configured || m.name.starts_with(&format!("{configured}:")))
    {
        return Some(m.name.clone());
    }

    // Rank candidates: exclude models that can't generate text and remote
    // (`:cloud`) models — auto-selection must never send dictation off-device
    // without the user naming that model. Then prefer a general
    // (non-specialized) model, a capable-but-light size band, and finally
    // smaller size for speed.
    let mut candidates: Vec<&OllamaModel> = models
        .iter()
        .filter(|m| !m.remote && can_generate(&m.name))
        .collect();
    candidates.sort_by_key(|m| (polish_penalty(&m.name), size_rank(m.size), m.size));
    candidates.first().map(|m| m.name.clone())
}

/// Rank a model by size band for polish suitability (lower is better). Very
/// small models are often too weak to clean grammar reliably; very large ones
/// are needlessly slow for a short dictation.
fn size_rank(size: u64) -> u32 {
    const MB: u64 = 1_000_000;
    const GB: u64 = 1_000_000_000;
    match size {
        s if (500 * MB..=5 * GB).contains(&s) => 0, // ideal: ~0.5–5 GB (≈1–4B params)
        s if (5 * GB..=15 * GB).contains(&s) => 1,  // usable but slower
        s if s < 500 * MB => 2,                     // likely too weak
        _ => 3,                                     // too heavy
    }
}

/// Whether an Ollama model can generate text (excludes embedding/reranker models).
fn can_generate(name: &str) -> bool {
    let n = name.to_lowercase();
    !(n.contains("embed") || n.contains("rerank"))
}

/// Lower is better: penalize models whose output shape or size makes them a poor
/// fit for lightweight grammar polishing.
fn polish_penalty(name: &str) -> u32 {
    let n = name.to_lowercase();
    let mut penalty = 0;
    for (needle, cost) in [
        ("thinking", 3),
        ("reason", 3),
        ("-r1", 3),
        (":r1", 3),
        ("coder", 2),
        ("code", 2),
        ("-vl", 2),
        ("vision", 2),
        ("math", 2),
        ("function", 1),
    ] {
        if n.contains(needle) {
            penalty += cost;
        }
    }
    penalty
}

/// Create the polish backend based on configuration.
pub fn build_polish_backend(config: &MirilConfig) -> Box<dyn PolishBackend> {
    create_polish_backend(polish_backend_kind(config)).unwrap_or_else(|e| {
        tracing::warn!("failed to create polish backend: {e}, using passthrough");
        Box::new(PassthroughBackend::new())
    })
}

/// Resolve which polish backend the configuration selects (probing Ollama
/// for installed models when it is involved).
pub fn polish_backend_kind(config: &MirilConfig) -> PolishBackendKind {
    if !config.general.polish_enabled || config.general.passthrough_mode {
        return PolishBackendKind::Passthrough;
    }

    match config.polish.backend.as_str() {
        "ollama" => {
            let host = &config.polish.ollama.host;
            match pick_ollama_model(host, &config.polish.ollama.model) {
                Some(model) => {
                    if model != config.polish.ollama.model {
                        tracing::info!(
                            "polish: configured Ollama model '{}' not installed — auto-selected '{model}'",
                            config.polish.ollama.model
                        );
                    }
                    PolishBackendKind::Ollama {
                        host: host.clone(),
                        model,
                    }
                }
                None => {
                    tracing::warn!(
                        "polish: no Ollama models installed at {host} — using passthrough \
                         (install one, e.g. `ollama pull phi3:mini`)"
                    );
                    PolishBackendKind::Passthrough
                }
            }
        }
        "lmstudio" => PolishBackendKind::LmStudio {
            endpoint: config.polish.lmstudio.host.clone(),
            model: config.polish.lmstudio.model.clone(),
        },
        "cloud" => {
            let api_key = miril_core::secrets::POLISH_CLOUD.resolve(&config.polish.cloud.api_key);
            PolishBackendKind::Cloud {
                endpoint: "https://api.openai.com".to_string(),
                api_key,
                model: config.polish.cloud.model.clone(),
            }
        }
        "llama-cpp" => {
            // The llama-cpp feature is not compiled in. Fall back to Ollama if
            // reachable, auto-selecting an installed model; otherwise use
            // passthrough so polish never blocks dictation.
            let host = &config.polish.ollama.host;
            if !ollama_reachable(host) {
                tracing::warn!(
                    "polish unavailable (llama-cpp not compiled, Ollama not reachable at {host}) \
                     — using passthrough"
                );
                PolishBackendKind::Passthrough
            } else if let Some(model) = pick_ollama_model(host, &config.polish.ollama.model) {
                tracing::info!(
                    "polish: llama-cpp not compiled — using Ollama at {host} (model: {model})"
                );
                PolishBackendKind::Ollama {
                    host: host.clone(),
                    model,
                }
            } else {
                tracing::warn!(
                    "polish: Ollama reachable at {host} but no models installed — using passthrough \
                     (install one, e.g. `ollama pull phi3:mini`)"
                );
                PolishBackendKind::Passthrough
            }
        }
        "none" => PolishBackendKind::Passthrough,
        _ => {
            tracing::info!(
                "polish backend '{}' not available, using passthrough",
                config.polish.backend
            );
            PolishBackendKind::Passthrough
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(name: &str, remote: bool) -> OllamaModel {
        OllamaModel {
            name: name.into(),
            size: 2_000_000_000,
            remote,
        }
    }

    #[test]
    fn auto_pick_never_selects_remote_models() {
        let only_cloud = [
            model("gemma4:31b-cloud", true),
            model("glm-4.7:cloud", true),
        ];
        assert_eq!(choose_ollama_model(&only_cloud, "phi3:mini"), None);

        let mixed = [model("glm-4.7:cloud", true), model("qwen3.5:4b", false)];
        assert_eq!(
            choose_ollama_model(&mixed, "phi3:mini").as_deref(),
            Some("qwen3.5:4b")
        );
    }

    #[test]
    fn explicitly_configured_remote_model_is_honored() {
        let only_cloud = [model("glm-4.7:cloud", true)];
        assert_eq!(
            choose_ollama_model(&only_cloud, "glm-4.7:cloud").as_deref(),
            Some("glm-4.7:cloud")
        );
    }
}
