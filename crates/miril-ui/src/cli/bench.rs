//! `miril bench` — time ASR + polish on a WAV and compare to the ROADMAP budget.
//!
//! Injection and the overlay are skipped (they need a focused field / a GUI);
//! those stages are measured live and logged per dictation (`miril::timing`).

use std::path::{Path, PathBuf};
use std::process::Command;

use miril_core::MirilConfig;
use miril_core::timing::print_row as row;

const SAMPLE_TEXT: &str = "Hello, this is a short benchmark of the Miril dictation pipeline.";

pub fn run_bench(wav: Option<PathBuf>, runs: usize) -> Result<(), Box<dyn std::error::Error>> {
    let wav = match wav {
        Some(p) => p,
        None => synth_clip()?,
    };
    let audio = miril_audio::load_wav(&wav)?;
    let config = MirilConfig::load_or_default();
    let asr = crate::build_asr_backend(&config)?;
    let polish = crate::build_polish_backend(&config);
    println!(
        "bench: {} ({:.1}s audio), {runs} runs + 1 warm-up, asr={} polish={}",
        wav.display(),
        audio.duration_secs(),
        config.asr.backend,
        if config.general.polish_enabled && !config.general.passthrough_mode {
            config.polish.backend.as_str()
        } else {
            "off"
        },
    );

    let run = || {
        crate::pipeline::transcribe_and_polish(
            asr.as_ref(),
            polish.as_ref(),
            &config,
            &audio,
            |_| {},
        )
    };
    let (first, _) = run()?; // warm-up: model load / caches
    println!("text : {:?}", first.polished_text);

    let (mut asr_ms, mut polish_ms, mut total_ms) = (Vec::new(), Vec::new(), Vec::new());
    for _ in 0..runs.max(1) {
        let (_, t) = run()?;
        asr_ms.push(t.asr_ms);
        if let Some(p) = t.polish_ms {
            polish_ms.push(p);
        }
        total_ms.push(t.asr_ms + t.polish_ms.unwrap_or(0.0));
    }

    println!(
        "\n{:<24} {:>9} {:>9} {:>10}",
        "stage", "p50 ms", "p95 ms", "budget ms"
    );
    row("asr (release->text)", &mut asr_ms, Some(150.0));
    row("polish", &mut polish_ms, Some(250.0));
    row("asr+polish", &mut total_ms, None);
    println!(
        "{:<24} {:>9} {:>9} {:>10}",
        "hotkey->overlay", "live", "live", "16"
    );
    println!(
        "{:<24} {:>9} {:>9} {:>10}",
        "injection", "live", "live", "30"
    );
    println!(
        "\nbudget: docs/ROADMAP.md (T1 machine, 10 s utterance; ASR budget assumes chunked ASR)."
    );
    println!("live stages: run `miril` and grep the log for `timings ms:`.");
    Ok(())
}

/// Synthesize a short 16 kHz clip with espeak-ng into the temp dir.
fn synth_clip() -> Result<PathBuf, Box<dyn std::error::Error>> {
    let out = std::env::temp_dir().join("miril-bench.wav");
    let status = Command::new("espeak-ng")
        .arg("-w")
        .arg(&out)
        .arg(SAMPLE_TEXT)
        .status()
        .map_err(|e| format!("espeak-ng not available ({e}); pass --wav <speech.wav>"))?;
    if !status.success() || !Path::new(&out).exists() {
        return Err("espeak-ng failed; pass --wav <speech.wav>".into());
    }
    Ok(out)
}
