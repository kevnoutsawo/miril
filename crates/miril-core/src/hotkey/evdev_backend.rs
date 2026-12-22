//! evdev-based hotkey backend for Linux.
//!
//! Reads key press/release events directly from `/dev/input/event*` devices.
//! This is the correct path on Wayland (GNOME 46, KDE, wlroots) where the
//! `global-hotkey` crate crashes and no GlobalShortcuts portal exists. It also
//! works on X11.
//!
//! Requires read access to the input devices — the user must be in the `input`
//! group. Devices are observed only (never grabbed), so other applications keep
//! receiving the keys normally.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use evdev::{Device, EventSummary, KeyCode};

use super::HotkeyEvent;
use crate::MirilError;

/// A parsed hotkey: one main key plus zero or more modifier groups. Each group
/// lists the physical keys that satisfy that modifier (e.g. left/right shift).
struct HotkeySpec {
    main: KeyCode,
    modifier_groups: Vec<Vec<KeyCode>>,
}

impl HotkeySpec {
    /// True when the main key is held and every modifier group has at least one
    /// of its keys held.
    fn is_satisfied(&self, pressed: &HashSet<KeyCode>) -> bool {
        pressed.contains(&self.main)
            && self
                .modifier_groups
                .iter()
                .all(|group| group.iter().any(|k| pressed.contains(k)))
    }
}

/// evdev hotkey backend. Owns a stop flag that halts the reader threads on drop.
pub struct EvdevBackend {
    stop: Arc<AtomicBool>,
}

impl Drop for EvdevBackend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

impl EvdevBackend {
    /// Register the hotkey and start watching all keyboard devices.
    pub fn register(hotkey_str: &str) -> Result<(Self, mpsc::Receiver<HotkeyEvent>), MirilError> {
        let spec = Arc::new(parse_spec(hotkey_str)?);

        let keyboards: Vec<Device> = evdev::enumerate()
            .map(|(_path, dev)| dev)
            .filter(is_keyboard)
            .collect();

        if keyboards.is_empty() {
            return Err(MirilError::Config(
                "evdev: no readable keyboard devices — add your user to the 'input' group \
                 (sudo usermod -aG input $USER) and log out/in, or run 'miril setup'"
                    .to_string(),
            ));
        }

        let device_count = keyboards.len();
        let (tx, rx) = mpsc::channel();
        let pressed = Arc::new(Mutex::new(HashSet::new()));
        let satisfied = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));

        for mut device in keyboards {
            let tx = tx.clone();
            let pressed = pressed.clone();
            let satisfied = satisfied.clone();
            let spec = spec.clone();
            let stop = stop.clone();

            std::thread::spawn(move || {
                loop {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    let events = match device.fetch_events() {
                        Ok(events) => events,
                        Err(e) => {
                            tracing::debug!("evdev: device read ended: {e}");
                            return;
                        }
                    };
                    for event in events {
                        let EventSummary::Key(_, key, value) = event.destructure() else {
                            continue;
                        };
                        // value: 1 = press, 0 = release, 2 = autorepeat (ignored).
                        let emit = {
                            let mut set = pressed.lock().unwrap();
                            match value {
                                1 => {
                                    set.insert(key);
                                }
                                0 => {
                                    set.remove(&key);
                                }
                                _ => continue,
                            }
                            let now = spec.is_satisfied(&set);
                            let was = satisfied.swap(now, Ordering::SeqCst);
                            match (was, now) {
                                (false, true) => Some(HotkeyEvent::Pressed),
                                (true, false) => Some(HotkeyEvent::Released),
                                _ => None,
                            }
                        };
                        if let Some(ev) = emit
                            && tx.send(ev).is_err()
                        {
                            return;
                        }
                    }
                }
            });
        }

        tracing::info!("hotkey backend: evdev ({hotkey_str}, {device_count} keyboard device(s))");

        Ok((Self { stop }, rx))
    }

    /// Stop watching. Reader threads exit after their next event.
    pub fn unregister(&self) -> Result<(), MirilError> {
        self.stop.store(true, Ordering::SeqCst);
        Ok(())
    }
}

/// Count readable keyboard devices (for diagnostics).
pub(super) fn keyboard_count() -> usize {
    evdev::enumerate()
        .filter(|(_path, dev)| is_keyboard(dev))
        .count()
}

