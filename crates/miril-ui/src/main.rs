//! Miril — Cross-platform, model-agnostic, offline-first AI voice dictation.
//!
//! Main application entry point. Dispatches to the GUI, setup wizard,
//! or model management commands based on CLI arguments.

slint::include_modules!();

mod settings_ui;

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clap::Parser;
use miril_core::config::OverlayPosition;
use miril_core::{HotkeyEvent, HotkeyManager, MirilConfig};
use miril_ui::cli::first_run;
use miril_ui::cli::{Cli, Commands, ModelsAction};
use miril_ui::pipeline::DictationPipeline;
use miril_ui::tray::{MirilTray, TrayAction};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();

    match cli.command {
        // No subcommand → launch GUI (with first-run check)
        None => {
            init_logging("info");

            if first_run::is_first_run() {
                first_run::print_first_run_message();
                return Ok(());
            }

            launch_gui()
        }

        // `miril setup` / `miril setup --defaults`
        Some(Commands::Setup { defaults }) => {
            if defaults {
                miril_ui::cli::setup::run_setup_defaults()
            } else {
                miril_ui::cli::setup::run_setup_wizard()
            }
        }

        // `miril models <action>`
        Some(Commands::Models { action }) => match action {
            ModelsAction::List => miril_ui::cli::models::cmd_list(),
            ModelsAction::Install { model_id } => miril_ui::cli::models::cmd_install(&model_id),
            ModelsAction::Remove { model_id } => miril_ui::cli::models::cmd_remove(&model_id),
            ModelsAction::Status => miril_ui::cli::models::cmd_status(),
        },

        // `miril doctor`
        Some(Commands::Doctor) => {
            let ok = miril_ui::cli::doctor::run_doctor();
            if !ok {
                std::process::exit(1);
            }
            Ok(())
        }

        // `miril settings` — the settings window standalone, so it is
        // reachable on Wayland too (the tray, the other entry point, is
        // X11-only).
        Some(Commands::Settings) => {
            init_logging("info");
            settings_ui::run_standalone()
        }

        // `miril bench` — per-stage latency vs the ROADMAP perf budget.
        Some(Commands::Bench { wav, runs }) => {
            init_logging("warn");
            miril_ui::cli::bench::run_bench(wav, runs)
        }
    }
}

/// Install the log subscriber: `level` by default, overridable via RUST_LOG.
/// Quiets whisper.cpp's per-transcription chatter and arboard's harmless
/// "no data-control protocol" warning (Slint's winit backend probes the
/// clipboard per window; GNOME lacks the protocol and X11 fallback works),
/// and sctk-adwaita's "unknown button type" warning on every native-Wayland
/// window (it doesn't parse an empty slot in GNOME's button layout).
fn init_logging(level: &str) {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        tracing_subscriber::EnvFilter::new(format!(
            "{level},whisper_rs=warn,arboard=error,sctk_adwaita=error"
        ))
    });
    tracing_subscriber::fmt().with_env_filter(filter).init();
}

