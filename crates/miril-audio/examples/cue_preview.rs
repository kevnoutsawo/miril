//! Play the dictation feedback cues once each, for auditioning.
//!
//! Run: `cargo run -p miril-audio --example cue_preview`

use miril_audio::feedback::{Cue, play};

fn main() {
    tracing_subscriber::fmt().init();
    println!("start cue…");
    play(Cue::Start);
    std::thread::sleep(std::time::Duration::from_millis(600));
    println!("complete cue…");
    play(Cue::Complete);
    std::thread::sleep(std::time::Duration::from_millis(600));
}
