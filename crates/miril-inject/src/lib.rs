//! # miril-inject
//!
//! System text injection into the currently focused text field.
//!
//! Provides a trait-based abstraction with platform-specific implementations
//! for Linux (X11/Wayland), macOS, and Windows.
//!
//! Use [`create_injector`] to auto-detect the platform and return the best
//! available injector.

use miril_core::MirilError;
use std::process::Command;

/// The platform this injector targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    X11,
    Wayland,
    MacOs,
    Windows,
    /// Clipboard-only fallback (all platforms).
    Clipboard,
}

/// Trait that all text injection backends must implement.
pub trait TextInjector: Send + Sync {
    /// Inject the given text into the currently focused text field.
    fn inject(&self, text: &str) -> Result<(), MirilError>;

    /// Which platform this injector targets.
    fn platform(&self) -> Platform;
}

/// Timing knobs for clipboard-based injection. Defaults are verified
/// end-to-end on GNOME Wayland; see `[inject]` in config.toml to tune.
#[derive(Debug, Clone, Copy)]
pub struct InjectTiming {
    /// Wait after setting the clipboard before synthesizing the paste
    /// keystroke, so the focused app observes the new selection.
    pub clipboard_settle: std::time::Duration,
    /// Wait after pasting before restoring the previous clipboard.
    pub restore_delay: std::time::Duration,
}

impl Default for InjectTiming {
    fn default() -> Self {
        Self {
            clipboard_settle: std::time::Duration::from_millis(150),
            restore_delay: std::time::Duration::from_millis(300),
        }
    }
}

