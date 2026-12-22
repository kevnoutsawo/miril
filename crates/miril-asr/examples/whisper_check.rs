//! Smoke test: load the downloaded whisper-tiny model and run inference.
//!
//! Run with: `cargo run -p miril-asr --example whisper_check --features whisper`
//! Proves the whisper backend loads a real GGML model and executes inference
//! without crashing (transcribing near-silence — output may be empty).

#[cfg(feature = "whisper")]
fn main() {
    use miril_asr::{AsrBackend, WhisperBackend, default_model_dir};
    use miril_core::AudioBuffer;

    tracing_subscriber::fmt().init();

    let path = default_model_dir()
        .join("whisper-tiny")
        .join("ggml-tiny.bin");
    println!("loading model: {}", path.display());

    let backend =
        WhisperBackend::new(&path, Some("en".to_string())).expect("failed to load whisper model");
    println!("model loaded: {}", backend.name());

    // 2 seconds of near-silence at 16 kHz.
    let samples = vec![0.0_f32; 16_000 * 2];
    let audio = AudioBuffer::new(samples);

    match backend.transcribe(&audio) {
        Ok(t) => println!("transcription ok — text: {:?}", t.text),
        Err(e) => println!("transcription error: {e}"),
    }

    // Edge case: empty audio (a hotkey tap with no recorded speech) must return
    // an error gracefully, not panic — the worker turns this into the Error
    // state and keeps running.
    let empty = AudioBuffer::new(Vec::new());
    match backend.transcribe(&empty) {
        Ok(t) => println!("UNEXPECTED: empty audio produced {:?}", t.text),
        Err(e) => println!("empty-audio edge case ok — graceful error: {e}"),
    }
}

#[cfg(not(feature = "whisper"))]
fn main() {
    eprintln!("run with --features whisper");
}
