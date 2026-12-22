//! Interactive setup wizard for first-time Miril configuration.
//!
//! `miril setup` — detects hardware, recommends models, downloads them,
//! generates config, and gets the user ready to dictate.

use console::Style;
use dialoguer::{Confirm, Select};
use indicatif::{ProgressBar, ProgressStyle};
use miril_core::MirilConfig;
use miril_models::{
    DownloadManager, HardwareProfiler, ModelInfo, ModelKind, ModelRegistry,
    registry::{asr_backend_for_model, polish_backend_for_model},
};

use super::display::{format_bytes, format_ram, tier_label};

/// Format a model label for the selection list, showing "✓" if already installed.
fn model_label(
    m: &ModelInfo,
    tier: &miril_models::RecommendationTier,
    dm: &DownloadManager,
) -> String {
    let installed = if dm.is_downloaded(m) { "✓ " } else { "  " };
    format!(
        "{}{:<24} {:>8}  [{}]",
        installed,
        m.name,
        format_bytes(m.size_bytes),
        tier_label(tier),
    )
}

/// Run the interactive setup wizard.
pub fn run_setup_wizard() -> Result<(), Box<dyn std::error::Error>> {
    let bold = Style::new().bold();
    let cyan = Style::new().cyan().bold();
    let green = Style::new().green().bold();
    let dim = Style::new().dim();

    // ── Banner ──────────────────────────────────────────────────────
    println!();
    println!(
        "  {} {}",
        cyan.apply_to("Miril"),
        bold.apply_to("Setup Wizard")
    );
    println!(
        "  {}",
        dim.apply_to("Detect hardware · Choose models · Download · Ready to dictate")
    );
    println!();

    // ── Hardware detection ──────────────────────────────────────────
    println!("  {} Detecting hardware...", bold.apply_to("1."));
    let hw = HardwareProfiler::detect();
    println!();
    println!(
        "    CPU:  {} ({} cores, {})",
        bold.apply_to(&hw.cpu_model),
        hw.cpu_cores,
        hw.cpu_arch
    );
    println!(
        "    RAM:  {} total, {} available",
        format_ram(hw.total_ram_mb),
        green.apply_to(format_ram(hw.available_ram_mb))
    );
    if let Some(ref gpu) = hw.gpu_name {
        let vram = hw
            .gpu_vram_mb
            .map(|v| format!(" ({})", format_ram(v)))
            .unwrap_or_default();
        println!("    GPU:  {}{}", bold.apply_to(gpu), vram);
    } else {
        println!(
            "    GPU:  {}",
            dim.apply_to("none detected (CPU-only mode)")
        );
    }
    println!();

    // ── Model selection ─────────────────────────────────────────────
    let registry = ModelRegistry::with_default_models();
    let dm = DownloadManager::with_default_dir()?;

    // ASR model
    println!(
        "  {} Choose an ASR model {}",
        bold.apply_to("2."),
        dim.apply_to("(speech → text)")
    );
    let asr_model_id = select_model(&registry, ModelKind::Asr, &hw, &dm)?;
    println!();

    // Polish model
    println!(
        "  {} Choose a polish model {}",
        bold.apply_to("3."),
        dim.apply_to("(text cleanup via LLM)")
    );
    let polish_model_id = select_polish_model(&registry, &hw, &dm)?;
    println!();

    // ── Confirmation ────────────────────────────────────────────────
    let asr_model = registry.by_id(&asr_model_id);
    let polish_model = polish_model_id.as_deref().and_then(|id| registry.by_id(id));

    let mut total_download: u64 = 0;
    let mut to_download = Vec::new();

    if let Some(m) = asr_model
        && !dm.is_downloaded(m)
    {
        total_download += m.size_bytes;
        to_download.push(m);
    }
    if let Some(m) = polish_model
        && !dm.is_downloaded(m)
    {
        total_download += m.size_bytes;
        to_download.push(m);
    }

    println!("  {} Summary", bold.apply_to("4."));
    println!(
        "    ASR:    {}",
        bold.apply_to(asr_model.map(|m| m.name.as_str()).unwrap_or("(none)"))
    );
    println!(
        "    Polish: {}",
        bold.apply_to(
            polish_model
                .map(|m| m.name.as_str())
                .unwrap_or("none (passthrough)")
        )
    );

    if to_download.is_empty() {
        println!("    {}", green.apply_to("All models already downloaded!"));
    } else {
        println!(
            "    Download: {} total ({} model{})",
            bold.apply_to(format_bytes(total_download)),
            to_download.len(),
            if to_download.len() > 1 { "s" } else { "" }
        );
    }
    println!();

    if !to_download.is_empty() {
        let proceed = Confirm::new()
            .with_prompt("  Proceed with download?")
            .default(true)
            .interact()?;

        if !proceed {
            println!("  Setup cancelled.");
            return Ok(());
        }
        println!();

        // ── Download ────────────────────────────────────────────────
        println!("  {} Downloading models...", bold.apply_to("5."));
        println!();

        for model in &to_download {
            println!(
                "    {} ({})...",
                bold.apply_to(&model.name),
                format_bytes(model.size_bytes)
            );

            let pb = ProgressBar::new(model.size_bytes);
            pb.set_style(
                ProgressStyle::default_bar()
                    .template("    [{bar:40.cyan/dim}] {bytes}/{total_bytes} ({eta})")
                    .unwrap()
                    .progress_chars("█▓░"),
            );

            let progress_pb = pb.clone();
            let progress = Box::new(move |downloaded: u64, total: Option<u64>| {
                if let Some(total) = total {
                    progress_pb.set_length(total);
                }
                progress_pb.set_position(downloaded);
            });

            dm.download(model, Some(progress))?;
            pb.finish_and_clear();
            println!("    {} {}", green.apply_to("✓"), model.name);
        }
        println!();
    }

    // ── Generate config ─────────────────────────────────────────────
    let mut config = MirilConfig::default();
    config.asr.model = asr_model_id.clone();
    config.asr.backend = asr_backend_for_model(&asr_model_id).to_string();

    if let Some(ref pid) = polish_model_id {
        config.polish.model = pid.clone();
        config.polish.backend = polish_backend_for_model(pid).to_string();
        config.general.polish_enabled = true;
    } else {
        config.polish.backend = "none".to_string();
        config.general.polish_enabled = false;
    }

    config.save()?;
    println!(
        "  {} Config saved to {}",
        green.apply_to("✓"),
        miril_core::config_file_path().display()
    );
    println!();

    // ── Input permissions (Linux) ───────────────────────────────────
    println!("  {} Input permissions", bold.apply_to("6."));
    super::linux_perms::ensure_input_access(true);

    // ── Done ────────────────────────────────────────────────────────
    println!();
    println!(
        "  {} {}",
        green.apply_to("Setup complete!"),
        bold.apply_to("You're ready to start dictating.")
    );
    println!();
    println!(
        "  Run {} to launch Miril, then press {} to dictate.",
        cyan.apply_to("miril"),
        bold.apply_to(&config.general.hotkey),
    );
    println!();

    Ok(())
}