// ---------------------------------------------------------------------------
// Linux implementations
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::io::{Read as _, Write as _};
    use std::process::{Command, Stdio};
    use std::sync::Mutex;
    use std::time::Duration;

    use evdev::uinput::VirtualDevice;
    use evdev::{AttributeSet, KeyCode, KeyEvent};
    use wl_clipboard_rs::copy::{MimeType as CopyMime, Options, Source};
    use wl_clipboard_rs::paste::{MimeType as PasteMime, Seat as PasteSeat, get_contents};

    /// Set the system clipboard to `bytes`, using the most compatible mechanism.
    ///
    /// Priority:
    /// 1. Native Wayland data-control via `wl-clipboard-rs` — works on KDE,
    ///    wlroots, and GNOME 48+.
    /// 2. The X11 `CLIPBOARD` selection via `xclip`/`xsel` through XWayland.
    ///    GNOME (Mutter) bridges the XWayland clipboard to native Wayland apps,
    ///    and it does *not* implement the `wlr-data-control`/`ext-data-control`
    ///    protocols that step 1 needs, so this is the working path on GNOME ≤47.
    ///
    /// Both mechanisms keep a background owner alive to serve the selection, so
    /// the text remains available to other applications after this returns.
    pub(super) fn clipboard_set(bytes: &[u8]) -> Result<(), MirilError> {
        let mut last_err = String::new();

        if is_wayland_session() {
            match Options::new().copy(
                Source::Bytes(bytes.to_vec().into_boxed_slice()),
                CopyMime::Text,
            ) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    tracing::debug!("wl-clipboard set failed, trying XWayland: {e}");
                    last_err = format!("wl-clipboard: {e}");
                }
            }
        }

        for (tool, args) in [
            ("xclip", &["-selection", "clipboard"][..]),
            ("xsel", &["--clipboard", "--input"][..]),
        ] {
            if command_exists(tool) {
                match clipboard_spawn_set(tool, args, bytes) {
                    Ok(()) => return Ok(()),
                    Err(e) => last_err = format!("{tool}: {e}"),
                }
            }
        }

        Err(MirilError::Inject(format!(
            "failed to set clipboard — no working backend ({last_err}). \
             On GNOME/Wayland install xclip: sudo apt-get install xclip"
        )))
    }

    /// Read the current system clipboard as bytes, mirroring [`clipboard_set`]'s
    /// backend priority. Returns `None` if nothing could be read.
    fn clipboard_get() -> Option<Vec<u8>> {
        if is_wayland_session()
            && let Ok((mut reader, _mime)) = get_contents(
                wl_clipboard_rs::paste::ClipboardType::Regular,
                PasteSeat::Unspecified,
                PasteMime::Text,
            )
        {
            let mut buf = Vec::new();
            if reader.read_to_end(&mut buf).is_ok() {
                return Some(buf);
            }
        }

        for (tool, args) in [
            ("xclip", &["-selection", "clipboard", "-o"][..]),
            ("xsel", &["--clipboard", "--output"][..]),
        ] {
            if command_exists(tool)
                && let Ok(out) = Command::new(tool).args(args).output()
                && out.status.success()
            {
                return Some(out.stdout);
            }
        }

        None
    }

    /// Pipe `bytes` to a clipboard tool's stdin (e.g. `xclip`, `xsel`).
    fn clipboard_spawn_set(tool: &str, args: &[&str], bytes: &[u8]) -> Result<(), MirilError> {
        let mut child = Command::new(tool)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| MirilError::Inject(format!("failed to spawn {tool}: {e}")))?;

        if let Some(ref mut stdin) = child.stdin {
            stdin
                .write_all(bytes)
                .map_err(|e| MirilError::Inject(format!("failed to write to {tool}: {e}")))?;
        }
        drop(child.stdin.take());

        let status = child
            .wait()
            .map_err(|e| MirilError::Inject(format!("failed to wait for {tool}: {e}")))?;
        if status.success() {
            Ok(())
        } else {
            Err(MirilError::Inject(format!("{tool} exited with {status}")))
        }
    }

    /// A persistent uinput virtual keyboard used to synthesize Ctrl+V.
    ///
    /// Created once (creating a device per paste loses the first keystroke while
    /// the compositor binds the new device). Compositor-agnostic: works on
    /// GNOME/Mutter, KDE, and wlroots where the virtual-keyboard Wayland
    /// protocol (used by `wtype`) is unavailable.
    pub(super) struct UinputPaster {
        device: VirtualDevice,
    }

    impl UinputPaster {
        pub fn new() -> Result<Self, MirilError> {
            let mut keys = AttributeSet::<KeyCode>::new();
            keys.insert(KeyCode::KEY_LEFTCTRL);
            keys.insert(KeyCode::KEY_V);

            let uinput_err = |e: std::io::Error| {
                MirilError::Inject(format!(
                    "cannot open /dev/uinput — run 'miril setup' to install the udev rule ({e})"
                ))
            };

            let device = VirtualDevice::builder()
                .map_err(uinput_err)?
                .name("miril virtual keyboard")
                .with_keys(&keys)
                .map_err(|e| MirilError::Inject(format!("uinput with_keys failed: {e}")))?
                .build()
                .map_err(uinput_err)?;

            // Give the compositor time to bind the new input device before the
            // first paste, otherwise the first keystroke is dropped.
            std::thread::sleep(Duration::from_millis(200));

            Ok(Self { device })
        }

        /// Emit a Ctrl+V press/release sequence.
        pub fn paste(&mut self) -> Result<(), MirilError> {
            let press_ctrl = *KeyEvent::new(KeyCode::KEY_LEFTCTRL, 1);
            let press_v = *KeyEvent::new(KeyCode::KEY_V, 1);
            let release_v = *KeyEvent::new(KeyCode::KEY_V, 0);
            let release_ctrl = *KeyEvent::new(KeyCode::KEY_LEFTCTRL, 0);

            self.device
                .emit(&[press_ctrl, press_v])
                .map_err(|e| MirilError::Inject(format!("uinput emit (press) failed: {e}")))?;
            std::thread::sleep(Duration::from_millis(20));
            self.device
                .emit(&[release_v, release_ctrl])
                .map_err(|e| MirilError::Inject(format!("uinput emit (release) failed: {e}")))?;
            Ok(())
        }
    }

    /// Native Wayland injector: sets the clipboard via `wl-clipboard-rs` and
    /// synthesizes Ctrl+V via a uinput virtual keyboard. Saves and restores the
    /// user's previous clipboard contents (best-effort, text only).
    ///
    /// Note: terminals typically bind paste to Ctrl+Shift+V rather than Ctrl+V,
    /// so injection into a terminal may not work — the same limitation applies
    /// to commercial dictation tools. Ctrl+V is the accepted MVP behavior.
    pub struct WaylandNativeInjector {
        paster: Mutex<UinputPaster>,
        timing: InjectTiming,
        /// (injection counter, the user's clipboard awaiting restore). The
        /// restore runs on a timer thread so `inject` returns as soon as the
        /// paste is sent; a newer injection takes over the pending value.
        restore: std::sync::Arc<Mutex<(u64, Option<Vec<u8>>)>>,
    }

    impl WaylandNativeInjector {
        /// Construct the injector, creating the uinput device up front so
        /// permission failures surface immediately (not on first dictation).
        pub fn new() -> Result<Self, MirilError> {
            Self::with_timing(InjectTiming::default())
        }

        /// Like [`new`](Self::new), with explicit clipboard/paste timing.
        pub fn with_timing(timing: InjectTiming) -> Result<Self, MirilError> {
            Ok(Self {
                paster: Mutex::new(UinputPaster::new()?),
                timing,
                restore: Default::default(),
            })
        }
    }

    impl TextInjector for WaylandNativeInjector {
        fn inject(&self, text: &str) -> Result<(), MirilError> {
            tracing::debug!(
                "WaylandNativeInjector: injecting {} bytes via wl-clipboard + uinput",
                text.len()
            );

            // Serializes injections; the restore lock below is only ever taken
            // after this one, so the two can't deadlock.
            let mut paster = self.paster.lock().unwrap();

            // 1. Save the user's clipboard (best-effort). If the previous
            // dictation's restore hasn't run yet, the clipboard still holds
            // that dictation: the user's value is the pending one.
            let saved = {
                let mut restore = self.restore.lock().unwrap();
                restore.1.take().or_else(clipboard_get)
            };

            // 2. Put our text on the clipboard.
            clipboard_set(text.as_bytes())?;

            // 3. Let the focused application observe the new selection.
            std::thread::sleep(self.timing.clipboard_settle);

            // 4. Synthesize the paste keystroke.
            paster.paste()?;

            // 5. Restore the previous clipboard once the paste has completed,
            // off this thread, so the caller's timing ends at the paste.
            // ponytail: if Miril exits during the delay the restore is lost.
            let id = {
                let mut restore = self.restore.lock().unwrap();
                restore.0 += 1;
                restore.1 = saved.filter(|prev| !prev.is_empty());
                restore.0
            };
            let (restore, delay) = (self.restore.clone(), self.timing.restore_delay);
            std::thread::spawn(move || {
                std::thread::sleep(delay);
                let mut restore = restore.lock().unwrap();
                // A newer injection owns the pending value now.
                if restore.0 == id
                    && let Some(prev) = restore.1.take()
                    && let Err(e) = clipboard_set(&prev)
                {
                    tracing::warn!("failed to restore previous clipboard: {e}");
                }
            });

            tracing::debug!(
                "WaylandNativeInjector: pasted (settle {} ms + 20 ms keystroke); restore in {} ms",
                self.timing.clipboard_settle.as_millis(),
                delay.as_millis()
            );
            Ok(())
        }

        fn platform(&self) -> Platform {
            Platform::Wayland
        }
    }

    /// Injects text on X11 via `xdotool type --clearmodifiers`.
    ///
    /// Text is piped via stdin to avoid shell escaping issues with special
    /// characters.
    pub struct X11Injector;

    impl Default for X11Injector {
        fn default() -> Self {
            Self::new()
        }
    }

    impl X11Injector {
        pub fn new() -> Self {
            Self
        }
    }

    impl TextInjector for X11Injector {
        fn inject(&self, text: &str) -> Result<(), MirilError> {
            tracing::debug!("X11Injector: injecting {} bytes via xdotool", text.len());

            // Use xdotool with stdin piping to handle special characters safely.
            // `xdotool type --clearmodifiers --delay 0 --file -` reads from stdin.
            let mut child = Command::new("xdotool")
                .args(["type", "--clearmodifiers", "--delay", "0", "--file", "-"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| MirilError::Inject(format!("failed to spawn xdotool: {e}")))?;

            if let Some(ref mut stdin) = child.stdin {
                stdin.write_all(text.as_bytes()).map_err(|e| {
                    MirilError::Inject(format!("failed to write to xdotool stdin: {e}"))
                })?;
            }
            // Close stdin so xdotool processes the input.
            drop(child.stdin.take());

            let output = child
                .wait_with_output()
                .map_err(|e| MirilError::Inject(format!("failed to wait for xdotool: {e}")))?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(MirilError::Inject(format!(
                    "xdotool exited with {}: {}",
                    output.status,
                    stderr.trim()
                )));
            }

            tracing::debug!("X11Injector: injection complete");
            Ok(())
        }

        fn platform(&self) -> Platform {
            Platform::X11
        }
    }

    #[cfg(test)]
    mod clipboard_tests {
        use super::*;

        /// A clipboard backend must be reachable to run these (a Wayland/X11
        /// session with a working clipboard). Skip cleanly otherwise.
        fn clipboard_available() -> bool {
            clipboard_set(b"__miril_probe__").is_ok()
        }

        /// Verifies the save → set → restore sequence used by
        /// `WaylandNativeInjector::inject` (the paste keystroke aside). Mutates
        /// the real clipboard, so it is `#[ignore]`d in normal runs; run with
        /// `cargo test -p miril-inject -- --ignored clipboard`.
        #[test]
        #[ignore = "touches the real system clipboard"]
        fn save_set_restore_roundtrip() {
            if !clipboard_available() {
                eprintln!("no clipboard backend; skipping");
                return;
            }

            // Seed a known "previous" clipboard value.
            clipboard_set(b"ORIGINAL_CLIP").expect("seed clipboard");

            // 1. Save it (what inject() does first).
            let saved = clipboard_get().expect("read clipboard");
            assert_eq!(saved, b"ORIGINAL_CLIP");

            // 2. Replace with dictation text.
            clipboard_set(b"dictated text").expect("set new clipboard");
            assert_eq!(clipboard_get().as_deref(), Some(&b"dictated text"[..]));

            // 3. Restore the saved value (what inject() does last).
            clipboard_set(&saved).expect("restore clipboard");
            assert_eq!(clipboard_get().as_deref(), Some(&b"ORIGINAL_CLIP"[..]));
        }
    }
}

