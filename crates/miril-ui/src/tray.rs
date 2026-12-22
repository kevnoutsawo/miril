//! System tray icon and context menu.

use tray_icon::menu::{Menu, MenuEvent, MenuItem};
use tray_icon::{TrayIcon, TrayIconBuilder};

/// Menu item identifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    Settings,
    Pause,
    Resume,
    Quit,
}

/// The Miril system tray icon.
pub struct MirilTray {
    _icon: TrayIcon,
    settings_id: tray_icon::menu::MenuId,
    pause_item: MenuItem,
    quit_id: tray_icon::menu::MenuId,
    paused: bool,
}

impl MirilTray {
    /// Create and show the system tray icon.
    pub fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let menu = Menu::new();

        let settings_item = MenuItem::new("Settings", true, None);
        let pause_item = MenuItem::new("Pause dictation", true, None);
        let quit_item = MenuItem::new("Quit", true, None);

        let settings_id = settings_item.id().clone();
        let quit_id = quit_item.id().clone();

        menu.append(&settings_item)?;
        menu.append(&pause_item)?;
        menu.append(&quit_item)?;

        let icon = create_default_icon();

        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("Miril — Voice Dictation")
            .with_icon(icon)
            .build()?;

        Ok(Self {
            _icon: tray,
            settings_id,
            pause_item,
            quit_id,
            paused: false,
        })
    }

    /// Poll for tray menu events and return the action if any.
    pub fn poll_event(&mut self) -> Option<TrayAction> {
        if let Ok(event) = MenuEvent::receiver().try_recv() {
            if *event.id() == self.settings_id {
                return Some(TrayAction::Settings);
            }
            if *event.id() == self.pause_item.id() {
                self.paused = !self.paused;
                self.pause_item.set_text(if self.paused {
                    "Resume dictation"
                } else {
                    "Pause dictation"
                });
                return if self.paused {
                    Some(TrayAction::Pause)
                } else {
                    Some(TrayAction::Resume)
                };
            }
            if *event.id() == self.quit_id {
                return Some(TrayAction::Quit);
            }
        }
        None
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }
}

/// Render the tray icon: an anti-aliased microphone glyph, 32×32 RGBA.
fn create_default_icon() -> tray_icon::Icon {
    const SIZE: u32 = 32;
    // Miril green, matching the overlay's listening accent (#4ade80).
    const R: u8 = 74;
    const G: u8 = 222;
    const B: u8 = 128;

    // Distance from point (px, py) to the segment (ax, ay)–(bx, by).
    fn seg_dist(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
        let (vx, vy) = (bx - ax, by - ay);
        let (wx, wy) = (px - ax, py - ay);
        let t = ((wx * vx + wy * vy) / (vx * vx + vy * vy)).clamp(0.0, 1.0);
        let (dx, dy) = (px - (ax + t * vx), py - (ay + t * vy));
        (dx * dx + dy * dy).sqrt()
    }

    let mut rgba = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    for y in 0..SIZE {
        for x in 0..SIZE {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);

            // Mic body: a vertical capsule (segment with thick radius).
            let body = seg_dist(px, py, 16.0, 8.5, 16.0, 14.5) - 4.5;
            // Cradle: lower half of a ring around the body.
            let ring = {
                let (dx, dy) = (px - 16.0, py - 14.5);
                let d = (dx * dx + dy * dy).sqrt();
                if dy >= 0.0 {
                    (d - 7.5).abs() - 1.5
                } else {
                    f32::MAX
                }
            };
            // Stem and base, both thick segments.
            let stem = seg_dist(px, py, 16.0, 22.0, 16.0, 25.5) - 1.5;
            let base = seg_dist(px, py, 11.5, 26.5, 20.5, 26.5) - 1.5;

            let d = body.min(ring).min(stem).min(base);
            // 1px smoothstep edge for anti-aliasing.
            let alpha = (0.5 - d).clamp(0.0, 1.0);
            rgba.extend_from_slice(&[R, G, B, (alpha * 255.0) as u8]);
        }
    }
    tray_icon::Icon::from_rgba(rgba, SIZE, SIZE).expect("valid icon data")
}
