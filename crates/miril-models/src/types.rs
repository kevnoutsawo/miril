//! Core types for miril-models: model metadata, hardware profiles, and enumerations.

use serde::{Deserialize, Serialize};

/// What a model does. Serialized as the capability it serves (`transcribe` /
/// `chat`), matching `miril_core::capability::Capability`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModelKind {
    #[serde(rename = "transcribe")]
    Asr,
    #[serde(rename = "chat")]
    Polish,
}

impl ModelKind {
    /// The capability a model of this kind provides.
    pub fn capability(self) -> miril_core::capability::Capability {
        match self {
            ModelKind::Asr => miril_core::capability::Capability::Transcribe,
            ModelKind::Polish => miril_core::capability::Capability::Chat,
        }
    }
}

/// Qualitative accuracy tier for a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccuracyTier {
    Low,
    Medium,
    High,
    Excellent,
}

/// Qualitative speed tier for a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeedTier {
    Slow,
    Moderate,
    Fast,
    Realtime,
}

/// Quantization format for a model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Quantization {
    F16,
    Q8,
    Q4,
    Q2,
    /// Other named quantization (e.g., "GGML", "ONNX").
    Other(String),
}

/// Hardware class, from T0 (minimal) to T4 (workstation). Definitions live in
/// `docs/ROADMAP.md`; [`HardwareProfile::tier`] implements them.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub enum HardwareTier {
    #[default]
    T0,
    T1,
    T2,
    T3,
    T4,
}

impl std::fmt::Display for HardwareTier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `pad` honours width/alignment (`{:<5}` in table output).
        f.pad(&format!("{self:?}"))
    }
}

/// Inference engine that runs a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ModelRuntime {
    /// Legacy in-process whisper.cpp (whisper-rs); desktop miril-ui only until Phase 6.
    #[serde(rename = "whisper.cpp")]
    WhisperCpp,
    /// Out-of-process transcription runner (`miril-runner-transcribe`, transcribe.cpp).
    #[serde(rename = "transcribe.cpp")]
    TranscribeCpp,
    /// Out-of-process LLM runner (llama.cpp, planned).
    #[serde(rename = "llama.cpp")]
    LlamaCpp,
}

impl ModelRuntime {
    pub fn as_str(self) -> &'static str {
        match self {
            ModelRuntime::WhisperCpp => "whisper.cpp",
            ModelRuntime::TranscribeCpp => "transcribe.cpp",
            ModelRuntime::LlamaCpp => "llama.cpp",
        }
    }
}

impl std::fmt::Display for ModelRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.pad(self.as_str())
    }
}

/// Metadata describing a single downloadable model (one entry of the
/// registry manifest, `crates/miril-models/manifest.toml`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelInfo {
    /// Legacy identifier (e.g., "whisper-small"): config files and the
    /// on-disk model directory use it.
    pub id: String,
    /// `name:tag` reference (e.g., "whisper:small") used by `mirild` and its API.
    pub reference: String,
    /// The entry a bare `name` (no tag) resolves to.
    #[serde(default)]
    pub default: bool,
    /// Human-readable name.
    pub name: String,
    /// Capability served (transcribe / chat).
    #[serde(rename = "capability")]
    pub kind: ModelKind,
    /// Engine runtime used to execute this model.
    pub runtime: ModelRuntime,
    /// Exact size of the downloaded file in bytes.
    pub size_bytes: u64,
    /// Minimum system RAM required in MB.
    pub min_ram_mb: u64,
    /// Minimum GPU VRAM required in MB (None = CPU-only capable).
    pub min_vram_mb: Option<u64>,
    /// Lowest hardware tier this model is recommended for.
    pub min_tier: HardwareTier,
    /// Qualitative accuracy rating.
    pub accuracy_tier: AccuracyTier,
    /// Qualitative speed rating.
    pub speed_tier: SpeedTier,
    /// Supported languages (BCP 47 codes); `["*"]` = multilingual.
    pub languages: Vec<String>,
    /// Licence of the weights, as stated on the model card (SPDX id where one exists).
    pub license: String,
    /// Where the licence text lives.
    pub license_url: String,
    /// URL to download the model file (pinned to a commit, so `sha256` stays valid).
    pub download_url: String,
    /// SHA-256 of the model file; required for manifest entries.
    pub sha256: Option<String>,
    /// Available quantization variants.
    pub quantizations: Vec<Quantization>,
}

impl ModelInfo {
    /// `true` when the model handles many languages (manifest `["*"]`).
    pub fn is_multilingual(&self) -> bool {
        self.languages.iter().any(|l| l == "*")
    }
}

/// A GPU found by the profiler.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GpuInfo {
    pub name: String,
    /// Dedicated VRAM in MB (None = shared memory / unknown).
    pub vram_mb: Option<u64>,
    /// Which probe found it: "cuda" (nvidia-smi), "amdgpu" (sysfs), "vulkan".
    pub source: String,
    /// Discrete card (vs integrated / shared memory).
    pub discrete: bool,
}

/// Power state, so the scheduler can back off on battery.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatteryState {
    pub percent: Option<u8>,
    pub discharging: bool,
}

/// Detected hardware profile of the user's system.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HardwareProfile {
    /// Total system RAM in MB.
    pub total_ram_mb: u64,
    /// Available (free) system RAM in MB.
    pub available_ram_mb: u64,
    /// Primary GPU name (largest VRAM), if detected.
    pub gpu_name: Option<String>,
    /// Primary GPU VRAM in MB, if known.
    pub gpu_vram_mb: Option<u64>,
    /// CPU model name.
    pub cpu_model: String,
    /// Number of logical CPUs.
    pub cpu_cores: u32,
    /// CPU architecture (e.g., "x86_64", "aarch64").
    pub cpu_arch: String,
    /// Physical cores (0 = unknown).
    #[serde(default)]
    pub physical_cores: u32,
    /// Hybrid CPUs: physical performance / efficiency cores.
    #[serde(default)]
    pub p_cores: Option<u32>,
    #[serde(default)]
    pub e_cores: Option<u32>,
    /// SIMD extensions relevant to inference ("avx2", "avx512f", "neon", ...).
    #[serde(default)]
    pub isa: Vec<String>,
    /// All GPUs found.
    #[serde(default)]
    pub gpus: Vec<GpuInfo>,
    /// CPU and GPU share memory (Apple Silicon).
    #[serde(default)]
    pub unified_memory: bool,
    #[serde(default)]
    pub battery: Option<BatteryState>,
}

/// Recommendation tier for a model given the user's hardware.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecommendationTier {
    /// Model runs well on this hardware.
    Recommended,
    /// Model can run but may be slow.
    Possible,
    /// Hardware insufficient — suggest cloud endpoint instead.
    CloudOnly,
}

/// Status of a download operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadStatus {
    /// Download has not started.
    Pending,
    /// Downloading: (bytes_downloaded, total_bytes).
    InProgress { downloaded: u64, total: Option<u64> },
    /// Download completed successfully.
    Completed,
    /// Download failed with an error message.
    Failed(String),
}