// ---------------------------------------------------------------------------
// macOS implementation
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    /// Injects text on macOS via `osascript`.
    ///
    /// Copies text to the system clipboard using `pbcopy`, then simulates
    /// Cmd+V via AppleScript.
    pub struct MacInjector;

    impl MacInjector {
        pub fn new() -> Self {
            Self
        }
    }

    impl TextInjector for MacInjector {
        fn inject(&self, text: &str) -> Result<(), MirilError> {
            tracing::debug!(
                "MacInjector: injecting {} bytes via pbcopy + osascript",
                text.len()
            );

            // Step 1: Copy text to clipboard via pbcopy.
            let mut pbcopy = Command::new("pbcopy")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| MirilError::Inject(format!("failed to spawn pbcopy: {e}")))?;

            if let Some(ref mut stdin) = pbcopy.stdin {
                stdin.write_all(text.as_bytes()).map_err(|e| {
                    MirilError::Inject(format!("failed to write to pbcopy stdin: {e}"))
                })?;
            }
            drop(pbcopy.stdin.take());

            let pb_output = pbcopy
                .wait_with_output()
                .map_err(|e| MirilError::Inject(format!("failed to wait for pbcopy: {e}")))?;

            if !pb_output.status.success() {
                let stderr = String::from_utf8_lossy(&pb_output.stderr);
                return Err(MirilError::Inject(format!(
                    "pbcopy exited with {}: {}",
                    pb_output.status,
                    stderr.trim()
                )));
            }

            // Step 2: Simulate Cmd+V via osascript.
            let script = r#"tell application "System Events" to keystroke "v" using command down"#;
            let osa_output = Command::new("osascript")
                .args(["-e", script])
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output()
                .map_err(|e| MirilError::Inject(format!("failed to run osascript: {e}")))?;

            if !osa_output.status.success() {
                let stderr = String::from_utf8_lossy(&osa_output.stderr);
                return Err(MirilError::Inject(format!(
                    "osascript exited with {}: {}",
                    osa_output.status,
                    stderr.trim()
                )));
            }

            tracing::debug!("MacInjector: injection complete");
            Ok(())
        }

        fn platform(&self) -> Platform {
            Platform::MacOs
        }
    }
}

