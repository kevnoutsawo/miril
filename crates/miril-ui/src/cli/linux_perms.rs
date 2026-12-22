//! Linux input-permission setup: `input` group membership and `/dev/uinput`
//! access, required for the evdev hotkey backend and uinput text injection.
//!
//! On non-Linux platforms every function here is a no-op.

/// udev rule that grants the `input` group read/write on the uinput node.
#[cfg(target_os = "linux")]
const UDEV_RULE: &str = r#"KERNEL=="uinput", GROUP="input", MODE="0660""#;
#[cfg(target_os = "linux")]
const UDEV_RULE_PATH: &str = "/etc/udev/rules.d/99-miril-uinput.rules";
#[cfg(target_os = "linux")]
const MODULES_LOAD_PATH: &str = "/etc/modules-load.d/miril-uinput.conf";

/// Ensure the current user can use evdev + uinput. Prints status and, when
/// `interactive` is true and something is missing, offers to fix it via sudo.
/// When `interactive` is false, only prints manual instructions.
#[cfg(target_os = "linux")]
pub fn ensure_input_access(interactive: bool) {
    use console::Style;

    let green = Style::new().green().bold();
    let yellow = Style::new().yellow().bold();
    let dim = Style::new().dim();

    let in_group = in_input_group();
    let uinput_ok = uinput_writable();

    println!("  Input access:");
    println!(
        "    'input' group:  {}",
        if in_group {
            green.apply_to("✓ member").to_string()
        } else {
            yellow.apply_to("✗ not a member").to_string()
        }
    );
    println!(
        "    /dev/uinput:    {}",
        if uinput_ok {
            green.apply_to("✓ writable").to_string()
        } else {
            yellow.apply_to("✗ not writable").to_string()
        }
    );

    if in_group && uinput_ok {
        return;
    }

    println!();
    println!(
        "    {}",
        dim.apply_to(
            "Miril needs the 'input' group (global hotkey) and /dev/uinput access (paste)."
        )
    );

    if !interactive {
        print_manual_instructions();
        return;
    }

    let proceed = dialoguer::Confirm::new()
        .with_prompt("  Configure input access now? (needs sudo)")
        .default(true)
        .interact()
        .unwrap_or(false);

    if !proceed {
        print_manual_instructions();
        return;
    }

    match run_sudo_setup() {
        Ok(()) => {
            // Re-check what we can (group membership needs a fresh login).
            let uinput_now = uinput_writable();
            println!();
            if uinput_now {
                println!(
                    "  {} /dev/uinput is now writable.",
                    Style::new().green().bold().apply_to("✓")
                );
            } else {
                println!(
                    "  {} udev rule installed; /dev/uinput access applies after replugging or reboot.",
                    Style::new().yellow().bold().apply_to("!")
                );
            }
            println!(
                "  {} Log out and back in to activate 'input' group membership.",
                Style::new().yellow().bold().apply_to("!")
            );
        }
        Err(e) => {
            println!(
                "  {} Automatic setup failed: {e}",
                Style::new().red().bold().apply_to("✗")
            );
            print_manual_instructions();
        }
    }
    println!();
}

/// No-op on non-Linux platforms.
#[cfg(not(target_os = "linux"))]
pub fn ensure_input_access(_interactive: bool) {}

/// True if the current user is in the `input` group.
#[cfg(target_os = "linux")]
pub fn in_input_group() -> bool {
    use std::process::Command;
    Command::new("id")
        .arg("-nG")
        .output()
        .ok()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .split_whitespace()
                .any(|g| g == "input")
        })
        .unwrap_or(false)
}

/// True if `/dev/uinput` can be opened for writing.
#[cfg(target_os = "linux")]
pub fn uinput_writable() -> bool {
    std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/uinput")
        .is_ok()
}

/// Run the privileged setup steps in a single sudo invocation.
#[cfg(target_os = "linux")]
fn run_sudo_setup() -> Result<(), String> {
    use std::process::Command;

    let user = std::env::var("USER").unwrap_or_default();
    if user.is_empty() {
        return Err("could not determine current user ($USER unset)".to_string());
    }

    let script = format!(
        "set -e\n\
         printf '%s\\n' '{rule}' > {rule_path}\n\
         printf 'uinput\\n' > {mod_path}\n\
         modprobe uinput || true\n\
         udevadm control --reload-rules\n\
         udevadm trigger --name-match=uinput || true\n\
         usermod -aG input '{user}'\n",
        rule = UDEV_RULE,
        rule_path = UDEV_RULE_PATH,
        mod_path = MODULES_LOAD_PATH,
        user = user,
    );

    let status = Command::new("sudo")
        .arg("sh")
        .arg("-c")
        .arg(&script)
        .status()
        .map_err(|e| format!("failed to run sudo: {e}"))?;

    if status.success() {
        Ok(())
    } else {
        Err(format!("sudo exited with {status}"))
    }
}

/// Print the manual commands the user can run themselves.
#[cfg(target_os = "linux")]
fn print_manual_instructions() {
    println!();
    println!("  Run these commands manually, then log out and back in:");
    println!();
    println!("    sudo usermod -aG input $USER");
    println!("    echo '{UDEV_RULE}' | sudo tee {UDEV_RULE_PATH}");
    println!("    echo uinput | sudo tee {MODULES_LOAD_PATH}");
    println!("    sudo modprobe uinput");
    println!("    sudo udevadm control --reload-rules && sudo udevadm trigger --name-match=uinput");
    println!();
}
