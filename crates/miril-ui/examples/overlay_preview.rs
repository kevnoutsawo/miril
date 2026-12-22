//! Visual preview of the overlay: cycles through every pipeline state with a
//! synthesized audio level, so animations can be checked without dictating.
//!
//! Run: `cargo run -p miril-ui --example overlay_preview`
//!
//! `-- show` instead times the hotkey path: 21 times, stamp, set Listening,
//! `show()`, and stop the clock at the first rendered frame; hide 300 ms
//! later. The first sample is the cold one. Use a release build for numbers.
//!
//! Same display setup as the app (`miril_ui::overlay`), so
//! `MIRIL_NATIVE_WAYLAND=1` and `SLINT_BACKEND` apply here too.

slint::include_modules!();

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use miril_ui::overlay;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(
            "info,arboard=error,sctk_adwaita=error",
        ))
        .with_writer(std::io::stderr)
        .init();
    let unmanaged = overlay::select_backend(true)?;
    let overlay = overlay::create(unmanaged, OverlayWindow::new)?;
    let show = move |o: &OverlayWindow| {
        if unmanaged {
            overlay::place(o.window(), Default::default());
        }
        o.show()
    };

    // Synthesized mic level: a slow envelope with a fast flutter, roughly the
    // shape of real speech RMS.
    let level_timer = slint::Timer::default();
    {
        let weak = overlay.as_weak();
        let mut t: f32 = 0.0;
        level_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(50),
            move || {
                t += 0.05;
                if let Some(overlay) = weak.upgrade() {
                    let envelope = 0.5 + 0.5 * (t * 0.9).sin();
                    let flutter = 0.7 + 0.3 * (t * 7.3).sin();
                    overlay.set_audio_level(0.12 * envelope * flutter);
                }
            },
        );
    }

    if std::env::args().nth(1).as_deref() == Some("show") {
        return time_show(&overlay, show);
    }

    // Unmanaged: show once the loop has created the window, so it can be placed.
    let weak = overlay.as_weak();
    slint::spawn_local(async move {
        use slint::winit_030::WinitWindowAccessor;
        let Some(o) = weak.upgrade() else { return };
        if unmanaged {
            let _ = o.window().winit_window().await;
        }
        show(&o).ok();
    })?;

    // Walk through the states on a schedule, then quit.
    let schedule: Vec<(u64, PipelineState, &str)> = vec![
        (0, PipelineState::Listening, ""),
        (4000, PipelineState::Transcribing, ""),
        (6500, PipelineState::Polishing, ""),
        (9000, PipelineState::Error, "No speech detected"),
        (12000, PipelineState::Idle, ""),
    ];

    let mut timers = Vec::new();
    for (ms, state, detail) in schedule {
        let weak = overlay.as_weak();
        let timer = slint::Timer::default();
        timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(ms),
            move || {
                if let Some(overlay) = weak.upgrade() {
                    overlay.set_error_text(detail.into());
                    overlay.set_state(state);
                    if state == PipelineState::Idle {
                        slint::Timer::single_shot(Duration::from_millis(400), || {
                            slint::quit_event_loop().ok();
                        });
                    }
                }
            },
        );
        timers.push(timer);
    }

    slint::run_event_loop_until_quit()?;
    Ok(())
}

fn time_show(
    overlay: &OverlayWindow,
    show: impl Fn(&OverlayWindow) -> Result<(), slint::PlatformError> + 'static,
) -> Result<(), Box<dyn std::error::Error>> {
    let pending: Rc<Cell<Option<Instant>>> = Rc::default();
    let samples: Rc<RefCell<Vec<f64>>> = Rc::default();
    {
        let (pending, samples) = (pending.clone(), samples.clone());
        overlay
            .window()
            .set_rendering_notifier(move |state, _| {
                if let (slint::RenderingState::AfterRendering, Some(t0)) = (state, pending.get()) {
                    pending.set(None);
                    samples.borrow_mut().push(t0.elapsed().as_secs_f64() * 1e3);
                }
            })
            .map_err(|e| format!("no first-frame timing with this renderer: {e:?}"))?;
    }

    let weak = overlay.as_weak();
    let shows = Cell::new(0);
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(500),
        move || {
            let Some(o) = weak.upgrade() else { return };
            if shows.replace(shows.get() + 1) == 21 {
                report(&samples.borrow());
                slint::quit_event_loop().ok();
                return;
            }
            pending.set(Some(Instant::now()));
            o.set_state(PipelineState::Listening);
            show(&o).ok();
            let weak = o.as_weak();
            slint::Timer::single_shot(Duration::from_millis(300), move || {
                if let Some(o) = weak.upgrade() {
                    o.set_state(PipelineState::Idle);
                    o.hide().ok();
                }
            });
        },
    );
    slint::run_event_loop_until_quit()?;
    Ok(())
}

fn report(samples: &[f64]) {
    let Some((cold, warm)) = samples.split_first().filter(|(_, w)| !w.is_empty()) else {
        println!(
            "show -> first frame: no frames rendered ({} samples)",
            samples.len()
        );
        return;
    };
    let mut w = warm.to_vec();
    w.sort_by(f64::total_cmp);
    let pct = |p: f64| w[((w.len() - 1) as f64 * p).round() as usize];
    println!(
        "show -> first frame: cold {cold:.1} ms; warm n={} median {:.1} p90 {:.1} max {:.1} ms",
        w.len(),
        pct(0.5),
        pct(0.9),
        w[w.len() - 1]
    );
}