// ---------------------------------------------------------------------------
// Windows implementation (stub)
// ---------------------------------------------------------------------------

#[cfg(target_os = "windows")]
mod windows {
    use super::*;
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    /// Injects text on Windows via clipboard + simulated Ctrl+V.
    ///
    /// Uses PowerShell to set the clipboard and then SendKeys to paste.
    pub struct WinInjector;

    impl WinInjector {
        pub fn new() -> Self {
            Self
        }
    }

    impl TextInjector for WinInjector {
        fn inject(&self, text: &str) -> Result<(), MirilError> {
            tracing::debug!("WinInjector: injecting {} bytes via PowerShell", text.len());

            // Step 1: Copy text to clipboard via PowerShell.
            let escaped = text.replace('\'', "''");
            let ps_script = format!("Set-Clipboard -Value '{escaped}'");

            let clip_output = Command::new("powershell")
                .args(["-NoProfile", "-Command", &ps_script])
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output()
                .map_err(|e| MirilError::Inject(format!("failed to run powershell: {e}")))?;

            if !clip_output.status.success() {
                let stderr = String::from_utf8_lossy(&clip_output.stderr);
                return Err(MirilError::Inject(format!(
                    "powershell clipboard failed: {}",
                    stderr.trim()
                )));
            }

            // Step 2: Simulate Ctrl+V via PowerShell SendKeys.
            let paste_script = r#"
                Add-Type -AssemblyName System.Windows.Forms
                Start-Sleep -Milliseconds 50
                [System.Windows.Forms.SendKeys]::SendWait('^v')
            "#;

            let paste_output = Command::new("powershell")
                .args(["-NoProfile", "-Command", paste_script])
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output()
                .map_err(|e| MirilError::Inject(format!("failed to run paste command: {e}")))?;

            if !paste_output.status.success() {
                let stderr = String::from_utf8_lossy(&paste_output.stderr);
                return Err(MirilError::Inject(format!(
                    "paste simulation failed: {}",
                    stderr.trim()
                )));
            }

            tracing::debug!("WinInjector: injection complete");
            Ok(())
        }

