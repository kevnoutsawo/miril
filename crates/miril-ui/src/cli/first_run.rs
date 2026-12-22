//! First-run detection and welcome message.

use console::Style;
use miril_core::config_file_path;

/// Check if this is a first run (no config file and no models installed).
pub fn is_first_run() -> bool {
    !config_file_path().exists()
}

/// Print a friendly first-run message guiding the user to setup.
pub fn print_first_run_message() {
    let bold = Style::new().bold();
    let cyan = Style::new().cyan().bold();
    let green = Style::new().green().bold();

    println!();
    println!(
        "  {} {}",
        bold.apply_to("Welcome to"),
        cyan.apply_to("Miril — offline AI voice dictation!")
    );
    println!();
    println!("  It looks like this is your first time running Miril.");
    println!("  Run the setup wizard to get started:");
    println!();
    println!("      {}", green.apply_to("miril setup"));
    println!();
    println!("  This will detect your hardware, recommend models, and download");
    println!("  everything you need. It only takes a minute.");
    println!();
}
