//! Audio capture from microphone using cpal.
//!
//! Manages recording sessions: starts/stops audio streams,
//! accumulates samples, resamples to 16kHz mono, and returns
//! an `AudioBuffer` ready for ASR.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{Sample, SampleFormat, StreamConfig};
use miril_core::{AudioBuffer, MirilError};

use crate::device::AudioDevice;
use crate::resample::{resample_linear, to_mono};

/// Manages audio recording from an input device.
pub struct AudioCapture {
    device: AudioDevice,
    /// Shared flag: true while recording is active.
    recording: Arc<AtomicBool>,
    /// Accumulated audio samples (device native format, converted to f32).
    buffer: Arc<Mutex<Vec<f32>>>,
    /// Latest input level (RMS of the most recent chunk), as `f32::to_bits`.
    level: Arc<AtomicU32>,
    /// The active cpal stream (kept alive while recording).
    stream: Option<cpal::Stream>,
    /// The device's native sample rate.
    native_sample_rate: u32,
    /// The device's native channel count.
    native_channels: u16,
}

impl AudioCapture {
    /// Create a new AudioCapture for the given device.
    pub fn new(device: AudioDevice) -> Result<Self, MirilError> {
        let config = device.preferred_config()?;
        let native_sample_rate = config.sample_rate().0;
        let native_channels = config.channels();

        Ok(Self {
            device,
            recording: Arc::new(AtomicBool::new(false)),
            buffer: Arc::new(Mutex::new(Vec::new())),
            level: Arc::new(AtomicU32::new(0)),
            stream: None,
            native_sample_rate,
            native_channels,
        })
    }

    /// Create an AudioCapture using the default input device.
    pub fn default_device() -> Result<Self, MirilError> {
        let device = AudioDevice::default_input()?;
        Self::new(device)
    }

    /// Start recording audio.
    ///
    /// Audio samples are accumulated in an internal buffer.
    /// Call `stop()` to end recording and retrieve the audio.
    pub fn start(&mut self) -> Result<(), MirilError> {
        if self.stream.is_some() {
            return Err(MirilError::Audio("already recording".to_string()));
        }

        // Clear the buffer and pre-size it for ~10s of native-rate audio, so
        // the real-time audio callback almost never reallocates. A typical
        // dictation fits entirely; longer ones fall back to amortized growth.
        {
            let mut buf = self.buffer.lock().unwrap();
            buf.clear();
            let ten_secs = self.native_sample_rate as usize * self.native_channels as usize * 10;
            if buf.capacity() < ten_secs {
                buf.reserve(ten_secs);
            }
        }
        self.recording.store(true, Ordering::SeqCst);

        let config = self.device.preferred_config()?;
        let sample_format = config.sample_format();
        let stream_config: StreamConfig = config.into();

        let stream = match sample_format {
            SampleFormat::F32 => self.build_stream::<f32>(&stream_config),
            SampleFormat::F64 => self.build_stream::<f64>(&stream_config),
            SampleFormat::I8 => self.build_stream::<i8>(&stream_config),
            SampleFormat::I16 => self.build_stream::<i16>(&stream_config),
            SampleFormat::I32 => self.build_stream::<i32>(&stream_config),
            SampleFormat::U8 => self.build_stream::<u8>(&stream_config),
            SampleFormat::U16 => self.build_stream::<u16>(&stream_config),
            SampleFormat::U32 => self.build_stream::<u32>(&stream_config),
            format => {
                return Err(MirilError::Audio(format!(
                    "unsupported sample format: {format:?}"
                )));
            }
        }
        .map_err(|e| MirilError::Audio(format!("failed to build input stream: {e}")))?;

        stream
            .play()
            .map_err(|e| MirilError::Audio(format!("failed to start stream: {e}")))?;

        self.stream = Some(stream);
        tracing::info!(
            "recording started: {}Hz, {} ch, device={}",
            self.native_sample_rate,
            self.native_channels,
            self.device.name
        );

        Ok(())
    }

    /// Stop recording and return the captured audio as a 16kHz mono AudioBuffer.
    pub fn stop(&mut self) -> Result<AudioBuffer, MirilError> {
        self.recording.store(false, Ordering::SeqCst);
        self.level.store(0.0_f32.to_bits(), Ordering::Relaxed);

        // Drop the stream to stop the audio callback
        self.stream.take();

        let raw_samples = {
            let mut buf = self.buffer.lock().unwrap();
            std::mem::take(&mut *buf)
        };

        if raw_samples.is_empty() {
            return Err(MirilError::Audio("no audio recorded".to_string()));
        }

        // Convert to mono if multi-channel
        let mono = to_mono(&raw_samples, self.native_channels);

        // Resample to 16kHz
        let resampled = resample_linear(&mono, self.native_sample_rate, 16000);

        tracing::info!(
            "recording stopped: {:.2}s captured ({} samples at 16kHz)",
            resampled.len() as f32 / 16000.0,
            resampled.len()
        );

        Ok(AudioBuffer::new(resampled))
    }

    /// Build an input stream for any sample type, converting to f32 in the
    /// callback without intermediate allocation: samples are appended straight
    /// into the shared buffer and the level meter reads the appended slice.
    fn build_stream<T>(&self, config: &StreamConfig) -> Result<cpal::Stream, cpal::BuildStreamError>
    where
        T: cpal::SizedSample,
        f32: cpal::FromSample<T>,
    {
        let recording = self.recording.clone();
        let buffer = self.buffer.clone();
        let level = self.level.clone();

        self.device.device.build_input_stream(
            config,
            move |data: &[T], _: &cpal::InputCallbackInfo| {
                if recording.load(Ordering::Relaxed) {
                    let mut buf = buffer.lock().unwrap();
                    let start = buf.len();
                    buf.extend(data.iter().map(|&s| f32::from_sample(s)));
                    level.store(rms(&buf[start..]).to_bits(), Ordering::Relaxed);
                }
            },
            |err: cpal::StreamError| {
                tracing::error!("audio stream error: {}", err);
            },
            None,
        )
    }

    /// Check if currently recording.
    pub fn is_recording(&self) -> bool {
        self.recording.load(Ordering::Relaxed)
    }

    /// Get the device name.
    pub fn device_name(&self) -> &str {
        &self.device.name
    }

    /// Get the native sample rate of the device.
    pub fn native_sample_rate(&self) -> u32 {
        self.native_sample_rate
    }

    /// A shared handle to the live input level (RMS, `f32::to_bits`), updated
    /// from the audio callback. Read with `f32::from_bits`. Safe to poll from
    /// another thread (e.g. to drive a UI meter).
    pub fn level_handle(&self) -> Arc<AtomicU32> {
        self.level.clone()
    }

    /// Current input level (RMS of the most recent chunk, 0.0 when idle).
    pub fn level(&self) -> f32 {
        f32::from_bits(self.level.load(Ordering::Relaxed))
    }
}

/// Root-mean-square amplitude of a chunk of samples (0.0 for empty input).
fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f32 = samples.iter().map(|&s| s * s).sum();
    (sum_sq / samples.len() as f32).sqrt()
}