/// A device is treated as a keyboard if it reports both a letter and Enter.
fn is_keyboard(device: &Device) -> bool {
    device
        .supported_keys()
        .is_some_and(|keys| keys.contains(KeyCode::KEY_A) && keys.contains(KeyCode::KEY_ENTER))
}

/// Parse a hotkey string like "Super+Shift+Space" or "F9" into a [`HotkeySpec`].
fn parse_spec(s: &str) -> Result<HotkeySpec, MirilError> {
    let parts: Vec<&str> = s
        .split('+')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    if parts.is_empty() {
        return Err(MirilError::Config("empty hotkey string".to_string()));
    }

    let mut modifier_groups: Vec<Vec<KeyCode>> = Vec::new();
    let mut main: Option<KeyCode> = None;

    for part in &parts {
        match part.to_lowercase().as_str() {
            "super" | "meta" | "win" | "cmd" | "command" => {
                modifier_groups.push(vec![KeyCode::KEY_LEFTMETA, KeyCode::KEY_RIGHTMETA]);
            }
            "ctrl" | "control" => {
                modifier_groups.push(vec![KeyCode::KEY_LEFTCTRL, KeyCode::KEY_RIGHTCTRL]);
            }
            "shift" => {
                modifier_groups.push(vec![KeyCode::KEY_LEFTSHIFT, KeyCode::KEY_RIGHTSHIFT]);
            }
            "alt" | "option" => {
                modifier_groups.push(vec![KeyCode::KEY_LEFTALT, KeyCode::KEY_RIGHTALT]);
            }
            key => {
                if main.is_some() {
                    return Err(MirilError::Config(format!(
                        "multiple keys in hotkey string: '{s}'"
                    )));
                }
                main = Some(parse_main_key(key)?);
            }
        }
    }

    let main = main
        .ok_or_else(|| MirilError::Config(format!("no key specified in hotkey string: '{s}'")))?;

    Ok(HotkeySpec {
        main,
        modifier_groups,
    })
}

/// Map a single key name to its evdev [`KeyCode`].
fn parse_main_key(key: &str) -> Result<KeyCode, MirilError> {
    let k = key.to_lowercase();
    let code = match k.as_str() {
        "space" => KeyCode::KEY_SPACE,
        "enter" | "return" => KeyCode::KEY_ENTER,
        "tab" => KeyCode::KEY_TAB,
        "escape" | "esc" => KeyCode::KEY_ESC,
        "backspace" => KeyCode::KEY_BACKSPACE,
        "delete" | "del" => KeyCode::KEY_DELETE,
        "up" => KeyCode::KEY_UP,
        "down" => KeyCode::KEY_DOWN,
        "left" => KeyCode::KEY_LEFT,
        "right" => KeyCode::KEY_RIGHT,
        "home" => KeyCode::KEY_HOME,
        "end" => KeyCode::KEY_END,
        "pageup" => KeyCode::KEY_PAGEUP,
        "pagedown" => KeyCode::KEY_PAGEDOWN,
        "f1" => KeyCode::KEY_F1,
        "f2" => KeyCode::KEY_F2,
        "f3" => KeyCode::KEY_F3,
        "f4" => KeyCode::KEY_F4,
        "f5" => KeyCode::KEY_F5,
        "f6" => KeyCode::KEY_F6,
        "f7" => KeyCode::KEY_F7,
        "f8" => KeyCode::KEY_F8,
        "f9" => KeyCode::KEY_F9,
        "f10" => KeyCode::KEY_F10,
        "f11" => KeyCode::KEY_F11,
        "f12" => KeyCode::KEY_F12,
        _ if k.len() == 1 => {
            let c = k.chars().next().unwrap();
            if c.is_ascii_alphabetic() {
                // KEY_A == 30 .. KEY_Z; map by letter offset via evdev's contiguous
                // scancode range is NOT contiguous alphabetically, so match explicitly.
                letter_key(c)?
            } else if c.is_ascii_digit() {
                digit_key(c)?
            } else {
                return Err(MirilError::Config(format!("unknown key: '{key}'")));
            }
        }
        _ => return Err(MirilError::Config(format!("unknown key: '{key}'"))),
    };
    Ok(code)
}

