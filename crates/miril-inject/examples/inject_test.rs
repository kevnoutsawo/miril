//! Manual smoke test for text injection.
//!
//! Run with: `cargo run -p miril-inject --example inject_test`
//! You have 3 seconds to focus a text editor; the text is then injected.
//! If /dev/uinput is unavailable, the auto-selected injector falls back to the
//! clipboard-only path (text is copied; paste manually).

use miril_inject::create_injector;

fn main() {
    tracing_subscriber::fmt().init();

    let injector = create_injector();
    println!("selected injector platform: {:?}", injector.platform());
    println!("focus a text field — injecting in 3 seconds...");
    std::thread::sleep(std::time::Duration::from_secs(3));

    match injector.inject("hello from miril") {
        Ok(()) => println!("inject() returned Ok"),
        Err(e) => println!("inject() failed: {e}"),
    }
}
