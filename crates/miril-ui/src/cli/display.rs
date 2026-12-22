//! Shared formatting helpers for CLI output.

use console::Style;
use miril_models::{ModelKind, RecommendationTier};

/// Format a byte count as a human-readable string (e.g., "466 MB", "1.6 GB").
pub fn format_bytes(bytes: u64) -> String {
    const GB: u64 = 1_000_000_000;
    const MB: u64 = 1_000_000;
    if bytes >= GB {
        format!("{:.1} GB", bytes as f64 / GB as f64)
    } else {
        format!("{} MB", bytes / MB)
    }
}

/// Colored label for a recommendation tier.
pub fn tier_label(tier: &RecommendationTier) -> String {
    match tier {
        RecommendationTier::Recommended => Style::new()
            .green()
            .bold()
            .apply_to("Recommended")
            .to_string(),
        RecommendationTier::Possible => Style::new().yellow().apply_to("Possible").to_string(),
        RecommendationTier::CloudOnly => Style::new().red().apply_to("Cloud Only").to_string(),
    }
}

/// Label for model kind.
pub fn kind_label(kind: &ModelKind) -> &'static str {
    match kind {
        ModelKind::Asr => "ASR",
        ModelKind::Polish => "Polish",
    }
}

/// Format RAM/VRAM in MB as a readable string.
pub fn format_ram(mb: u64) -> String {
    if mb >= 1024 {
        format!("{:.1} GB", mb as f64 / 1024.0)
    } else {
        format!("{} MB", mb)
    }
}
