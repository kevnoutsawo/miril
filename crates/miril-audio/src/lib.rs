//! # miril-audio
//!
//! Cross-platform audio capture and preprocessing for Miril.
//!
//! Handles microphone enumeration, audio recording via `cpal` (`capture`
//! feature, on by default; headless users like `mirild` turn it off),
//! Voice Activity Detection (VAD), resampling to 16kHz mono,
//! and configurable recording modes.

#[cfg(feature = "capture")]
mod capture;
#[cfg(feature = "capture")]
mod device;
#[cfg(feature = "capture")]
pub mod feedback;
mod resample;
mod vad;
mod wav;

#[cfg(feature = "capture")]
pub use capture::AudioCapture;
#[cfg(feature = "capture")]
pub use device::AudioDevice;
pub use resample::{resample_linear, stereo_to_mono, to_mono};
pub use vad::{EnergyVad, Vad};
pub use wav::{decode_wav, load_wav, save_wav};

/// Recording mode for audio sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordingMode {
    /// Record while the hotkey is held down.
    PushToTalk,
    /// Press hotkey to start, press again to stop.
    Toggle,
    /// Start on hotkey, stop automatically on sustained silence (VAD).
    VadAuto,
}
