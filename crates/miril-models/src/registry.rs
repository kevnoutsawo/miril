//! Model registry: the built-in manifest (`manifest.toml`), `name:tag`
//! resolution, and hardware-based recommendation.

use std::collections::HashSet;

use serde::Deserialize;

use crate::types::{HardwareProfile, ModelInfo, ModelKind, RecommendationTier};

/// The manifest compiled into the binary.
const BUILTIN_MANIFEST: &str = include_str!("../manifest.toml");

/// Manifest schema this build understands.
const SCHEMA: u32 = 2;

#[derive(Deserialize)]
struct Manifest {
    schema: u32,
    #[serde(default)]
    model: Vec<ModelInfo>,
}

/// Registry of all known models with filtering and recommendation logic.
#[derive(Debug, Clone, Default)]
pub struct ModelRegistry {
    models: Vec<ModelInfo>,
}

/// Split a `name[:tag]` reference. Names and tags are lowercase ASCII
/// letters, digits, `.`, `-`, `_` (what Ollama-style refs allow, minus
/// namespaces, which Miril has no use for yet).
pub fn parse_reference(r: &str) -> Result<(&str, Option<&str>), String> {
    let (name, tag) = match r.split_once(':') {
        Some((n, t)) => (n, Some(t)),
        None => (r, None),
    };
    let valid = |s: &str| {
        !s.is_empty()
            && s.len() <= 64
            && s.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'_')
            })
    };
    if !valid(name) || tag.is_some_and(|t| !valid(t)) {
        return Err(format!(
            "invalid model reference '{r}' (expected name[:tag], lowercase a-z 0-9 . - _)"
        ));
    }
    Ok((name, tag))
}

impl ModelRegistry {
    /// Create a new empty registry.
    pub fn new() -> Self {
        Self { models: Vec::new() }
    }

    /// The registry built from the manifest compiled into this binary.
    pub fn with_default_models() -> Self {
        Self::from_manifest(BUILTIN_MANIFEST).expect("built-in manifest is valid (unit-tested)")
    }

    /// Parse and validate a manifest: schema version, reference syntax,
    /// unique ids/references, a SHA-256 per entry, at most one default per name.
    pub fn from_manifest(toml_src: &str) -> Result<Self, String> {
        let manifest: Manifest =
            toml::from_str(toml_src).map_err(|e| format!("invalid manifest: {e}"))?;
        if manifest.schema != SCHEMA {
            return Err(format!(
                "manifest schema {} not supported (expected {SCHEMA})",
                manifest.schema
            ));
        }
        let (mut ids, mut refs, mut defaults) = (HashSet::new(), HashSet::new(), HashSet::new());
        for m in &manifest.model {
            let (name, tag) = parse_reference(&m.reference)?;
            if tag.is_none() {
                return Err(format!("'{}': manifest references need a tag", m.reference));
            }
            if !ids.insert(m.id.as_str()) || !refs.insert(m.reference.as_str()) {
                return Err(format!("duplicate model '{}' / '{}'", m.id, m.reference));
            }
            if m.default && !defaults.insert(name) {
                return Err(format!("more than one default for '{name}'"));
            }
            let sha_ok = m.sha256.as_deref().is_some_and(|h| {
                h.len() == 64
                    && h.bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            });
            if !sha_ok {
                return Err(format!(
                    "'{}': sha256 must be 64 lowercase hex chars",
                    m.reference
                ));
            }
            if m.size_bytes == 0 || m.license.is_empty() || !m.download_url.starts_with("https://")
            {
                return Err(format!(
                    "'{}': needs size_bytes, license and an https download_url",
                    m.reference
                ));
            }
        }
        Ok(Self {
            models: manifest.model,
        })
    }

    /// Add a model to the registry.
    pub fn add(&mut self, model: ModelInfo) {
        self.models.push(model);
    }

    /// Get all registered models.
    pub fn all(&self) -> &[ModelInfo] {
        &self.models
    }