        fn platform(&self) -> Platform {
            Platform::Windows
        }
    }
}

// ---------------------------------------------------------------------------
// Clipboard-only fallback (cross-platform)
// ---------------------------------------------------------------------------

/// Clipboard-only fallback: copies text to clipboard and sends a desktop
/// notification telling the user to paste manually.
pub struct ClipboardInjector;

impl Default for ClipboardInjector {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardInjector {
    pub fn new() -> Self {
        Self
    }

    /// Copy `text` to the system clipboard using the best available mechanism.
    fn copy_to_clipboard(&self, text: &str) -> Result<(), MirilError> {
        // On Linux, route through the shared layered setter (native Wayland
        // data-control, then X11 CLIPBOARD via XWayland).
        #[cfg(target_os = "linux")]
        {
            linux::clipboard_set(text.as_bytes())
        }

        // macOS / Windows: pipe to the platform clipboard tool.
        #[cfg(not(target_os = "linux"))]
        {
            use std::io::Write as _;
            use std::process::Stdio;

            let tool = Self::detect_clipboard_tool()?;
            tracing::debug!("ClipboardInjector: using clipboard tool: {}", tool);

            let mut child = Command::new(&tool)
                .args(Self::clipboard_args(&tool))
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| MirilError::Inject(format!("failed to spawn {tool}: {e}")))?;

            if let Some(ref mut stdin) = child.stdin {
                stdin.write_all(text.as_bytes()).map_err(|e| {
                    MirilError::Inject(format!("failed to write to {tool} stdin: {e}"))
                })?;
            }
            drop(child.stdin.take());

            let output = child
                .wait_with_output()
                .map_err(|e| MirilError::Inject(format!("failed to wait for {tool}: {e}")))?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(MirilError::Inject(format!(
                    "{tool} exited with {}: {}",
                    output.status,
                    stderr.trim()
                )));
            }

