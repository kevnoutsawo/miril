//! Synthesize a single F9 press+release via a uinput virtual keyboard.
//!
//! Used to verify the evdev hotkey path end-to-end without a human keypress:
//! run `miril` in the background, then run this — the running app's evdev
//! backend should read the synthesized F9 and start/stop dictation.
//!
//! Requires `/dev/uinput` to be writable (run `miril setup` first).
//! Run: `cargo run -p miril-core --example synth_f9 [pre_delay_ms] [hold_ms]`
//!
//! The device advertises A + Enter alongside F9 so it passes the evdev
//! backend's keyboard heuristic. `pre_delay_ms` is how long to wait after
//! creating the device before tapping F9 — long enough to start `miril` in
//! between, since the backend only enumerates devices present at startup.

use std::time::Duration;

use evdev::uinput::VirtualDevice;
use evdev::{AttributeSet, KeyCode, KeyEvent};

fn main() {
    let mut args = std::env::args().skip(1);
    let pre_delay_ms: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(800);
    let hold_ms: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(1200);

    let mut keys = AttributeSet::<KeyCode>::new();
    keys.insert(KeyCode::KEY_A);
    keys.insert(KeyCode::KEY_ENTER);
    keys.insert(KeyCode::KEY_F9);

    let mut device = VirtualDevice::builder()
        .expect("open /dev/uinput (run 'miril setup' to install the udev rule)")
        .name("miril-test-keyboard")
        .with_keys(&keys)
        .expect("register keys")
        .build()
        .expect("build uinput device");

    println!("virtual keyboard created; waiting {pre_delay_ms}ms before F9 tap");
    std::thread::sleep(Duration::from_millis(pre_delay_ms));

    println!("F9 down");
    device
        .emit(&[*KeyEvent::new(KeyCode::KEY_F9, 1)])
        .expect("emit down");
    std::thread::sleep(Duration::from_millis(hold_ms));

    println!("F9 up");
    device
        .emit(&[*KeyEvent::new(KeyCode::KEY_F9, 0)])
        .expect("emit up");

    // Optional: after `enter_delay_ms`, tap Enter (3rd arg). Used to submit a
    // focused entry field so a paste can be read back for verification.
    let enter_delay_ms: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    if enter_delay_ms > 0 {
        std::thread::sleep(Duration::from_millis(enter_delay_ms));
        println!("Enter tap");
        device
            .emit(&[*KeyEvent::new(KeyCode::KEY_ENTER, 1)])
            .expect("emit enter down");
        std::thread::sleep(Duration::from_millis(40));
        device
            .emit(&[*KeyEvent::new(KeyCode::KEY_ENTER, 0)])
            .expect("emit enter up");
    }

    std::thread::sleep(Duration::from_millis(200));
    println!("done");
}
