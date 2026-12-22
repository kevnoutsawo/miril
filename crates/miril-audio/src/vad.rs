//! Voice Activity Detection (VAD).
//!
//! Provides a trait-based VAD interface with an energy-based implementation.
//! The energy-based VAD detects speech by comparing the RMS energy of audio
//! frames against a threshold.

/// Trait for Voice Activity Detection.
pub trait Vad: Send + Sync {
    /// Returns `true` if the given audio frame contains speech.
    fn is_speech(&mut self, samples: &[f32], sample_rate: u32) -> bool;

    /// Reset the VAD state for a new recording session.
    fn reset(&mut self);
}

/// Simple energy-based Voice Activity Detection.
///
/// Detects speech by comparing the RMS (Root Mean Square) energy
/// of audio frames against a configurable threshold.
pub struct EnergyVad {
    /// RMS threshold above which audio is considered speech.
    threshold: f32,
    /// Number of consecutive silent frames needed to declare end of speech.
    silence_frames_required: usize,
    /// Current count of consecutive silent frames.
    consecutive_silent: usize,
    /// Whether speech has been detected at all in this session.
    speech_started: bool,
}

impl EnergyVad {
    /// Create a new energy-based VAD with the given threshold.
    ///
    /// - `threshold`: RMS energy threshold (0.0-1.0). Lower = more sensitive.
    ///   Typical values: 0.01-0.05 for quiet environments, 0.05-0.15 for noisy.
    /// - `silence_duration_secs`: how many seconds of silence before declaring end of speech.
    /// - `frame_duration_ms`: duration of each audio frame in milliseconds.
    pub fn new(threshold: f32, silence_duration_secs: f32, frame_duration_ms: u32) -> Self {
        let frames_per_sec = 1000.0 / frame_duration_ms as f32;
        let silence_frames_required = (silence_duration_secs * frames_per_sec).ceil() as usize;
        Self {
            threshold,
            silence_frames_required,
            consecutive_silent: 0,
            speech_started: false,
        }
    }

    /// Create a VAD with sensible defaults for dictation.
    ///
    /// Threshold: 0.02 (sensitive), silence timeout: 1.5 seconds, 30ms frames.
    pub fn default_for_dictation() -> Self {
        Self::new(0.02, 1.5, 30)
    }

    /// Returns `true` if sustained silence has been detected after speech,
    /// indicating the user has finished speaking.
    pub fn end_of_speech(&self) -> bool {
        self.speech_started && self.consecutive_silent >= self.silence_frames_required
    }
}

impl Default for EnergyVad {
    fn default() -> Self {
        Self::default_for_dictation()
    }
}

impl Vad for EnergyVad {
    fn is_speech(&mut self, samples: &[f32], _sample_rate: u32) -> bool {
        let rms = compute_rms(samples);
        let is_speech = rms > self.threshold;

        if is_speech {
            self.speech_started = true;
            self.consecutive_silent = 0;
        } else if self.speech_started {
            self.consecutive_silent += 1;
        }

        is_speech
    }

    fn reset(&mut self) {
        self.consecutive_silent = 0;
        self.speech_started = false;
    }
}

/// Compute the Root Mean Square energy of an audio frame.
fn compute_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f32 = samples.iter().map(|&s| s * s).sum();
    (sum_sq / samples.len() as f32).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_is_not_speech() {
        let mut vad = EnergyVad::new(0.02, 1.0, 30);
        let silence = vec![0.0f32; 480];
        assert!(!vad.is_speech(&silence, 16000));
    }

    #[test]
    fn loud_signal_is_speech() {
        let mut vad = EnergyVad::new(0.02, 1.0, 30);
        let loud: Vec<f32> = (0..480).map(|i| (i as f32 * 0.1).sin() * 0.5).collect();
        assert!(vad.is_speech(&loud, 16000));
    }

    #[test]
    fn end_of_speech_after_sustained_silence() {
        // 30ms frames, 0.5s silence timeout → need ~17 silent frames
        let mut vad = EnergyVad::new(0.02, 0.5, 30);
        let loud: Vec<f32> = (0..480).map(|i| (i as f32 * 0.1).sin() * 0.5).collect();
        let silence = vec![0.0f32; 480];

        // Start with speech
        vad.is_speech(&loud, 16000);
        assert!(!vad.end_of_speech());

        // Feed silence frames until end of speech is detected
        for _ in 0..20 {
            vad.is_speech(&silence, 16000);
        }
        assert!(vad.end_of_speech());
    }

    #[test]
    fn reset_clears_state() {
        let mut vad = EnergyVad::new(0.02, 0.5, 30);
        let loud: Vec<f32> = (0..480).map(|i| (i as f32 * 0.1).sin() * 0.5).collect();
        vad.is_speech(&loud, 16000);
        assert!(vad.speech_started);

        vad.reset();
        assert!(!vad.speech_started);
        assert_eq!(vad.consecutive_silent, 0);
    }

    #[test]
    fn rms_of_empty_is_zero() {
        assert_eq!(compute_rms(&[]), 0.0);
    }
}