            Ok(())
        }
    }

    /// Detect the best clipboard tool for the current environment (macOS /
    /// Windows only; Linux uses [`linux::clipboard_set`]).
    #[cfg(not(target_os = "linux"))]
    fn detect_clipboard_tool() -> Result<String, MirilError> {
        #[cfg(target_os = "macos")]
        {
            return Ok("pbcopy".to_string());
        }

        #[cfg(target_os = "windows")]
        {
            return Ok("clip".to_string());
        }

        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            Err(MirilError::Inject(
                "clipboard not supported on this platform".to_string(),
            ))
        }
    }

    /// Return extra CLI arguments for the given clipboard tool.
    ///
    /// Only used on macOS / Windows; Linux clipboard handling lives in
    /// [`linux::clipboard_set`]. Kept compiled for unit tests on all platforms.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    fn clipboard_args(tool: &str) -> Vec<&'static str> {
        match tool {
            "xclip" => vec!["-selection", "clipboard"],
            "xsel" => vec!["--clipboard", "--input"],
            // wl-copy, pbcopy, clip take input on stdin with no extra args.
            _ => vec![],
        }
    }

    /// Send a desktop notification informing the user the text was copied.
    fn send_notification() {
        #[cfg(target_os = "linux")]
        {
            if command_exists("notify-send") {
                let _ = Command::new("notify-send")
                    .args(["Miril", "Text copied to clipboard — press Ctrl+V to paste"])
                    .spawn();
            }
        }

        #[cfg(target_os = "macos")]
        {
            let _ = Command::new("osascript")
                .args([
                    "-e",
                    r#"display notification "Text copied to clipboard" with title "Miril""#,
                ])
                .spawn();
        }

        // On Windows / other platforms, no notification for now.
    }
}

impl TextInjector for ClipboardInjector {
    fn inject(&self, text: &str) -> Result<(), MirilError> {
        tracing::debug!(
            "ClipboardInjector: copying {} bytes to clipboard",
            text.len()
        );

        self.copy_to_clipboard(text)?;
        Self::send_notification();

        tracing::info!("ClipboardInjector: text copied to clipboard");
        Ok(())
    }

    fn platform(&self) -> Platform {
        Platform::Clipboard
    }
}

// ---------------------------------------------------------------------------
// Platform detection helpers
// ---------------------------------------------------------------------------

/// Check whether the current session is Wayland.
#[cfg(target_os = "linux")]
fn is_wayland_session() -> bool {
    matches!(std::env::var("XDG_SESSION_TYPE").as_deref(), Ok("wayland"))
}

/// Check if a command exists on `$PATH`.
///
/// Results are cached for the process lifetime: this runs on every injection
/// (i.e. every dictation), and tool availability doesn't change mid-session.
#[cfg(target_os = "linux")]
fn command_exists(name: &str) -> bool {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    static CACHE: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(&known) = cache.lock().unwrap().get(name) {
        return known;
    }

    let exists = Command::new("which")
        .arg(name)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    cache.lock().unwrap().insert(name.to_string(), exists);
    exists
}

// ---------------------------------------------------------------------------
// Detect session type (used by the factory and tests)
// ---------------------------------------------------------------------------

/// Detected session type for the current runtime environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectedSession {
    Wayland,
    X11,
    Unknown,
}

