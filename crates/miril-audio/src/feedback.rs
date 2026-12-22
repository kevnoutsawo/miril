//! Short synthesized audio cues for dictation feedback.
//!
//! No audio assets: cues are rendered as sine notes at the output device's
//! native rate and played through cpal. Playback is fire-and-forget on a
//! short-lived thread, and every failure is swallowed (a missing output
//! device must never affect dictation).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

/// Which cue to play.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cue {
    /// Recording started (rising two-note blip).
    Start,
    /// Dictation delivered (settling two-note blip).
    Complete,
}

/// Play a cue without blocking the caller. Errors are logged at debug level
/// and otherwise ignored — feedback is best-effort by design.
pub fn play(cue: Cue) {
    std::thread::spawn(move || {
        if let Err(e) = play_blocking(cue) {
            tracing::debug!("audio cue {cue:?} skipped: {e}");
        }
    });
}

/// The notes of a cue: (frequency Hz, duration ms), played back to back.
fn notes(cue: Cue) -> [(f32, u64); 2] {
    match cue {
        Cue::Start => [(830.6, 60), (1244.5, 90)], // G#5 → D#6, rising
        Cue::Complete => [(1244.5, 60), (1046.5, 90)], // D#6 → C6, settling
    }
}

/// Render a cue as mono samples at `rate` Hz: sine notes with a short
/// attack/release envelope so there are no clicks.
fn render(cue: Cue, rate: u32) -> Vec<f32> {
    const GAIN: f32 = 0.12;
    let attack = (rate as f32 * 0.005) as usize; // 5ms
    let release = (rate as f32 * 0.035) as usize; // 35ms

    let mut samples = Vec::new();
    for (freq, ms) in notes(cue) {
        let len = (rate as u64 * ms / 1000) as usize;
        for i in 0..len {
            let env = ((i as f32 / attack as f32).min(1.0))
                .min((len - i) as f32 / release as f32)
                .clamp(0.0, 1.0);
            let phase = i as f32 / rate as f32 * freq * std::f32::consts::TAU;
            samples.push(phase.sin() * env * GAIN);
        }
    }
    samples
}

/// Render and play `cue` on the default output device, blocking until done.
fn play_blocking(cue: Cue) -> Result<(), String> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or("no default output device")?;
    let config = device
        .default_output_config()
        .map_err(|e| format!("no default output config: {e}"))?;

    let sample_format = config.sample_format();
    let config: cpal::StreamConfig = config.into();

    match sample_format {
        cpal::SampleFormat::F32 => run::<f32>(&device, &config, cue),
        cpal::SampleFormat::I16 => run::<i16>(&device, &config, cue),
        cpal::SampleFormat::U16 => run::<u16>(&device, &config, cue),
        cpal::SampleFormat::I32 => run::<i32>(&device, &config, cue),
        f => Err(format!("unsupported output sample format: {f:?}")),
    }
}

/// Feed the rendered cue to an output stream of sample type `T`, then let it
/// drain and drop the stream.
fn run<T>(device: &cpal::Device, config: &cpal::StreamConfig, cue: Cue) -> Result<(), String>
where
    T: cpal::SizedSample + cpal::FromSample<f32>,
{
    let rendered = Arc::new(render(cue, config.sample_rate.0));
    let total_ms = rendered.len() as u64 * 1000 / config.sample_rate.0 as u64;
    let channels = config.channels as usize;
    let pos = Arc::new(AtomicUsize::new(0));

    let stream = {
        let rendered = rendered.clone();
        let pos = pos.clone();
        device
            .build_output_stream(
                config,
                move |out: &mut [T], _: &cpal::OutputCallbackInfo| {
                    let mut i = pos.load(Ordering::Relaxed);
                    for frame in out.chunks_mut(channels) {
                        let v = rendered.get(i).copied().unwrap_or(0.0);
                        for sample in frame.iter_mut() {
                            *sample = T::from_sample(v);
                        }
                        i += 1;
                    }
                    pos.store(i, Ordering::Relaxed);
                },
                |e| tracing::debug!("audio cue stream error: {e}"),
                None,
            )
            .map_err(|e| format!("failed to build output stream: {e}"))?
    };

    stream.play().map_err(|e| format!("failed to play: {e}"))?;
    // Wait for the cue to finish (plus a margin for buffering), then drop.
    std::thread::sleep(Duration::from_millis(total_ms + 80));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rendered_cue_has_expected_length_and_no_clipping() {
        let rate = 48000;
        let samples = render(Cue::Start, rate);
        // 60ms + 90ms at 48kHz.
        assert_eq!(samples.len(), (48 * 60 + 48 * 90) as usize);
        assert!(samples.iter().all(|s| s.abs() <= 0.2));
    }

    #[test]
    fn cue_starts_and_ends_near_silence() {
        let samples = render(Cue::Complete, 48000);
        assert!(samples.first().unwrap().abs() < 0.01);
        assert!(samples.last().unwrap().abs() < 0.02);
    }
}
