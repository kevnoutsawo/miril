//! Microphone enumeration and selection.

use cpal::traits::{DeviceTrait, HostTrait};
use miril_core::MirilError;

/// Represents an audio input device (microphone).
pub struct AudioDevice {
    /// Human-readable device name.
    pub name: String,
    /// The underlying cpal device handle.
    pub(crate) device: cpal::Device,
}

impl AudioDevice {
    /// Enumerate all available audio input devices.
    pub fn enumerate() -> Result<Vec<AudioDevice>, MirilError> {
        let host = cpal::default_host();
        let devices = host
            .input_devices()
            .map_err(|e| MirilError::Audio(format!("failed to enumerate input devices: {e}")))?;

        let mut result = Vec::new();
        for device in devices {
            let name = device
                .name()
                .unwrap_or_else(|_| "Unknown device".to_string());
            result.push(AudioDevice { name, device });
        }
        Ok(result)
    }

    /// Get the default audio input device.
    pub fn default_input() -> Result<AudioDevice, MirilError> {
        let host = cpal::default_host();
        let device = host
            .default_input_device()
            .ok_or_else(|| MirilError::Audio("no default input device found".to_string()))?;
        let name = device
            .name()
            .unwrap_or_else(|_| "Default device".to_string());
        Ok(AudioDevice { name, device })
    }

    /// Get the preferred input stream configuration (highest quality available).
    pub(crate) fn preferred_config(&self) -> Result<cpal::SupportedStreamConfig, MirilError> {
        self.device
            .default_input_config()
            .map_err(|e| MirilError::Audio(format!("failed to get input config: {e}")))
    }
}

impl std::fmt::Debug for AudioDevice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioDevice")
            .field("name", &self.name)
            .finish()
    }
}