/// Detect the current session type from environment variables.
///
/// Logic:
/// 1. If `$XDG_SESSION_TYPE` == "wayland" → [`DetectedSession::Wayland`]
/// 2. If `$XDG_SESSION_TYPE` == "x11" → [`DetectedSession::X11`]
/// 3. If `$DISPLAY` is set and non-empty → [`DetectedSession::X11`]
/// 4. Otherwise → [`DetectedSession::Unknown`]
pub fn detect_session() -> DetectedSession {
    match std::env::var("XDG_SESSION_TYPE").as_deref() {
        Ok("wayland") => DetectedSession::Wayland,
        Ok("x11") => DetectedSession::X11,
        _ => {
            if std::env::var("DISPLAY").is_ok_and(|v| !v.is_empty()) {
                DetectedSession::X11
            } else {
                DetectedSession::Unknown
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Factory function
// ---------------------------------------------------------------------------

/// Auto-detect the current platform and return the best available
/// [`TextInjector`] implementation, with default timing.
///
/// Selection logic (Linux):
/// 1. Wayland session detected → [`WaylandInjector`]
/// 2. X11 session detected → [`X11Injector`]
/// 3. Otherwise → [`ClipboardInjector`] fallback
///
/// On macOS the [`MacInjector`] is always returned.
/// On Windows the [`WinInjector`] is always returned.
pub fn create_injector() -> Box<dyn TextInjector> {
    create_injector_with_timing(InjectTiming::default())
}

/// Like [`create_injector`], with explicit clipboard/paste timing (used by
/// backends that synthesize a paste keystroke; ignored by the others).
pub fn create_injector_with_timing(timing: InjectTiming) -> Box<dyn TextInjector> {
    // Silence unused-variable warnings on platforms whose injectors don't
    // take timing (macOS, Windows).
    let _ = &timing;

    #[cfg(target_os = "linux")]
    {
        match detect_session() {
            DetectedSession::Wayland => match WaylandNativeInjector::with_timing(timing) {
                Ok(injector) => {
                    tracing::info!(
                        "auto-detected Wayland session, using WaylandNativeInjector (wl-clipboard + uinput)"
                    );
                    Box::new(injector)
                }
                Err(e) => {
                    tracing::warn!(
                        "WaylandNativeInjector unavailable ({e}); falling back to ClipboardInjector"
                    );
                    Box::new(ClipboardInjector::new())
                }
            },
            DetectedSession::X11 => {
                if command_exists("xdotool") {
                    tracing::info!("auto-detected X11 session, using X11Injector");
                    Box::new(X11Injector::new())
                } else {
                    tracing::warn!("xdotool not found; falling back to ClipboardInjector");
                    Box::new(ClipboardInjector::new())
                }
            }
            DetectedSession::Unknown => {
                tracing::info!("could not detect session type, falling back to ClipboardInjector");
                Box::new(ClipboardInjector::new())
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        tracing::info!("macOS detected, using MacInjector");
        return Box::new(MacInjector::new());
    }

    #[cfg(target_os = "windows")]
    {
        tracing::info!("Windows detected, using WinInjector");
        return Box::new(WinInjector::new());
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        tracing::warn!("unsupported platform, using ClipboardInjector fallback");
        Box::new(ClipboardInjector::new())
    }
}

// ---------------------------------------------------------------------------
// Re-exports
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
pub use linux::{WaylandNativeInjector, X11Injector};
#[cfg(target_os = "macos")]
pub use macos::MacInjector;
#[cfg(target_os = "windows")]
pub use windows::WinInjector;

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // -- Platform detection tests ------------------------------------------

    /// Process-wide lock serializing env-var mutation across the detection
    /// tests, which otherwise race (they mutate global process env while sibling
    /// tests read it) when run on multiple threads.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Helper: run a closure with specific env vars set, then restore them.
    fn with_env<F, R>(vars: &[(&str, Option<&str>)], f: F) -> R
    where
        F: FnOnce() -> R,
    {
        // Serialize all env mutation; recover the lock if a prior test panicked.
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        // Save originals.
        let saved: Vec<(&str, Option<String>)> = vars
            .iter()
            .map(|(k, _)| (*k, std::env::var(k).ok()))
            .collect();

        // Set / unset. Env mutation is serialized by ENV_LOCK above.
        for (k, v) in vars {
            match v {
                Some(val) => unsafe { std::env::set_var(k, val) },
                None => unsafe { std::env::remove_var(k) },
            }
        }

        let result = f();

        // Restore.
        for (k, orig) in saved {
            match orig {
                Some(val) => unsafe { std::env::set_var(k, val) },
                None => unsafe { std::env::remove_var(k) },
            }
        }

        result
    }

    #[test]
    fn detect_wayland_from_xdg_session_type() {
        let session = with_env(
            &[("XDG_SESSION_TYPE", Some("wayland")), ("DISPLAY", None)],
            detect_session,
        );
        assert_eq!(session, DetectedSession::Wayland);
    }

    #[test]
    fn detect_x11_from_xdg_session_type() {
        let session = with_env(
            &[("XDG_SESSION_TYPE", Some("x11")), ("DISPLAY", None)],
            detect_session,
        );
        assert_eq!(session, DetectedSession::X11);
    }

    #[test]
    fn detect_x11_from_display_fallback() {
        let session = with_env(
            &[("XDG_SESSION_TYPE", None), ("DISPLAY", Some(":0"))],
            detect_session,
        );
        assert_eq!(session, DetectedSession::X11);
    }

    #[test]
    fn detect_unknown_when_no_env() {
        let session = with_env(
            &[("XDG_SESSION_TYPE", None), ("DISPLAY", None)],
            detect_session,
        );
        assert_eq!(session, DetectedSession::Unknown);
    }

    #[test]
    fn detect_unknown_when_display_empty() {
        let session = with_env(
            &[("XDG_SESSION_TYPE", None), ("DISPLAY", Some(""))],
            detect_session,
        );
        assert_eq!(session, DetectedSession::Unknown);
    }

    #[test]
    fn wayland_takes_precedence_over_display() {
        // Even if DISPLAY is set, XDG_SESSION_TYPE=wayland should win.
        let session = with_env(
            &[
                ("XDG_SESSION_TYPE", Some("wayland")),
                ("DISPLAY", Some(":0")),
            ],
            detect_session,
        );
        assert_eq!(session, DetectedSession::Wayland);
    }

    // -- Trait object tests ------------------------------------------------

    #[test]
    fn clipboard_injector_platform() {
        let injector = ClipboardInjector::new();
        assert_eq!(injector.platform(), Platform::Clipboard);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn x11_injector_platform() {
        let injector = X11Injector::new();
        assert_eq!(injector.platform(), Platform::X11);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wayland_native_injector_platform_if_available() {
        // Construction opens /dev/uinput, which may be unavailable in CI. Only
        // assert the platform tag when a device could actually be created.
        if let Ok(injector) = WaylandNativeInjector::new() {
            assert_eq!(injector.platform(), Platform::Wayland);
        }
    }

    #[test]
    fn create_injector_returns_trait_object() {
        // Just verify it doesn't panic; the actual platform varies per CI.
        let injector = create_injector();
        let _p = injector.platform();
    }

    // -- ClipboardInjector helper tests ------------------------------------

    #[test]
    fn clipboard_args_xclip() {
        let args = ClipboardInjector::clipboard_args("xclip");
        assert_eq!(args, vec!["-selection", "clipboard"]);
    }

    #[test]
    fn clipboard_args_xsel() {
        let args = ClipboardInjector::clipboard_args("xsel");
        assert_eq!(args, vec!["--clipboard", "--input"]);
    }

    #[test]
    fn clipboard_args_wl_copy() {
        let args = ClipboardInjector::clipboard_args("wl-copy");
        assert!(args.is_empty());
    }

    #[test]
    fn clipboard_args_pbcopy() {
        let args = ClipboardInjector::clipboard_args("pbcopy");
        assert!(args.is_empty());
    }
}