    /// Filter models by kind (ASR or Polish).
    pub fn by_kind(&self, kind: ModelKind) -> Vec<&ModelInfo> {
        self.models.iter().filter(|m| m.kind == kind).collect()
    }

    /// Find a model by its legacy identifier (e.g. "whisper-small").
    pub fn by_id(&self, id: &str) -> Option<&ModelInfo> {
        self.models.iter().find(|m| m.id == id)
    }

    /// Resolve a user-supplied reference: exact `name:tag`, a legacy id, or a
    /// bare `name` (the entry marked `default`, or the only entry of that name).
    pub fn resolve(&self, reference: &str) -> Result<&ModelInfo, String> {
        if let Some(m) = self
            .models
            .iter()
            .find(|m| m.reference == reference || m.id == reference)
        {
            return Ok(m);
        }
        let (name, tag) = parse_reference(reference)?;
        let unknown = || format!("model '{reference}' not found — run `mirild ls`");
        if tag.is_some() {
            return Err(unknown());
        }
        let candidates: Vec<&ModelInfo> = self
            .models
            .iter()
            .filter(|m| m.reference.split(':').next() == Some(name))
            .collect();
        match candidates.as_slice() {
            [] => Err(unknown()),
            [only] => Ok(only),
            many => many.iter().copied().find(|m| m.default).ok_or_else(|| {
                let tags: Vec<&str> = many.iter().map(|m| m.reference.as_str()).collect();
                format!("'{name}' is ambiguous; pick one of: {}", tags.join(", "))
            }),
        }
    }

    /// Classify a model into a recommendation tier given the hardware profile.
    pub fn recommend(&self, model: &ModelInfo, hw: &HardwareProfile) -> RecommendationTier {
        // Check VRAM requirement
        if let Some(required_vram) = model.min_vram_mb {
            match hw.gpu_vram_mb {
                Some(available_vram) if available_vram >= required_vram => {}
                _ => {
                    // No GPU or insufficient VRAM — check if model can fall back to CPU
                    if model.min_ram_mb > hw.available_ram_mb {
                        return RecommendationTier::CloudOnly;
                    }
                    return RecommendationTier::Possible;
                }
            }
        }

        // Check RAM requirement
        if model.min_ram_mb > hw.available_ram_mb {
            return RecommendationTier::CloudOnly;
        }

        // Fits in memory, but below its tier it is too slow to recommend.
        if hw.tier() < model.min_tier {
            return RecommendationTier::Possible;
        }

        RecommendationTier::Recommended
    }

    /// Return all models sorted by recommendation tier (best first) for the given hardware.
    pub fn recommended_models(
        &self,
        hw: &HardwareProfile,
    ) -> Vec<(&ModelInfo, RecommendationTier)> {
        let mut results: Vec<_> = self
            .models
            .iter()
            .map(|m| {
                let tier = self.recommend(m, hw);
                (m, tier)
            })
            .collect();

        results.sort_by_key(|(_, tier)| match tier {
            RecommendationTier::Recommended => 0,
            RecommendationTier::Possible => 1,
            RecommendationTier::CloudOnly => 2,
        });

        results
    }

    /// Return the best default model of a given kind for the given hardware.
    ///
    /// Picks the highest-accuracy Recommended-tier model. Returns `None` if
    /// no models are recommended for this hardware.
    pub fn best_default(&self, kind: ModelKind, hw: &HardwareProfile) -> Option<&ModelInfo> {
        self.models
            .iter()
            .filter(|m| m.kind == kind)
            .filter(|m| self.recommend(m, hw) == RecommendationTier::Recommended)
            .max_by_key(|m| m.accuracy_tier)
    }
}

/// Determine the ASR backend name from a model ID (for config generation).
/// Whisper is the only local ASR engine compiled in (ONNX ASR returns with
/// the ORT runner, Phase 4).
pub fn asr_backend_for_model(model_id: &str) -> &'static str {
    if model_id.starts_with("whisper-") {
        "whisper"
    } else {
        "cloud"
    }
}

