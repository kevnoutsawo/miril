//! Manual smoke test for the hotkey backend.
//!
//! Run with: `cargo run -p miril-core --example hotkey_watch`
//! Then press and release the hotkey (default F9) and watch the printed events.
//! Ctrl+C to quit.

use miril_core::{HotkeyEvent, HotkeyManager};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt().init();

    let hotkey = std::env::args().nth(1).unwrap_or_else(|| "F9".to_string());
    println!("watching hotkey: {hotkey} — press it (Ctrl+C to quit)");

    let (_manager, rx) = HotkeyManager::register(&hotkey)?;

    while let Ok(event) = rx.recv() {
        match event {
            HotkeyEvent::Pressed => println!("PRESSED"),
            HotkeyEvent::Released => println!("RELEASED"),
        }
    }

    Ok(())
}