/// Launch the Slint GUI with the full dictation pipeline.
///
/// Threading model:
/// - This (main) thread owns the Slint event loop and does UI work only. The
///   overlay window starts hidden and is shown on demand.
/// - A worker thread builds the `DictationPipeline` (which owns a `!Send` cpal
///   stream, so it must be constructed there) and runs the blocking
///   record → transcribe → polish → inject work off the UI thread.
/// - UI updates cross back via `Weak::upgrade_in_event_loop`.
fn launch_gui() -> Result<(), Box<dyn std::error::Error>> {
    tracing::info!("Miril v{} starting", env!("CARGO_PKG_VERSION"));

    let mut config = MirilConfig::load_or_default();

    // Create backends on this thread (they are `Send`); the pipeline itself is
    // built inside the worker because cpal's stream is not `Send`.
    let asr: Box<dyn miril_asr::AsrBackend> = match miril_ui::build_asr_backend(&config) {
        Ok(asr) => asr,
        Err(e) => {
            // A config the user can fix (no API key, model not downloaded):
            // show settings with the reason instead of exiting silently, then
            // retry once. Settings runs as its own process because Slint's
            // backend is chosen once per process (overlay: XWayland,
            // settings: native).
            tracing::error!("{e} — opening settings");
            std::process::Command::new(std::env::current_exe()?)
                .arg("settings")
                .env(settings_ui::STATUS_ENV, format!("Miril can't start: {e}"))
                .status()?;
            config = MirilConfig::load_or_default();
            miril_ui::build_asr_backend(&config)?
        }
    };
    let polish: Box<dyn miril_polish::PolishBackend> = miril_ui::build_polish_backend(&config);

    // Register global hotkey.
    let (_hotkey_manager, hotkey_rx) = HotkeyManager::register(&config.general.hotkey)?;

    // System tray uses GTK/libappindicator on Linux, which requires X11.
    // On Wayland, skip tray entirely to avoid GTK panic spam.
    let is_wayland = std::env::var("XDG_SESSION_TYPE")
        .map(|v| v == "wayland")
        .unwrap_or(false);

    let mut tray = if is_wayland {
        tracing::info!("Wayland session — skipping system tray (no GTK/X11)");
        None
    } else {
        match MirilTray::new() {
            Ok(t) => Some(t),
            Err(e) => {
                tracing::warn!("failed to create system tray: {e}");
                None
            }
        }
    };

    // Create overlay UI (hidden until dictation starts).
    let unmanaged = miril_ui::overlay::select_backend(true)?;
    let overlay = miril_ui::overlay::create(unmanaged, OverlayWindow::new)?;
    overlay.set_card_opacity(config.ui.overlay_opacity.clamp(0.3, 1.0) as f32);
    if unmanaged {
        PLACE_AT.set(Some(config.ui.overlay_position));
    }
    watch_frames(&overlay);
    let overlay_weak = overlay.as_weak();

    // Shared state between the worker and the UI-thread timers.
    let level_slot: Arc<Mutex<Option<Arc<AtomicU32>>>> = Arc::new(Mutex::new(None));
    let generation = Arc::new(AtomicU64::new(0));
    // Set from the tray menu; the worker ignores the hotkey while paused.
    let paused = Arc::new(AtomicBool::new(false));

    // Worker thread: build the pipeline and process dictation events.
    {
        let overlay_weak = overlay_weak.clone();
        let level_slot = level_slot.clone();
        let generation = generation.clone();
        let paused = paused.clone();
        let mut config = config.clone();
        if unmanaged {
            // The overlay never takes focus, so there is none to hand back
            // to the target field before pasting.
            config.inject.focus_delay_ms = 0;
        }
        std::thread::spawn(move || {
            run_worker(
                asr,
                polish,
                config,
                hotkey_rx,
                overlay_weak,
                level_slot,
                generation,
                paused,
            );
        });
    }

    tracing::info!(
        "Miril ready. Press {} to start dictation.",
        config.general.hotkey
    );

    // UI-thread timer: drive the audio-level meter while listening. The raw
    // per-chunk RMS is jumpy, so smooth it with a fast attack and a slower
    // decay — the waveform rises instantly with speech and falls gently.
    let level_timer = slint::Timer::default();
    {
        let overlay_weak = overlay_weak.clone();
        let level_slot = level_slot.clone();
        let mut smoothed: f32 = 0.0;
        level_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(50),
            move || {
                if let Some(overlay) = overlay_weak.upgrade()
                    && overlay.get_state() == PipelineState::Listening
                    && let Some(handle) = level_slot.lock().unwrap().as_ref()
                {
                    let raw = f32::from_bits(handle.load(Ordering::Relaxed));
                    let blend = if raw > smoothed { 0.6 } else { 0.2 };
                    smoothed += (raw - smoothed) * blend;
                    overlay.set_audio_level(smoothed);
                }
            },
        );
    }

    // UI-thread timer: poll the system tray (X11 only; None on Wayland).
    let tray_timer = slint::Timer::default();
    if tray.is_some() {
        // Keeps the settings window alive while it is open (UI thread only).
        let settings_slot: std::rc::Rc<std::cell::RefCell<Option<SettingsWindow>>> =
            std::rc::Rc::new(std::cell::RefCell::new(None));
        tray_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(100),
            move || {
                if let Some(ref mut tray) = tray
                    && let Some(action) = tray.poll_event()
                {
                    match action {
                        TrayAction::Quit => {
                            tracing::info!("quit requested");
                            slint::quit_event_loop().ok();
                        }
                        TrayAction::Settings => {
                            let mut slot = settings_slot.borrow_mut();
                            if let Some(win) = slot.as_ref() {
                                // Already open — bring it back to front.
                                win.show().ok();
                            } else {
                                match settings_ui::create() {
                                    Ok(win) => {
                                        let slot_for_close = settings_slot.clone();
                                        win.on_close_settings(move || {
                                            if let Some(win) = slot_for_close.borrow_mut().take() {
                                                win.hide().ok();
                                            }
                                        });
                                        win.show().ok();
                                        *slot = Some(win);
                                    }
                                    Err(e) => {
                                        tracing::warn!("failed to open settings window: {e}");
                                    }
                                }
                            }
                        }
                        TrayAction::Pause => {
                            paused.store(true, Ordering::Relaxed);
                            tracing::info!("dictation paused from tray");
                        }
                        TrayAction::Resume => {
                            paused.store(false, Ordering::Relaxed);
                            tracing::info!("dictation resumed from tray");
                        }
                    }
                }
            },
        );
    }

    // Run the event loop without any window shown; the overlay is shown on
    // demand and the loop stays alive until quit is requested.
    slint::run_event_loop_until_quit()?;
    tracing::info!("Miril shutting down");
    Ok(())
}

