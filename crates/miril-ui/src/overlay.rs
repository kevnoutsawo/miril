//! Display plumbing the `.slint` overlay can't express: which windowing
//! system and renderer a process uses, and the X11 attributes that keep the
//! overlay from taking keyboard focus.
//!
//! On a Wayland session the dictation process runs through XWayland. A
//! Wayland toplevel can't opt out of focus, Alt-Tab or normal stacking on
//! GNOME (no layer-shell), and Slint destroys and recreates it on every
//! hide/show (~50 ms to the first frame). An override-redirect X11 window is
//! unmanaged: Mutter stacks it above normal windows and never focuses it, and
//! hide/show is a cheap unmap/map. Cost: with fractional scaling, XWayland
//! windows are upscaled (soft) unless Mutter's `xwayland-native-scaling` is
//! on. `MIRIL_NATIVE_WAYLAND=1` keeps the process on native Wayland.

use std::cell::Cell;

use miril_core::config::OverlayPosition;
use slint::winit_030::WinitWindowAccessor;
use slint::{ComponentHandle, PhysicalPosition, PlatformError};

thread_local! {
    /// Set while the overlay component is created, so the attributes hook
    /// leaves the settings window and popups alone.
    static CREATING_OVERLAY: Cell<bool> = const { Cell::new(false) };
}

/// Select Slint's backend; call once, before creating any window.
/// `overlay`: prefer X11 (XWayland on a Wayland session) so the overlay can
/// be unmanaged. Returns true when it is: it never takes focus, and only
/// [`place`] positions it. Elsewhere than Linux, Slint's default (false).
pub fn select_backend(overlay: bool) -> Result<bool, PlatformError> {
    #[cfg(target_os = "linux")]
    {
        let wayland = env_set("WAYLAND_DISPLAY");
        let x11 = env_set("DISPLAY") && (!wayland || (overlay && !env_set("MIRIL_NATIVE_WAYLAND")));
        select(x11, wayland).or_else(|e| {
            if !(x11 && wayland) {
                return Err(e);
            }
            tracing::warn!("XWayland unavailable ({e}); using native Wayland");
            select(false, wayland)
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = overlay;
        Ok(false)
    }
}

#[cfg(target_os = "linux")]
fn env_set(key: &str) -> bool {
    std::env::var_os(key).is_some_and(|v| !v.is_empty())
}

#[cfg(target_os = "linux")]
fn select(x11: bool, wayland: bool) -> Result<bool, PlatformError> {
    use slint::winit_030::winit::event_loop::EventLoop;
    use slint::winit_030::winit::platform::x11::{
        EventLoopBuilderExtX11, WindowAttributesExtX11, WindowType,
    };

    let mut selector = slint::BackendSelector::new().with_winit_window_attributes_hook(|attrs| {
        if CREATING_OVERLAY.get() {
            attrs
                .with_override_redirect(true)
                .with_x11_window_type(vec![WindowType::Notification])
        } else {
            attrs
        }
    });
    if x11 && wayland {
        let mut builder = EventLoop::with_user_event();
        builder.with_x11();
        selector = selector.with_winit_event_loop_builder(builder);
    }
    // On X11 glutin falls back from GLX to EGL and Mesa to llvmpipe, so only
    // native Wayland (EGL or nothing) needs the probe. An explicit
    // SLINT_BACKEND (e.g. `winit-femtovg`) overrides it.
    if !x11 && !env_set("SLINT_BACKEND") && !egl_available() {
        tracing::warn!("EGL unavailable: falling back to Slint's software renderer");
        selector = selector.renderer_name("software".into());
    }
    selector.select()?;
    tracing::info!(
        "display: {}",
        if x11 {
            "X11, unmanaged overlay"
        } else {
            "Wayland"
        }
    );
    Ok(x11)
}

/// Does EGL support Wayland? Slint's GL renderer on native Wayland needs it;
/// without it (no libEGL, no vendor, NVIDIA without egl-wayland) the window
/// is never created and nothing reports why. A driver that then fails to
/// initialize isn't caught here, but Mesa falls back to llvmpipe on its own.
#[cfg(target_os = "linux")]
fn egl_available() -> bool {
    use std::ffi::{CStr, c_char, c_void};
    const EGL_EXTENSIONS: i32 = 0x3055;
    let t = std::time::Instant::now();
    // SAFETY: libEGL's initializers are sound to run; eglQueryString with
    // EGL_NO_DISPLAY returns the client extensions or null, and is called
    // with its C signature.
    let ok = unsafe {
        libloading::Library::new("libEGL.so.1").is_ok_and(|lib| {
            let ok = lib
                .get::<unsafe extern "C" fn(*mut c_void, i32) -> *const c_char>(b"eglQueryString\0")
                .is_ok_and(|query| {
                    let ext = query(std::ptr::null_mut(), EGL_EXTENSIONS);
                    !ext.is_null()
                        && CStr::from_ptr(ext)
                            .to_string_lossy()
                            .contains("platform_wayland")
                });
            // Keep it loaded: Slint's renderer opens it again right after,
            // and unloading would make it load the vendor driver twice.
            std::mem::forget(lib);
            ok
        })
    };
    tracing::info!(
        "EGL probe: {ok} in {:.1} ms",
        t.elapsed().as_secs_f64() * 1e3
    );
    ok
}

/// Create the overlay with the unmanaged-window attributes. When `unmanaged`,
/// also have its window and GL context created (unmapped) as the event loop
/// starts, so the first hotkey doesn't pay for them and [`place`] has a
/// window to measure.
pub fn create<T: ComponentHandle>(
    unmanaged: bool,
    new: impl FnOnce() -> Result<T, PlatformError>,
) -> Result<T, PlatformError> {
    CREATING_OVERLAY.set(true);
    let overlay = new();
    CREATING_OVERLAY.set(false);
    let overlay = overlay?;
    if unmanaged {
        // Before the loop runs, show() queues the window for creation and
        // hide() clears the visible flag: created, never mapped.
        overlay.show()?;
        overlay.hide()?;
    }
    Ok(overlay)
}

/// Move the unmanaged overlay to `position` on the primary monitor; with no
/// window manager, nothing else places it. Call before each show (monitors
/// change). No-op until the loop has created the window, shortly after it
/// starts (the app's first show waits for the pipeline to load anyway).
pub fn place(window: &slint::Window, position: OverlayPosition) {
    let Some(Some(monitor)) = window.with_winit_window(|w| {
        // The overlay has no controls: clicks go to whatever is underneath.
        // (Empty X11 input shape; idempotent, so cheap to redo per show.)
        if let Err(e) = w.set_cursor_hittest(false) {
            tracing::debug!("overlay click-through unavailable: {e}");
        }
        w.primary_monitor().or_else(|| w.current_monitor())
    }) else {
        return;
    };
    let (origin, area, size) = (monitor.position(), monitor.size(), window.size());
    let free_w = area.width as i32 - size.width as i32;
    let free_h = area.height as i32 - size.height as i32;
    // Keeps clear of panels and docks, which an unmanaged window would cover.
    let margin = (48.0 * window.scale_factor()) as i32;
    let (x, y) = match position {
        OverlayPosition::TopRight => (free_w - margin / 2, margin),
        // ponytail: CursorFollow uses bottom-center (winit has no global
        // pointer query); add an XQueryPointer if it's ever wanted.
        _ => (free_w / 2, free_h - margin),
    };
    window.set_position(PhysicalPosition::new(origin.x + x, origin.y + y));
}
