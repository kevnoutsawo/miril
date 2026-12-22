//! WAV file I/O (no audio device needed).

use miril_core::{AudioBuffer, MirilError};

use crate::resample::{resample_linear, to_mono};

/// Save an AudioBuffer to a WAV file (useful for debugging and testing).
pub fn save_wav(buffer: &AudioBuffer, path: &std::path::Path) -> Result<(), MirilError> {
    let spec = hound::WavSpec {
        channels: buffer.channels,
        sample_rate: buffer.sample_rate,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut writer = hound::WavWriter::create(path, spec)
        .map_err(|e| MirilError::Audio(format!("failed to create WAV file: {e}")))?;
    for &sample in &buffer.samples {
        writer
            .write_sample(sample)
            .map_err(|e| MirilError::Audio(format!("failed to write WAV sample: {e}")))?;
    }
    writer
        .finalize()
        .map_err(|e| MirilError::Audio(format!("failed to finalize WAV file: {e}")))?;
    Ok(())
}

/// Load a WAV file into an AudioBuffer (resampled to 16kHz mono).
pub fn load_wav(path: &std::path::Path) -> Result<AudioBuffer, MirilError> {
    let file = std::fs::File::open(path)
        .map_err(|e| MirilError::Audio(format!("failed to open WAV file: {e}")))?;
    decode_wav(std::io::BufReader::new(file))
}

/// Decode WAV bytes (any rate / channel count, int or float PCM) into a
/// 16 kHz mono AudioBuffer.
pub fn decode_wav<R: std::io::Read>(reader: R) -> Result<AudioBuffer, MirilError> {
    let reader = hound::WavReader::new(reader)
        .map_err(|e| MirilError::Audio(format!("not a valid WAV file: {e}")))?;
    let spec = reader.spec();
    let sample_count = reader.len() as usize;
    let mut samples: Vec<f32> = Vec::with_capacity(sample_count);
    match spec.sample_format {
        hound::SampleFormat::Float => {
            for s in reader.into_samples::<f32>() {
                samples.push(
                    s.map_err(|e| MirilError::Audio(format!("failed to read WAV samples: {e}")))?,
                );
            }
        }
        hound::SampleFormat::Int => {
            let inv_max = 1.0 / (1u32 << (spec.bits_per_sample - 1)) as f32;
            for s in reader.into_samples::<i32>() {
                let v =
                    s.map_err(|e| MirilError::Audio(format!("failed to read WAV samples: {e}")))?;
                samples.push(v as f32 * inv_max);
            }
        }
    }

    let mono = if spec.channels <= 1 {
        samples
    } else {
        to_mono(&samples, spec.channels)
    };
    let resampled = if spec.sample_rate == 16000 {
        mono
    } else {
        resample_linear(&mono, spec.sample_rate, 16000)
    };
    Ok(AudioBuffer::new(resampled))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_resamples_stereo_int16_to_16k_mono() {
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 8000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut bytes = std::io::Cursor::new(Vec::new());
        let mut w = hound::WavWriter::new(&mut bytes, spec).unwrap();
        for _ in 0..8000 {
            w.write_sample(i16::MAX / 2).unwrap();
            w.write_sample(i16::MAX / 2).unwrap();
        }
        w.finalize().unwrap();
        let buf = decode_wav(std::io::Cursor::new(bytes.into_inner())).unwrap();
        assert!((buf.duration_secs() - 1.0).abs() < 0.01);
        assert!((buf.samples[100] - 0.5).abs() < 0.01);
        assert!(decode_wav(&b"not a wav"[..]).is_err());
    }
}
