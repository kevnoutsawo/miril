//! # miril-models
//!
//! Model registry, hardware profiling, and download manager for Miril.
//!
//! Provides model metadata, hardware detection, smart model recommendations,
//! and download management with integrity verification.

pub mod download;
pub mod profiler;
pub mod registry;
pub mod types;

// Re-export primary types for convenience.
pub use download::{DownloadError, DownloadManager, ProgressCallback, compute_sha256};
pub use profiler::HardwareProfiler;
pub use registry::{ModelRegistry, parse_reference};
pub use types::{
    AccuracyTier, BatteryState, DownloadStatus, GpuInfo, HardwareProfile, HardwareTier, ModelInfo,
    ModelKind, ModelRuntime, Quantization, RecommendationTier, SpeedTier,
};

#[cfg(test)]
pub(crate) fn test_model(url: &str, sha256: Option<String>, size_bytes: u64) -> ModelInfo {
    ModelInfo {
        id: "test-model".into(),
        reference: "test:model".into(),
        default: false,
        name: "Test Model".into(),
        kind: ModelKind::Asr,
        runtime: ModelRuntime::WhisperCpp,
        size_bytes,
        min_ram_mb: 512,
        min_vram_mb: None,
        min_tier: HardwareTier::T0,
        accuracy_tier: AccuracyTier::Low,
        speed_tier: SpeedTier::Fast,
        languages: vec!["en".into()],
        license: "MIT".into(),
        license_url: "https://example.com/license".into(),
        download_url: url.into(),
        sha256,
        quantizations: vec![Quantization::F16],
    }
}
