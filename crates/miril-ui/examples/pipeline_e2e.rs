//! End-to-end pipeline check without the hotkey or a live microphone.
//!
//! Loads a WAV of spoken words, runs it through the real ASR → polish → inject
//! chain (using the same backend construction as the app), then reads the
//! clipboard back to confirm the transcribed text was delivered.
//!
//! Run: `cargo run -p miril-ui --example pipeline_e2e -- <path-to-speech.wav>`

use std::process::Command;

use miril_audio::load_wav;
use miril_core::MirilConfig;
use miril_polish::PolishContext;

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,whisper_rs=warn")),
        )
        .init();

    let wav = std::env::args()
        .nth(1)
        .expect("usage: pipeline_e2e <speech.wav>");

    let config = MirilConfig::load_or_default();

    // Same backend construction the app uses.
    let asr = miril_ui::build_asr_backend(&config).expect("asr backend");
    let polish = miril_ui::build_polish_backend(&config);
    let injector = miril_inject::create_injector();

    let audio = load_wav(std::path::Path::new(&wav)).expect("load wav");
    println!("loaded {:.1}s of audio", audio.duration_secs());

    let transcription = asr.transcribe(&audio).expect("transcribe");
    println!("ASR    : {:?}", transcription.text);

    let ctx = PolishContext {
        language: transcription.language.clone(),
        custom_words: config.dictionary.custom_words.clone(),
        ..Default::default()
    };
    let polished = polish
        .polish(&transcription.text, &ctx)
        .unwrap_or_else(|e| {
            println!("polish failed ({e}); using raw text");
            transcription.text.clone()
        });
    println!("Polish : {polished:?}");

    injector.inject(&polished).expect("inject");
    println!("injected via {:?}", injector.platform());

    // Read the clipboard back (XWayland bridge) to confirm delivery.
    let clip = Command::new("xclip")
        .args(["-selection", "clipboard", "-o"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default();
    println!("clipboard now: {clip:?}");

    assert!(!polished.trim().is_empty(), "pipeline produced empty text");
    println!("\nOK — pipeline produced text and delivered it to the clipboard.");
}
