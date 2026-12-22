//! Global hotkey registration and event dispatch.
//!
//! Selects a backend appropriate for the current platform and session:
//!
//! - Linux + Wayland: [`evdev_backend`] only. The `global-hotkey` crate goes
//!   through XWayland and can abort the process via `XGrabKey` `BadAccess`, so
//!   it is never used under Wayland.
//! - Linux + X11: evdev first, then `global-hotkey` as a fallback.
//! - macOS / Windows: `global-hotkey`.

#[cfg(target_os = "linux")]
mod evdev_backend;
mod global_hotkey_backend;

use std::sync::mpsc;

use crate::MirilError;
use global_hotkey_backend::GlobalHotkeyBackend;

/// Events emitted by the hotkey system.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyEvent {
    /// The dictation hotkey was pressed.
    Pressed,
    /// The dictation hotkey was released.
    Released,
}

/// The active hotkey backend behind [`HotkeyManager`].
enum Backend {
    GlobalHotkey(GlobalHotkeyBackend),
    #[cfg(target_os = "linux")]
    Evdev(evdev_backend::EvdevBackend),
}

/// Manages global hotkey registration and event dispatch across platforms.
pub struct HotkeyManager {
    backend: Backend,
}

impl HotkeyManager {
    /// Register the dictation hotkey, choosing a backend for this session.
    ///
    /// Returns the manager (keep it alive) and a receiver of [`HotkeyEvent`]s.
    pub fn register(hotkey_str: &str) -> Result<(Self, mpsc::Receiver<HotkeyEvent>), MirilError> {
        #[cfg(target_os = "linux")]
        {
            match detect_session() {
                DetectedSession::Wayland => {
                    // Wayland: evdev only. Never fall back to global-hotkey — it
                    // crashes the process under XWayland.
                    let (backend, rx) = evdev_backend::EvdevBackend::register(hotkey_str)?;
                    return Ok((
                        Self {
                            backend: Backend::Evdev(backend),
                        },
                        rx,
                    ));
                }
                DetectedSession::X11 | DetectedSession::Unknown => {
                    // X11: prefer evdev (no compositor grab conflicts), fall back
                    // to global-hotkey if no input devices are readable.
                    match evdev_backend::EvdevBackend::register(hotkey_str) {
                        Ok((backend, rx)) => {
                            return Ok((
                                Self {
                                    backend: Backend::Evdev(backend),
                                },
                                rx,
                            ));
                        }
                        Err(e) => {
                            tracing::warn!(
                                "evdev hotkey backend unavailable ({e}); falling back to global-hotkey"
                            );
                        }
                    }
                }
            }
        }

        let (backend, rx) = GlobalHotkeyBackend::register(hotkey_str)?;
        Ok((
            Self {
                backend: Backend::GlobalHotkey(backend),
            },
            rx,
        ))
    }

    /// Unregister the hotkey.
    pub fn unregister(&self) -> Result<(), MirilError> {
        match &self.backend {
            Backend::GlobalHotkey(b) => b.unregister(),
            #[cfg(target_os = "linux")]
            Backend::Evdev(b) => b.unregister(),
        }
    }
}

/// Number of readable keyboard devices visible to the evdev backend.
///
/// Used by diagnostics (`miril doctor`) to report whether the hotkey backend
/// will find any input devices. Returns 0 on permission failure (user not in
/// the `input` group) or when no keyboards are present.
#[cfg(target_os = "linux")]
pub fn available_keyboard_count() -> usize {
    evdev_backend::keyboard_count()
}

/// Detected session type for the current runtime environment.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DetectedSession {
    Wayland,
    X11,
    Unknown,
}

/// Detect the current session type from environment variables.
///
/// 1. `XDG_SESSION_TYPE == "wayland"` → Wayland
/// 2. `XDG_SESSION_TYPE == "x11"` → X11
/// 3. `WAYLAND_DISPLAY` set → Wayland
/// 4. `DISPLAY` set and non-empty → X11
/// 5. Otherwise → Unknown
#[cfg(target_os = "linux")]
fn detect_session() -> DetectedSession {
    match std::env::var("XDG_SESSION_TYPE").as_deref() {
        Ok("wayland") => DetectedSession::Wayland,
        Ok("x11") => DetectedSession::X11,
        _ => {
            if std::env::var("WAYLAND_DISPLAY").is_ok_and(|v| !v.is_empty()) {
                DetectedSession::Wayland
            } else if std::env::var("DISPLAY").is_ok_and(|v| !v.is_empty()) {
                DetectedSession::X11
            } else {
                DetectedSession::Unknown
            }
        }
    }
}