/// Non-interactive setup: auto-pick best defaults, download, generate config.
pub fn run_setup_defaults() -> Result<(), Box<dyn std::error::Error>> {
    let bold = Style::new().bold();
    let cyan = Style::new().cyan().bold();
    let green = Style::new().green().bold();
    let dim = Style::new().dim();

    println!();
    println!(
        "  {} {} {}",
        cyan.apply_to("Miril"),
        bold.apply_to("Setup"),
        dim.apply_to("(auto-defaults)")
    );
    println!();

    // Hardware
    println!("  Detecting hardware...");
    let hw = HardwareProfiler::detect();
    println!(
        "    CPU:  {} ({} cores, {})",
        bold.apply_to(&hw.cpu_model),
        hw.cpu_cores,
        hw.cpu_arch
    );
    println!(
        "    RAM:  {} total, {} available",
        format_ram(hw.total_ram_mb),
        green.apply_to(format_ram(hw.available_ram_mb))
    );
    if let Some(ref gpu) = hw.gpu_name {
        println!("    GPU:  {}", bold.apply_to(gpu));
    }
    println!();

    let registry = ModelRegistry::with_default_models();
    let dm = DownloadManager::with_default_dir()?;

    // Auto-pick best models
    let asr_model = registry
        .best_default(ModelKind::Asr, &hw)
        .ok_or("no ASR model fits your hardware — try cloud mode with MIRIL_ASR_API_KEY")?;
    let polish_model = registry.best_default(ModelKind::Polish, &hw);

    println!(
        "  ASR:    {} ({})",
        bold.apply_to(&asr_model.name),
        format_bytes(asr_model.size_bytes)
    );
    if let Some(pm) = polish_model {
        println!(
            "  Polish: {} ({})",
            bold.apply_to(&pm.name),
            format_bytes(pm.size_bytes)
        );
    } else {
        println!("  Polish: {}", dim.apply_to("none (passthrough)"));
    }
    println!();

    // Download
    let to_download: Vec<_> = [Some(asr_model), polish_model]
        .into_iter()
        .flatten()
        .filter(|m| !dm.is_downloaded(m))
        .collect();

    for model in &to_download {
        println!(
            "  Downloading {} ({})...",
            bold.apply_to(&model.name),
            format_bytes(model.size_bytes)
        );

        let pb = ProgressBar::new(model.size_bytes);
        pb.set_style(
            ProgressStyle::default_bar()
                .template("  [{bar:40.cyan/dim}] {bytes}/{total_bytes} ({eta})")
                .unwrap()
                .progress_chars("█▓░"),
        );

        let progress_pb = pb.clone();
        let progress = Box::new(move |downloaded: u64, total: Option<u64>| {
            if let Some(total) = total {
                progress_pb.set_length(total);
            }
            progress_pb.set_position(downloaded);
        });

        dm.download(model, Some(progress))?;
        pb.finish_and_clear();
        println!("  {} {}", green.apply_to("✓"), model.name);
    }

    // Generate config
    let mut config = MirilConfig::default();
    config.asr.model = asr_model.id.clone();
    config.asr.backend = asr_backend_for_model(&asr_model.id).to_string();

    if let Some(pm) = polish_model {
        config.polish.model = pm.id.clone();
        config.polish.backend = polish_backend_for_model(&pm.id).to_string();
        config.general.polish_enabled = true;
    } else {
        config.polish.backend = "none".to_string();
        config.general.polish_enabled = false;
    }

    config.save()?;

    // Input permissions: non-interactive path only prints instructions.
    println!();
    super::linux_perms::ensure_input_access(false);

    println!();
    println!(
        "  {} {}",
        green.apply_to("Setup complete!"),
        bold.apply_to("You're ready to start dictating.")
    );
    println!(
        "  Run {} then press {} to dictate.",
        cyan.apply_to("miril"),
        bold.apply_to(&config.general.hotkey),
    );
    println!();

    Ok(())
}

