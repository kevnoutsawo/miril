//! `miril doctor` — environment diagnostics.
//!
//! Prints one line per check so a user (or a bug report) can see at a glance
//! what will and won't work: session type, hotkey/injection permissions, model
//! availability, and backend reachability.

use console::Style;
use miril_core::MirilConfig;

/// Run all diagnostic checks. Returns `true` if there are no hard blockers for
/// dictation (input group, keyboards, and local ASR availability).
pub fn run_doctor() -> bool {
    let bold = Style::new().bold();
    let cyan = Style::new().cyan().bold();
    let dim = Style::new().dim();

    println!();
    println!("  {} {}", cyan.apply_to("Miril"), bold.apply_to("doctor"));
    println!();

    let config = MirilConfig::load_or_default();
    let mut hard_ok = true;

    // 1. Session.
    let session = std::env::var("XDG_SESSION_TYPE").unwrap_or_else(|_| "unknown".into());
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_else(|_| "unknown".into());
    info(&format!("Session:        {session} ({desktop})"));

    // 2. GlobalShortcuts portal.
    match globalshortcuts_portal() {
        PortalStatus::Present => ok("GlobalShortcuts portal: available"),
        PortalStatus::Absent => warn(
            "GlobalShortcuts portal: not available (expected on GNOME ≤47; evdev is used instead)",
        ),
        PortalStatus::Unknown => warn("GlobalShortcuts portal: could not check (busctl missing)"),
    }

    // 3. Input group (hard blocker for the hotkey on Wayland).
    #[cfg(target_os = "linux")]
    {
        if super::linux_perms::in_input_group() {
            ok("'input' group:  member");
        } else {
            fail("'input' group:  NOT a member — global hotkey via evdev will not work");
            hard_ok = false;
        }

        // 4. Keyboards (hard blocker).
        let kb = miril_core::hotkey::available_keyboard_count();
        if kb > 0 {
            ok(&format!("Keyboards:      {kb} readable device(s)"));
        } else {
            fail("Keyboards:      none readable (input group / permissions)");
            hard_ok = false;
        }

        // 5. /dev/uinput (injection).
        if super::linux_perms::uinput_writable() {
            ok("/dev/uinput:    writable (uinput paste available)");
        } else {
            warn(
                "/dev/uinput:    not writable — run 'miril setup' to install the udev rule \
                 (falls back to clipboard-only)",
            );
        }

        // 6. Clipboard tooling for the XWayland fallback.
        let has_xclip = which("xclip") || which("xsel");
        if session == "wayland" && !has_xclip {
            warn(
                "Clipboard:      xclip/xsel not found — needed on GNOME/Wayland \
                 (sudo apt-get install xclip)",
            );
        } else {
            ok("Clipboard:      backend available");
        }
    }

    // 7. Whisper compiled (hard blocker for local ASR).
    if miril_asr::WHISPER_COMPILED {
        ok("Whisper build:  compiled (local transcription available)");
    } else {
        fail("Whisper build:  NOT compiled — local ASR unavailable (cloud only)");
        if config.asr.backend != "cloud" {
            hard_ok = false;
        }
    }

    // 8. Models.
    match miril_models::DownloadManager::with_default_dir() {
        Ok(dm) => {
            let registry = miril_models::ModelRegistry::with_default_models();
            check_model(&registry, &dm, &config.asr.model, "ASR", true, &mut hard_ok);
            if config.general.polish_enabled && config.polish.backend == "llama-cpp" {
                check_model(
                    &registry,
                    &dm,
                    &config.polish.model,
                    "Polish",
                    false,
                    &mut hard_ok,
                );
            }
        }
        Err(e) => warn(&format!(
            "Models:         cannot access model directory: {e}"
        )),
    }

    // 9. Ollama (only relevant when polish routes to it).
    if config.general.polish_enabled
        && matches!(config.polish.backend.as_str(), "ollama" | "llama-cpp")
    {
        let host = &config.polish.ollama.host;
        if crate::backends::ollama_reachable(host) {
            ok(&format!("Ollama:         reachable at {host}"));
        } else {
            warn(&format!(
                "Ollama:         not reachable at {host} (polish falls back to passthrough)"
            ));
        }
    }

    // 10. Config summary.
    println!();
    println!(
        "  {}",
        dim.apply_to(format!(
            "config:  {}",
            miril_core::config_file_path().display()
        ))
    );
    println!(
        "  {}",
        dim.apply_to(format!(
            "hotkey:  {}   asr: {} ({})   polish: {}",
            config.general.hotkey, config.asr.backend, config.asr.model, config.polish.backend
        ))
    );

    println!();
    if hard_ok {
        println!(
            "  {} No blocking issues detected.",
            Style::new().green().bold().apply_to("✓")
        );
    } else {
        println!(
            "  {} Blocking issues above must be resolved before dictation works.",
            Style::new().red().bold().apply_to("✗")
        );
    }
    println!();

    hard_ok
}

fn check_model(
    registry: &miril_models::ModelRegistry,
    dm: &miril_models::DownloadManager,
    model_id: &str,
    label: &str,
    hard: bool,
    hard_ok: &mut bool,
) {
    match registry.by_id(model_id) {
        Some(m) if dm.is_downloaded(m) => ok(&format!("{label} model:    '{model_id}' downloaded")),
        Some(_) => {
            let msg = format!(
                "{label} model:    '{model_id}' not downloaded — miril models install {model_id}"
            );
            if hard {
                fail(&msg);
                *hard_ok = false;
            } else {
                warn(&msg);
            }
        }
        None => {
            let msg = format!("{label} model:    '{model_id}' unknown — miril models list");
            if hard {
                fail(&msg);
                *hard_ok = false;
            } else {
                warn(&msg);
            }
        }
    }
}

enum PortalStatus {
    Present,
    Absent,
    Unknown,
}

fn globalshortcuts_portal() -> PortalStatus {
    let output = std::process::Command::new("busctl")
        .args([
            "--user",
            "introspect",
            "org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
        ])
        .output();
    match output {
        Ok(o) if o.status.success() => {
            if String::from_utf8_lossy(&o.stdout).contains("GlobalShortcuts") {
                PortalStatus::Present
            } else {
                PortalStatus::Absent
            }
        }
        Ok(_) => PortalStatus::Absent,
        Err(_) => PortalStatus::Unknown,
    }
}

#[cfg(target_os = "linux")]
fn which(cmd: &str) -> bool {
    std::process::Command::new("which")
        .arg(cmd)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn ok(msg: &str) {
    println!("  {} {msg}", Style::new().green().bold().apply_to("✓"));
}

fn warn(msg: &str) {
    println!("  {} {msg}", Style::new().yellow().bold().apply_to("!"));
}

fn fail(msg: &str) {
    println!("  {} {msg}", Style::new().red().bold().apply_to("✗"));
}

fn info(msg: &str) {
    println!("    {msg}");
}