/// Map an ASCII letter to its evdev [`KeyCode`]. Letters are not contiguous in
/// the evdev scancode space, so the mapping is explicit.
fn letter_key(c: char) -> Result<KeyCode, MirilError> {
    let code = match c {
        'a' => KeyCode::KEY_A,
        'b' => KeyCode::KEY_B,
        'c' => KeyCode::KEY_C,
        'd' => KeyCode::KEY_D,
        'e' => KeyCode::KEY_E,
        'f' => KeyCode::KEY_F,
        'g' => KeyCode::KEY_G,
        'h' => KeyCode::KEY_H,
        'i' => KeyCode::KEY_I,
        'j' => KeyCode::KEY_J,
        'k' => KeyCode::KEY_K,
        'l' => KeyCode::KEY_L,
        'm' => KeyCode::KEY_M,
        'n' => KeyCode::KEY_N,
        'o' => KeyCode::KEY_O,
        'p' => KeyCode::KEY_P,
        'q' => KeyCode::KEY_Q,
        'r' => KeyCode::KEY_R,
        's' => KeyCode::KEY_S,
        't' => KeyCode::KEY_T,
        'u' => KeyCode::KEY_U,
        'v' => KeyCode::KEY_V,
        'w' => KeyCode::KEY_W,
        'x' => KeyCode::KEY_X,
        'y' => KeyCode::KEY_Y,
        'z' => KeyCode::KEY_Z,
        _ => return Err(MirilError::Config(format!("unknown key: '{c}'"))),
    };
    Ok(code)
}

/// Map an ASCII digit to its evdev [`KeyCode`] (top-row number keys).
fn digit_key(c: char) -> Result<KeyCode, MirilError> {
    let code = match c {
        '0' => KeyCode::KEY_0,
        '1' => KeyCode::KEY_1,
        '2' => KeyCode::KEY_2,
        '3' => KeyCode::KEY_3,
        '4' => KeyCode::KEY_4,
        '5' => KeyCode::KEY_5,
        '6' => KeyCode::KEY_6,
        '7' => KeyCode::KEY_7,
        '8' => KeyCode::KEY_8,
        '9' => KeyCode::KEY_9,
        _ => return Err(MirilError::Config(format!("unknown key: '{c}'"))),
    };
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_f9_single_key() {
        let spec = parse_spec("F9").unwrap();
        assert_eq!(spec.main, KeyCode::KEY_F9);
        assert!(spec.modifier_groups.is_empty());
    }

    #[test]
    fn parse_super_shift_space() {
        let spec = parse_spec("Super+Shift+Space").unwrap();
        assert_eq!(spec.main, KeyCode::KEY_SPACE);
        assert_eq!(spec.modifier_groups.len(), 2);
    }

    #[test]
    fn parse_ctrl_alt_d() {
        let spec = parse_spec("Ctrl+Alt+D").unwrap();
        assert_eq!(spec.main, KeyCode::KEY_D);
        assert_eq!(spec.modifier_groups.len(), 2);
    }

    #[test]
    fn parse_unknown_key_errors() {
        assert!(parse_spec("Ctrl+foobar").is_err());
    }

    #[test]
    fn parse_modifiers_only_errors() {
        assert!(parse_spec("Ctrl+Shift").is_err());
    }

    #[test]
    fn parse_empty_errors() {
        assert!(parse_spec("").is_err());
    }

    #[test]
    fn parse_multiple_main_keys_errors() {
        assert!(parse_spec("A+B").is_err());
    }

    #[test]
    fn satisfied_single_key() {
        let spec = parse_spec("F9").unwrap();
        let mut pressed = HashSet::new();
        assert!(!spec.is_satisfied(&pressed));
        pressed.insert(KeyCode::KEY_F9);
        assert!(spec.is_satisfied(&pressed));
    }

    #[test]
    fn satisfied_requires_all_modifier_groups() {
        let spec = parse_spec("Super+Shift+Space").unwrap();
        let mut pressed = HashSet::new();
        pressed.insert(KeyCode::KEY_SPACE);
        assert!(!spec.is_satisfied(&pressed));
        pressed.insert(KeyCode::KEY_LEFTMETA);
        assert!(!spec.is_satisfied(&pressed));
        // Right shift satisfies the shift group.
        pressed.insert(KeyCode::KEY_RIGHTSHIFT);
        assert!(spec.is_satisfied(&pressed));
    }
}