thread_local! {
    /// UI thread: where to put the unmanaged overlay; None when a window
    /// manager or the compositor places it.
    static PLACE_AT: Cell<Option<OverlayPosition>> = const { Cell::new(None) };
    /// UI thread: a hotkey press waiting for the overlay's next frame, and
    /// where to store the hotkey -> first frame time (µs).
    static PENDING_FRAME: Cell<Option<(Instant, Arc<AtomicU64>)>> = const { Cell::new(None) };
}

/// Show the overlay, placing it first when no window manager will (UI thread).
fn show(overlay: &OverlayWindow) {
    if let Some(position) = PLACE_AT.get() {
        miril_ui::overlay::place(overlay.window(), position);
    }
    overlay.show().ok();
}

/// Log the renderer once it is set up, and close the hotkey -> overlay timing
/// at the first frame rendered after a show: that, not show() returning, is
/// when the overlay can appear. The software renderer has no frame hook, so
/// there the timing stays unmeasured ("-") rather than under-reported.
fn watch_frames(overlay: &OverlayWindow) {
    let mut logged = false;
    let hooked = overlay
        .window()
        .set_rendering_notifier(move |state, api| match state {
            slint::RenderingState::RenderingSetup if !logged => {
                logged = true;
                let name = match api {
                    slint::GraphicsAPI::NativeOpenGL { .. } => "OpenGL (FemtoVG)",
                    _ => "non-OpenGL",
                };
                tracing::info!("overlay renderer: {name}");
            }
            slint::RenderingState::AfterRendering => {
                if let Some((pressed, out)) = PENDING_FRAME.take() {
                    let us = pressed.elapsed().as_micros() as u64;
                    out.store(us, Ordering::Relaxed);
                    tracing::debug!("timing: hotkey -> overlay frame {:.1} ms", us as f64 / 1e3);
                }
            }
            _ => {}
        });
    if hooked.is_err() {
        tracing::info!("overlay renderer: software (overlay latency not measured)");
    }
}

/// Worker-thread body: owns the pipeline and reacts to hotkey events.
#[allow(clippy::too_many_arguments)]
fn run_worker(
    asr: Box<dyn miril_asr::AsrBackend>,
    polish: Box<dyn miril_polish::PolishBackend>,
    config: MirilConfig,
    hotkey_rx: std::sync::mpsc::Receiver<HotkeyEvent>,
    overlay_weak: slint::Weak<OverlayWindow>,
    level_slot: Arc<Mutex<Option<Arc<AtomicU32>>>>,
    generation: Arc<AtomicU64>,
    paused: Arc<AtomicBool>,
) {
    // Read before `config` moves into the pipeline.
    let focus_delay = Duration::from_millis(config.inject.focus_delay_ms);
    let sound_on_start = config.ui.sound_on_start;
    let sound_on_complete = config.ui.sound_on_complete;
    // `overlay_position = "none"` disables the overlay entirely (audio cues
    // and logs remain). Other positions are compositor-controlled on Wayland.
    let show_overlay = config.ui.overlay_position != miril_core::config::OverlayPosition::None;

    let mut pipeline = match DictationPipeline::new(asr, polish, config) {
        Ok(pipeline) => pipeline,
        Err(e) => {
            tracing::error!("failed to initialize dictation pipeline: {e}");
            let _ = slint::invoke_from_event_loop(|| {
                let _ = slint::quit_event_loop();
            });
            return;
        }
    };

    // Publish the audio-level handle for the UI meter timer.
    *level_slot.lock().unwrap() = Some(pipeline.audio_level_handle());

    let mut recording = false;
    // Hotkey press -> overlay shown, in µs (u64::MAX = not shown). Written on
    // the UI thread, read here for the per-dictation timing summary.
    let overlay_us = Arc::new(AtomicU64::new(u64::MAX));
    while let Ok(event) = hotkey_rx.recv() {
        match event {
            HotkeyEvent::Pressed => {
                if recording || paused.load(Ordering::Relaxed) {
                    continue;
                }
                // Invalidate any pending hide from a previous dictation.
                generation.fetch_add(1, Ordering::SeqCst);
                if let Err(e) = pipeline.start_recording() {
                    tracing::error!("failed to start recording: {e}");
                    continue;
                }
                recording = true;
                if sound_on_start {
                    miril_audio::feedback::play(miril_audio::feedback::Cue::Start);
                }
                let pressed = Instant::now();
                overlay_us.store(u64::MAX, Ordering::Relaxed);
                let overlay_us = overlay_us.clone();
                let _ = overlay_weak.upgrade_in_event_loop(move |overlay| {
                    overlay.set_audio_level(0.0);
                    overlay.set_state(PipelineState::Listening);
                    if show_overlay {
                        // Timed to the first rendered frame (watch_frames).
                        PENDING_FRAME.set(Some((pressed, overlay_us)));
                        show(&overlay);
                    }
                });
            }
            HotkeyEvent::Released => {
                if !recording {
                    continue;
                }
                recording = false;

                let progress_weak = overlay_weak.clone();
                let result = pipeline.stop_and_transcribe_with(move |stage| {
                    let ui_state = match stage {
                        miril_core::PipelineState::Polishing => PipelineState::Polishing,
                        _ => PipelineState::Transcribing,
                    };
                    let _ = progress_weak.upgrade_in_event_loop(move |overlay| {
                        overlay.set_state(ui_state);
                    });
                });

                match result {
                    Ok(result) => {
                        // Hide the overlay BEFORE injecting: on native Wayland
                        // it holds keyboard focus, and the synthesized Ctrl+V
                        // would land on it (unmanaged X11: no delay needed).
                        let _ = overlay_weak.upgrade_in_event_loop(|overlay| {
                            overlay.set_state(PipelineState::Idle);
                            overlay.hide().ok();
                        });
                        // Let the compositor restore focus to the target field.
                        std::thread::sleep(focus_delay);

                        match pipeline.inject(&result.polished_text) {
                            Ok(()) => {
                                if sound_on_complete {
                                    miril_audio::feedback::play(
                                        miril_audio::feedback::Cue::Complete,
                                    );
                                }
                                tracing::info!(
                                    word_count = result.polished_text.split_whitespace().count(),
                                    "dictation complete"
                                );
                                let mut timings = pipeline.timings().clone();
                                let us = overlay_us.load(Ordering::Relaxed);
                                timings.overlay_ms = (us != u64::MAX).then(|| us as f64 / 1000.0);
                                timings.log_summary();
                            }
                            Err(e) => {
                                tracing::error!("injection failed: {e}");
                                // The overlay is already hidden and focus has
                                // moved on, so re-showing it can't make the
                                // paste any worse — tell the user what happened.
                                show_error_briefly(&overlay_weak, &generation, &e, show_overlay);
                            }
                        }
                    }
                    Err(e) => {
                        tracing::error!("pipeline error: {e}");
                        show_error_briefly(&overlay_weak, &generation, &e, show_overlay);
                    }
                }
            }
        }
    }
}

