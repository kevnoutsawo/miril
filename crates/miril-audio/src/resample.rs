//! Audio resampling utilities.
//!
//! Provides linear interpolation resampling to convert audio
//! from the device's native sample rate to 16kHz mono.

/// Resample audio using linear interpolation.
///
/// Converts `samples` from `from_rate` Hz to `to_rate` Hz.
/// This is adequate quality for speech recognition (ASR models
/// are robust to minor resampling artifacts).
pub fn resample_linear(samples: &[f32], from_rate: u32, to_rate: u32) -> Vec<f32> {
    if from_rate == to_rate || samples.is_empty() {
        return samples.to_vec();
    }

    let ratio = from_rate as f64 / to_rate as f64;
    let output_len = (samples.len() as f64 / ratio).ceil() as usize;
    let mut output = Vec::with_capacity(output_len);

    for i in 0..output_len {
        let src_idx = i as f64 * ratio;
        let idx = src_idx as usize;
        let frac = (src_idx - idx as f64) as f32;

        let sample = if idx + 1 < samples.len() {
            samples[idx] * (1.0 - frac) + samples[idx + 1] * frac
        } else if idx < samples.len() {
            samples[idx]
        } else {
            0.0
        };
        output.push(sample);
    }

    output
}

/// Convert stereo interleaved samples to mono by averaging channels.
pub fn stereo_to_mono(samples: &[f32]) -> Vec<f32> {
    samples
        .chunks_exact(2)
        .map(|pair| (pair[0] + pair[1]) * 0.5)
        .collect()
}

/// Convert multi-channel interleaved samples to mono by averaging all channels.
pub fn to_mono(samples: &[f32], channels: u16) -> Vec<f32> {
    if channels == 1 {
        return samples.to_vec();
    }
    let ch = channels as usize;
    samples
        .chunks_exact(ch)
        .map(|frame| frame.iter().sum::<f32>() / channels as f32)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_rate_is_identity() {
        let samples = vec![1.0, 2.0, 3.0, 4.0];
        let result = resample_linear(&samples, 16000, 16000);
        assert_eq!(result, samples);
    }

    #[test]
    fn downsample_halves_length() {
        // 48kHz to 16kHz = 3:1 ratio
        let samples: Vec<f32> = (0..48000).map(|i| (i as f32).sin()).collect();
        let result = resample_linear(&samples, 48000, 16000);
        // Should be approximately 16000 samples
        assert!((result.len() as i64 - 16000).abs() <= 1);
    }

    #[test]
    fn stereo_to_mono_averages() {
        let stereo = vec![1.0, 0.0, 0.5, 0.5, 0.0, 1.0];
        let mono = stereo_to_mono(&stereo);
        assert_eq!(mono, vec![0.5, 0.5, 0.5]);
    }

    #[test]
    fn to_mono_passthrough_for_single_channel() {
        let samples = vec![1.0, 2.0, 3.0];
        let result = to_mono(&samples, 1);
        assert_eq!(result, samples);
    }

    #[test]
    fn empty_input_returns_empty() {
        let result = resample_linear(&[], 48000, 16000);
        assert!(result.is_empty());
    }
}