/// Interactive model selection for ASR models.
/// Already-installed models are marked with "✓" and preferred as defaults.
fn select_model(
    registry: &ModelRegistry,
    kind: ModelKind,
    hw: &miril_models::HardwareProfile,
    dm: &DownloadManager,
) -> Result<String, Box<dyn std::error::Error>> {
    let models_with_tiers = registry.recommended_models(hw);
    let filtered: Vec<_> = models_with_tiers
        .iter()
        .filter(|(m, _)| m.kind == kind)
        .collect();

    // Prefer an already-installed model as default, then fall back to best_default
    let default_idx = filtered
        .iter()
        .position(|(m, _)| dm.is_downloaded(m))
        .or_else(|| {
            registry
                .best_default(kind, hw)
                .and_then(|best| filtered.iter().position(|(m, _)| m.id == best.id))
        })
        .unwrap_or(0);

    let items: Vec<String> = filtered
        .iter()
        .map(|(m, tier)| model_label(m, tier, dm))
        .collect();

    let selection = Select::new()
        .with_prompt("  Select model")
        .items(&items)
        .default(default_idx)
        .interact()?;

    Ok(filtered[selection].0.id.clone())
}

/// Interactive model selection for polish, with a "None" option.
/// Already-installed models are marked with "✓" and preferred as defaults.
fn select_polish_model(
    registry: &ModelRegistry,
    hw: &miril_models::HardwareProfile,
    dm: &DownloadManager,
) -> Result<Option<String>, Box<dyn std::error::Error>> {
    let models_with_tiers = registry.recommended_models(hw);
    let filtered: Vec<_> = models_with_tiers
        .iter()
        .filter(|(m, _)| m.kind == ModelKind::Polish)
        .collect();

    // Build items with "None" as first option
    let mut items: Vec<String> =
        vec!["  None (skip text polishing — raw transcription only)".to_string()];
    items.extend(filtered.iter().map(|(m, tier)| model_label(m, tier, dm)));

    // Prefer an already-installed polish model, then best_default, then "None"
    let default_idx = filtered
        .iter()
        .position(|(m, _)| dm.is_downloaded(m))
        .map(|i| i + 1)
        .or_else(|| {
            registry
                .best_default(ModelKind::Polish, hw)
                .and_then(|best| filtered.iter().position(|(m, _)| m.id == best.id))
                .map(|i| i + 1)
        })
        .unwrap_or(0);

    let selection = Select::new()
        .with_prompt("  Select model")
        .items(&items)
        .default(default_idx)
        .interact()?;

    if selection == 0 {
        Ok(None)
    } else {
        Ok(Some(filtered[selection - 1].0.id.clone()))
    }
}
