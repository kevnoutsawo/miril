//! Global hotkey backend built on the `global-hotkey` crate.
//!
//! This backend is only safe to use on X11, macOS, and Windows. On a Wayland
//! session it registers through XWayland and `XGrabKey` can collide with the
//! compositor's own grabs, which aborts the process. Selection logic in the
//! parent module must never choose this backend under Wayland.

use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager};
use std::str::FromStr;
use std::sync::mpsc;

use super::HotkeyEvent;
use crate::MirilError;

/// Global-hotkey-based backend. Holds the manager alive and the registered key.
pub struct GlobalHotkeyBackend {
    manager: GlobalHotKeyManager,
    hotkey: HotKey,
}

impl GlobalHotkeyBackend {
    /// Register a global hotkey from a string like "Super+Shift+Space".
    pub fn register(hotkey_str: &str) -> Result<(Self, mpsc::Receiver<HotkeyEvent>), MirilError> {
        let manager = GlobalHotKeyManager::new()
            .map_err(|e| MirilError::Config(format!("failed to create hotkey manager: {e}")))?;

        let hotkey = parse_hotkey(hotkey_str)?;

        manager.register(hotkey).map_err(|e| {
            MirilError::Config(format!("failed to register hotkey '{hotkey_str}': {e}"))
        })?;

        tracing::info!("hotkey backend: global-hotkey ({hotkey_str})");

        let (tx, rx) = mpsc::channel();
        let hotkey_id = hotkey.id();

        // Spawn a thread to forward global-hotkey events to our channel.
        std::thread::spawn(move || {
            let receiver = GlobalHotKeyEvent::receiver();
            while let Ok(event) = receiver.recv() {
                if event.id() == hotkey_id {
                    let hk_event = match event.state() {
                        global_hotkey::HotKeyState::Pressed => HotkeyEvent::Pressed,
                        global_hotkey::HotKeyState::Released => HotkeyEvent::Released,
                    };
                    if tx.send(hk_event).is_err() {
                        break;
                    }
                }
            }
        });

        Ok((Self { manager, hotkey }, rx))
    }

    /// Unregister the hotkey.
    pub fn unregister(&self) -> Result<(), MirilError> {
        self.manager
            .unregister(self.hotkey)
            .map_err(|e| MirilError::Config(format!("failed to unregister hotkey: {e}")))?;
        Ok(())
    }
}

/// Parse a hotkey string like "Super+Shift+Space" into a `HotKey`.
fn parse_hotkey(s: &str) -> Result<HotKey, MirilError> {
    let parts: Vec<&str> = s.split('+').map(str::trim).collect();
    if parts.is_empty() {
        return Err(MirilError::Config("empty hotkey string".to_string()));
    }

    let mut modifiers = Modifiers::empty();
    let mut key_code = None;

    for part in &parts {
        match part.to_lowercase().as_str() {
            "super" | "meta" | "win" | "cmd" | "command" => modifiers |= Modifiers::SUPER,
            "ctrl" | "control" => modifiers |= Modifiers::CONTROL,
            "alt" | "option" => modifiers |= Modifiers::ALT,
            "shift" => modifiers |= Modifiers::SHIFT,
            key => {
                if key_code.is_some() {
                    return Err(MirilError::Config(format!(
                        "multiple keys in hotkey string: '{s}'"
                    )));
                }
                key_code = Some(parse_key_code(key)?);
            }
        }
    }

    let code = key_code
        .ok_or_else(|| MirilError::Config(format!("no key specified in hotkey string: '{s}'")))?;

    let mods = if modifiers.is_empty() {
        None
    } else {
        Some(modifiers)
    };

    Ok(HotKey::new(mods, code))
}

/// Parse a single key name into a `Code`.
fn parse_key_code(key: &str) -> Result<Code, MirilError> {
    // Try the standard FromStr implementation first.
    if let Ok(code) = Code::from_str(&format!("Key{}", key.to_uppercase())) {
        return Ok(code);
    }

    // Handle common key names.
    match key.to_lowercase().as_str() {
        "space" => Ok(Code::Space),
        "enter" | "return" => Ok(Code::Enter),
        "tab" => Ok(Code::Tab),
        "escape" | "esc" => Ok(Code::Escape),
        "backspace" => Ok(Code::Backspace),
        "delete" | "del" => Ok(Code::Delete),
        "up" => Ok(Code::ArrowUp),
        "down" => Ok(Code::ArrowDown),
        "left" => Ok(Code::ArrowLeft),
        "right" => Ok(Code::ArrowRight),
        "home" => Ok(Code::Home),
        "end" => Ok(Code::End),
        "pageup" => Ok(Code::PageUp),
        "pagedown" => Ok(Code::PageDown),
        "f1" => Ok(Code::F1),
        "f2" => Ok(Code::F2),
        "f3" => Ok(Code::F3),
        "f4" => Ok(Code::F4),
        "f5" => Ok(Code::F5),
        "f6" => Ok(Code::F6),
        "f7" => Ok(Code::F7),
        "f8" => Ok(Code::F8),
        "f9" => Ok(Code::F9),
        "f10" => Ok(Code::F10),
        "f11" => Ok(Code::F11),
        "f12" => Ok(Code::F12),
        // Single letter keys
        k if k.len() == 1 && k.chars().next().unwrap().is_ascii_alphabetic() => {
            let upper = format!("Key{}", k.to_uppercase());
            Code::from_str(&upper).map_err(|_| MirilError::Config(format!("unknown key: '{key}'")))
        }
        // Digit keys
        k if k.len() == 1 && k.chars().next().unwrap().is_ascii_digit() => {
            let digit = format!("Digit{k}");
            Code::from_str(&digit).map_err(|_| MirilError::Config(format!("unknown key: '{key}'")))
        }
        _ => Err(MirilError::Config(format!("unknown key: '{key}'"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_super_shift_space() {
        let hotkey = parse_hotkey("Super+Shift+Space").unwrap();
        let _ = hotkey.id();
    }

    #[test]
    fn parse_ctrl_alt_d() {
        let hotkey = parse_hotkey("Ctrl+Alt+D").unwrap();
        let _ = hotkey.id();
    }

    #[test]
    fn parse_single_key_f9() {
        let hotkey = parse_hotkey("F9").unwrap();
        let _ = hotkey.id();
    }

    #[test]
    fn parse_empty_string_errors() {
        assert!(parse_hotkey("").is_err());
    }

    #[test]
    fn parse_modifiers_only_errors() {
        assert!(parse_hotkey("Ctrl+Shift").is_err());
    }

    #[test]
    fn parse_key_code_space() {
        assert!(matches!(parse_key_code("space"), Ok(Code::Space)));
    }

    #[test]
    fn parse_key_code_letter() {
        assert!(parse_key_code("a").is_ok());
        assert!(parse_key_code("Z").is_ok());
    }

    #[test]
    fn parse_key_code_digit() {
        assert!(parse_key_code("5").is_ok());
    }

    #[test]
    fn parse_key_code_unknown() {
        assert!(parse_key_code("foobar").is_err());
    }
}