/// Show the overlay in the error state with a short human-readable message,
/// then hide it after a beat — unless a new dictation has started meanwhile
/// (tracked via `generation`). The hide runs on a UI-thread single-shot timer.
/// No-op when the overlay is disabled (`overlay_position = "none"`).
fn show_error_briefly(
    overlay_weak: &slint::Weak<OverlayWindow>,
    generation: &Arc<AtomicU64>,
    error: &miril_core::MirilError,
    show_overlay: bool,
) {
    if !show_overlay {
        return;
    }
    let message = friendly_error(error);
    let my_gen = generation.load(Ordering::SeqCst);
    let generation = generation.clone();
    let _ = overlay_weak.upgrade_in_event_loop(move |overlay| {
        overlay.set_error_text(message.into());
        overlay.set_state(PipelineState::Error);
        show(&overlay);

        let overlay_weak = overlay.as_weak();
        slint::Timer::single_shot(Duration::from_millis(2200), move || {
            if generation.load(Ordering::SeqCst) == my_gen
                && let Some(overlay) = overlay_weak.upgrade()
                && overlay.get_state() == PipelineState::Error
            {
                overlay.set_state(PipelineState::Idle);
                overlay.hide().ok();
            }
        });
    });
}

/// Map an error to a short line the overlay can show. Full detail stays in the
/// logs; this is the one-glance version.
fn friendly_error(error: &miril_core::MirilError) -> &'static str {
    use miril_core::MirilError;
    match error {
        MirilError::Audio(msg) if msg.contains("no audio") => "No speech detected",
        MirilError::Audio(_) => "Microphone unavailable",
        MirilError::Asr(_) => "Transcription failed — see logs",
        MirilError::InvalidInput(_) => "Invalid audio input — see logs",
        MirilError::RunnerCrashed(_) => "Transcription runner crashed — see logs",
        MirilError::RunnerTimeout(_) => "Transcription timed out — see logs",
        MirilError::Polish(_) => "Polish failed — see logs",
        MirilError::Inject(_) => "Paste failed — text may be on the clipboard",
        MirilError::Model(_) => "Model problem — run: miril doctor",
        MirilError::Config(_) => "Config problem — run: miril doctor",
        MirilError::Io(_) => "I/O error — see logs",
    }
}