/// Determine the polish backend name from a model ID (for config generation).
pub fn polish_backend_for_model(model_id: &str) -> &'static str {
    // All local polish models use llama-cpp
    if model_id.is_empty() || model_id == "none" {
        "none"
    } else {
        "llama-cpp"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{HardwareTier, ModelRuntime};

    fn hw(available_ram_mb: u64, gpu_vram_mb: Option<u64>) -> HardwareProfile {
        HardwareProfile {
            total_ram_mb: available_ram_mb * 2,
            available_ram_mb,
            gpu_name: gpu_vram_mb.map(|_| "GPU".into()),
            gpu_vram_mb,
            cpu_model: "CPU".into(),
            cpu_cores: 16,
            physical_cores: 8,
            cpu_arch: "x86_64".into(),
            isa: vec!["avx2".into()],
            ..Default::default()
        }
    }

    #[test]
    fn builtin_manifest_parses_and_is_pinned() {
        let registry = ModelRegistry::with_default_models();
        assert!(!registry.all().is_empty());
        for m in registry.all() {
            // Pinned to a 40-hex commit, so the sha256 cannot drift under us.
            let rev = m
                .download_url
                .strip_prefix("https://huggingface.co/")
                .and_then(|r| r.split("/resolve/").nth(1))
                .and_then(|r| r.split('/').next())
                .unwrap_or_default();
            assert_eq!(rev.len(), 40, "{} not pinned to a commit", m.reference);
            assert!(!m.languages.is_empty() && !m.quantizations.is_empty());
            assert!(m.license_url.starts_with("https://"), "{}", m.reference);
        }
    }

    #[test]
    fn builtin_manifest_licences_and_runnable_engines() {
        let r = ModelRegistry::with_default_models();
        // Research-only licence: must never be offered.
        assert!(r.by_id("qwen2.5-3b-q4").is_none());
        assert_eq!(
            r.resolve("gemma2:2b").unwrap().license,
            "Gemma Terms of Use"
        );
        assert_eq!(
            r.resolve("llama3.2:1b").unwrap().license,
            "Llama 3.2 Community License"
        );
        // Every ASR model uses transcribe.cpp with a vetted permissive licence.
        for m in r.by_kind(ModelKind::Asr) {
            assert_eq!(m.runtime, ModelRuntime::TranscribeCpp, "{}", m.reference);
            if m.id.starts_with("whisper-") {
                assert_eq!(m.license, "MIT", "{}", m.reference);
            } else if m.id.starts_with("parakeet-") {
                assert_eq!(m.license, "CC-BY-4.0", "{}", m.reference);
            } else {
                panic!("unexpected ASR model family {}", m.reference);
            }
        }
        // Every chat entry declares llama.cpp runtime.
        for m in r.by_kind(ModelKind::Polish) {
            assert_eq!(m.runtime, ModelRuntime::LlamaCpp, "{}", m.reference);
        }
    }

    #[test]
    fn resolve_reference_forms() {
        let r = ModelRegistry::with_default_models();
        assert_eq!(r.resolve("whisper:tiny").unwrap().id, "whisper-tiny");
        assert_eq!(
            r.resolve("whisper:tiny").unwrap().runtime,
            ModelRuntime::TranscribeCpp
        );
        assert_eq!(r.resolve("whisper-tiny").unwrap().reference, "whisper:tiny"); // legacy id
        assert_eq!(r.resolve("whisper").unwrap().reference, "whisper:small"); // default
        assert_eq!(r.resolve("parakeet").unwrap().reference, "parakeet:0.6b-v3"); // Q8_0 default
        assert_eq!(
            r.resolve("parakeet:0.6b-v3").unwrap().runtime,
            ModelRuntime::TranscribeCpp
        );
        assert_eq!(
            r.resolve("parakeet:0.6b-v3-q4").unwrap().min_tier,
            HardwareTier::T0
        );
        assert_eq!(r.resolve("qwen2.5").unwrap().reference, "qwen2.5:0.5b"); // only entry
        assert!(r.resolve("whisper:huge").is_err());
        assert!(r.resolve("nope").is_err());
        assert!(r.resolve("Whisper:Tiny").unwrap_err().contains("invalid"));
    }

    #[test]
    fn parse_reference_rules() {
        assert_eq!(parse_reference("a:b").unwrap(), ("a", Some("b")));
        assert_eq!(parse_reference("llama3.2").unwrap(), ("llama3.2", None));
        for bad in ["", ":t", "n:", "a/b", "a:b:c", "../x", "a b"] {
            assert!(parse_reference(bad).is_err(), "{bad:?} accepted");
        }
    }

    const ENTRY: &str = r#"
[[model]]
id = "x-1"
reference = "x:1"
name = "X"
capability = "transcribe"
runtime = "whisper.cpp"
size_bytes = 10
min_ram_mb = 1
min_tier = "T0"
accuracy_tier = "low"
speed_tier = "fast"
languages = ["en"]
license = "MIT"
license_url = "https://example.com/l"
download_url = "https://example.com/x.bin"
sha256 = "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
quantizations = ["f16"]
"#;

    #[test]
    fn manifest_validation() {
        let ok = format!("schema = 2\n{ENTRY}");
        assert_eq!(ModelRegistry::from_manifest(&ok).unwrap().all().len(), 1);

        let cases = [
            format!("schema = 1\n{ENTRY}"),                           // schema
            format!("schema = 2\n{ENTRY}{ENTRY}"),                    // duplicate
            format!("schema = 2\n{}", ENTRY.replace("x:1", "x")),     // no tag
            format!("schema = 2\n{}", ENTRY.replace("b94d", "B94D")), // bad sha
            format!(
                "schema = 2\n{}",
                ENTRY.replace("https://example.com/x", "http://e/x")
            ), // http
            format!(
                "schema = 2\n{}",
                ENTRY.replace("capability = \"transcribe\"", "capability = \"vision\"")
            ),
            format!(
                "schema = 2\n{}",
                ENTRY.replace("runtime = \"whisper.cpp\"\n", "")
            ), // missing runtime
            format!(
                "schema = 2\n{}",
                ENTRY.replace("runtime = \"whisper.cpp\"", "runtime = \"onnx\"")
            ), // unknown runtime
        ];
        for c in &cases {
            assert!(ModelRegistry::from_manifest(c).is_err(), "accepted:\n{c}");
        }
    }

    #[test]
    fn recommend_respects_memory_and_tier() {
        let r = ModelRegistry::with_default_models();
        let tiny = r.by_id("whisper-tiny").unwrap();
        let large = r.by_id("whisper-large-v3").unwrap();
        let phi3 = r.by_id("phi-3-mini-q4").unwrap();

        assert_eq!(
            r.recommend(tiny, &hw(2048, None)),
            RecommendationTier::Recommended
        );
        assert_eq!(
            r.recommend(large, &hw(1024, None)),
            RecommendationTier::CloudOnly
        );
        // Needs VRAM, enough RAM for CPU fallback.
        assert_eq!(
            r.recommend(phi3, &hw(16384, None)),
            RecommendationTier::Possible
        );
        let big_gpu = hw(16384, Some(24576));
        assert_eq!(big_gpu.tier(), HardwareTier::T4);
        assert_eq!(r.recommend(phi3, &big_gpu), RecommendationTier::Recommended);
        // Fits in RAM but below min tier (T1 laptop, T2 model).
        let medium = r.by_id("whisper-medium").unwrap();
        assert_eq!(
            r.recommend(medium, &hw(8192, None)),
            RecommendationTier::Possible
        );
    }

    #[test]
    fn recommended_models_sorted_best_first() {
        let r = ModelRegistry::with_default_models();
        let rank = |t: &RecommendationTier| match t {
            RecommendationTier::Recommended => 0,
            RecommendationTier::Possible => 1,
            RecommendationTier::CloudOnly => 2,
        };
        let results = r.recommended_models(&hw(4096, None));
        assert!(results.windows(2).all(|w| rank(&w[0].1) <= rank(&w[1].1)));
    }
}
