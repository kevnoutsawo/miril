//! Model management CLI commands: list, install, remove, status.

use console::Style;
use indicatif::{ProgressBar, ProgressStyle};
use miril_models::{DownloadManager, HardwareProfiler, ModelKind, ModelRegistry};

use super::display::{format_bytes, format_ram, kind_label, tier_label};

/// `miril models list` — show all available models with hardware compatibility.
pub fn cmd_list() -> Result<(), Box<dyn std::error::Error>> {
    let registry = ModelRegistry::with_default_models();
    let hw = HardwareProfiler::detect();
    let dm = DownloadManager::with_default_dir()?;

    let bold = Style::new().bold();
    let dim = Style::new().dim();

    println!();
    println!(
        "  {} {} RAM, {} CPU cores{}",
        bold.apply_to("Your hardware:"),
        format_ram(hw.available_ram_mb),
        hw.cpu_cores,
        hw.gpu_name
            .as_ref()
            .map(|g| format!(", {g}"))
            .unwrap_or_default()
    );
    println!();

    for (section_kind, section_title) in [
        (ModelKind::Asr, "ASR Models (Speech → Text)"),
        (ModelKind::Polish, "Polish Models (Text Cleanup)"),
    ] {
        println!("  {}", bold.apply_to(section_title));
        println!("  {}", dim.apply_to("─".repeat(70)));

        let models = registry.by_kind(section_kind);
        for model in &models {
            let tier = registry.recommend(model, &hw);
            let installed = dm.is_downloaded(model);
            let status_icon = if installed { "✓" } else { " " };
            let status_style = if installed {
                Style::new().green()
            } else {
                Style::new().dim()
            };

            println!(
                "  {} {:<24} {:>8}  {:<14} [{}]",
                status_style.apply_to(status_icon),
                bold.apply_to(&model.id),
                dim.apply_to(format_bytes(model.size_bytes)),
                tier_label(&tier),
                kind_label(&model.kind),
            );
            println!(
                "    {} — {:?} accuracy, {:?} speed, {}, {} licence",
                dim.apply_to(&model.name),
                model.accuracy_tier,
                model.speed_tier,
                if model.is_multilingual() {
                    "multilingual".to_string()
                } else {
                    format!("{} languages", model.languages.len())
                },
                model.license,
            );
        }
        println!();
    }

    println!(
        "  {}",
        dim.apply_to("Use `miril models install <model-id>` to download a model.")
    );
    println!();

    Ok(())
}

/// `miril models install <model-id>` — download a model.
pub fn cmd_install(model_id: &str) -> Result<(), Box<dyn std::error::Error>> {
    let registry = ModelRegistry::with_default_models();
    let dm = DownloadManager::with_default_dir()?;

    let model = registry.by_id(model_id).ok_or_else(|| {
        format!("unknown model: '{model_id}'. Run `miril models list` to see available models.")
    })?;

    if dm.is_downloaded(model) {
        let path = dm.model_path(model);
        println!(
            "  Model '{}' is already installed at {}",
            model_id,
            path.display()
        );
        return Ok(());
    }

    println!(
        "  Downloading {} ({})...",
        Style::new().bold().apply_to(&model.name),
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

    let path = dm.model_path(model);
    println!(
        "  {} Installed '{}' → {}",
        Style::new().green().bold().apply_to("✓"),
        model_id,
        path.display()
    );

    Ok(())
}

/// `miril models remove <model-id>` — delete a downloaded model.
pub fn cmd_remove(model_id: &str) -> Result<(), Box<dyn std::error::Error>> {
    let registry = ModelRegistry::with_default_models();
    let dm = DownloadManager::with_default_dir()?;

    let model = registry
        .by_id(model_id)
        .ok_or_else(|| format!("unknown model: '{model_id}'"))?;

    if !dm.is_downloaded(model) {
        println!("  Model '{}' is not installed.", model_id);
        return Ok(());
    }

    dm.delete(model)?;
    println!(
        "  {} Removed '{}'",
        Style::new().green().apply_to("✓"),
        model_id
    );

    Ok(())
}

/// `miril models status` — show installed models.
pub fn cmd_status() -> Result<(), Box<dyn std::error::Error>> {
    let registry = ModelRegistry::with_default_models();
    let dm = DownloadManager::with_default_dir()?;
    let bold = Style::new().bold();
    let dim = Style::new().dim();

    println!();
    println!("  {}", bold.apply_to("Installed Models"));
    println!("  {}", dim.apply_to("─".repeat(50)));

    let mut found = false;
    for model in registry.all() {
        if dm.is_downloaded(model) {
            found = true;
            let path = dm.model_path(model);
            let size = std::fs::metadata(&path)
                .map(|m| format_bytes(m.len()))
                .unwrap_or_else(|_| "?".to_string());

            println!(
                "  {} {:<24} {:>8}  [{}]",
                Style::new().green().apply_to("✓"),
                bold.apply_to(&model.id),
                size,
                kind_label(&model.kind),
            );
            println!("    {}", dim.apply_to(path.display()));
        }
    }

    if !found {
        println!("  No models installed. Run `miril setup` to get started.");
    }

    println!();
    Ok(())
}
