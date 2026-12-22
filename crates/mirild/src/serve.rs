//! Daemon startup: profiles, providers, listeners, graceful shutdown.

use std::future::IntoFuture;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use miril_asr::AsrTranscriber;
use miril_core::MirilConfig;
use miril_core::capability::{Chat, CostHint, RoutePolicy, Transcribe};
use miril_models::{
    DownloadManager, HardwareProfile, HardwareProfiler, ModelInfo, ModelKind, ModelRegistry,
    ModelRuntime,
};
use miril_polish::{PolishBackendKind, PolishChat, PolishContext};
use tokio::net::TcpListener;
use tokio::sync::watch;

use crate::runner::{RunnerSpawnOptions, RunnerTranscriber};
use crate::scheduler::{Loader, Priority, Scheduler, parse_keep_alive};
use crate::security::Security;
use crate::{AppState, POLISH_MODEL, Profile, router};

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Loads local transcription models, dispatching on the manifest `runtime`
/// field (`transcribe.cpp` via `miril-runner-transcribe` subprocess for both
/// Parakeet GGUF and Whisper `.bin` models; other runtimes fail explicitly).
pub fn model_loader(language: Option<String>, runner_opts: RunnerSpawnOptions) -> Loader {
    Arc::new(move |info: &ModelInfo, path: &Path| match info.runtime {
        ModelRuntime::TranscribeCpp => {
            // The scheduler runs `Loader` on Tokio's blocking pool, so we drive
            // the async runner spawn + handshake on the current runtime handle
            // without changing the synchronous `Loader` trait shape.
            let runner = tokio::runtime::Handle::current().block_on(RunnerTranscriber::spawn(
                info,
                path,
                language.clone(),
                &runner_opts,
            ))?;
            Ok(Arc::new(runner) as Arc<dyn Transcribe>)
        }
        ModelRuntime::WhisperCpp => Err(miril_core::MirilError::Model(format!(
            "'{}' declares legacy runtime {} (not supported by mirild; use transcribe.cpp)",
            info.reference, info.runtime
        ))),
        ModelRuntime::LlamaCpp => Err(miril_core::MirilError::Model(format!(
            "'{}' uses runtime {} (not built yet)",
            info.reference, info.runtime
        ))),
    })
}

/// Build [`RunnerSpawnOptions`] from `[daemon]` config and detected hardware.
pub fn runner_spawn_options(
    config: &MirilConfig,
    hw: &HardwareProfile,
) -> Result<RunnerSpawnOptions, String> {
    let dc = &config.daemon;
    // ponytail: hybrid CPUs (e.g. 2 P-cores + 8 E-cores) may do better with
    // fewer threads; the T1 thread-sweep benchmark decides whether this auto
    // rule should change.
    let auto_threads = if hw.physical_cores > 0 {
        hw.physical_cores
    } else {
        (hw.cpu_cores / 2).max(1)
    };
    let threads = if dc.runner_threads > 0 {
        dc.runner_threads
    } else {
        auto_threads
    };
    let backend = parse_runner_backend(&dc.runner_backend)?;
    let runner_dir = {
        let d = dc.runner_dir.trim();
        (!d.is_empty()).then(|| PathBuf::from(d))
    };
    Ok(RunnerSpawnOptions {
        runner_dir,
        threads,
        backend,
        ..Default::default()
    })
}

/// Validate `[daemon] runner_backend` (`auto | cpu | vulkan`).
fn parse_runner_backend(raw: &str) -> Result<String, String> {
    let backend = raw.trim().to_ascii_lowercase();
    if matches!(backend.as_str(), "auto" | "cpu" | "vulkan") {
        Ok(backend)
    } else {
        Err(format!(
            "invalid [daemon] runner_backend '{raw}' (expected auto, cpu, or vulkan)"
        ))
    }
}

/// Build the daemon state from config + hardware. Blocking: probes GPUs and
/// may query Ollama for installed models.
pub fn build_state(
    config: &MirilConfig,
    profile: Profile,
    extra_hosts: Vec<String>,
) -> Result<Arc<AppState>, BoxError> {
    let dc = &config.daemon;
    let hw = HardwareProfiler::detect();
    let language = match config.general.language.as_str() {
        "" | "auto" => None,
        l => Some(l.to_string()),
    };
    let runner_opts = runner_spawn_options(config, &hw)?;
    let scheduler = Scheduler::new(
        model_loader(language, runner_opts),
        Arc::new(HardwareProfiler::available_ram_mb),
        dc.memory_reserve_mb,
        parse_keep_alive(&dc.keep_alive)?,
        dc.parallel,
    );

    // Cloud transcription exists only if the policy could ever pick it, so a
    // local_only daemon never even reads the API key.
    let cloud_asr = if dc.routing.transcribe == RoutePolicy::LocalOnly {
        None
    } else {
        let key = miril_core::secrets::ASR_CLOUD.resolve(&config.asr.cloud.api_key);
        let model = match config.asr.model.as_str() {
            m if config.asr.backend == "cloud" && !m.is_empty() => m.to_string(),
            _ => "whisper-1".to_string(),
        };
        if key.is_empty() {
            tracing::warn!("transcribe routing allows cloud, but no ASR API key is set");
            None
        } else {
            let backend = miril_asr::CloudAsrBackend::openai(&key, &model);
            Some(Arc::new(AsrTranscriber::new(
                Arc::new(backend),
                false,
                CostHint::Metered,
            )) as Arc<dyn Transcribe>)
        }
    };

    let kind = miril_polish::select::polish_backend_kind(config);
    let chat = match kind {
        PolishBackendKind::Passthrough => None,
        kind => {
            let local = kind.is_local();
            let backend = miril_polish::create_polish_backend(kind)?;
            let context = PolishContext {
                language: config.general.language.clone(),
                custom_words: config.dictionary.custom_words.clone(),
                ..Default::default()
            };
            let cost = if local {
                CostHint::Free
            } else {
                CostHint::Metered
            };
            Some(Arc::new(
                PolishChat::new(Arc::from(backend), context, local, cost).with_id(POLISH_MODEL),
            ) as Arc<dyn Chat>)
        }
    };

    Ok(Arc::new(AppState {
        profile,
        registry: ModelRegistry::with_default_models(),
        downloads: DownloadManager::with_default_dir()?,
        hw,
        scheduler,
        routing: dc.routing.clone(),
        preferred_asr: config.asr.model.clone(),
        cloud_asr,
        chat,
        pulls: Default::default(),
        max_upload_bytes: dc.max_upload_mb * 1024 * 1024,
        security: Security::new(&extra_hosts, &dc.cors_origins),
    }))
}

/// Preload `state.preferred_asr` in the background when enabled for the active
/// profile and it resolves to a pulled runner model (docs/RUNNER.md D8, rule 3).
/// Failures are logged, never fatal.
pub fn spawn_preload(
    state: Arc<AppState>,
    preload_cfg: Option<bool>,
) -> Option<tokio::task::JoinHandle<()>> {
    let enabled = preload_cfg.unwrap_or(state.profile == Profile::Desktop);
    if !enabled || !state.routing.transcribe.allows(true) {
        return None;
    }
    let info = state.registry.resolve(&state.preferred_asr).ok()?;
    if info.kind != ModelKind::Asr || info.runtime != ModelRuntime::TranscribeCpp {
        return None;
    }
    if !state.downloads.is_downloaded(info) {
        tracing::debug!(
            model = %info.reference,
            "skipping preload: preferred ASR runner model is not pulled"
        );
        return None;
    }
    let info = info.clone();
    let path = state.downloads.model_path(&info);
    let scheduler = state.scheduler.clone();
    Some(tokio::spawn(async move {
        tracing::info!(model = %info.reference, "preloading transcription runner");
        match scheduler
            .acquire(&info, path, None, Priority::Dictation)
            .await
        {
            Ok(lease) => {
                drop(lease);
                tracing::info!(model = %info.reference, "preloaded transcription runner ready");
            }
            Err(e) => {
                tracing::warn!(model = %info.reference, "runner preload failed: {e}");
            }
        }
    }))
}

/// Run the daemon until SIGINT/SIGTERM.
pub async fn run(profile: Profile, bind: Option<SocketAddr>) -> Result<(), BoxError> {
    let config = tokio::task::spawn_blocking(MirilConfig::load_or_default).await?;
    let preload_cfg = config.daemon.preload;
    let mut extra_hosts = config.daemon.allowed_hosts.clone();
    let addr = match profile {
        Profile::Desktop => {
            let addr = bind.unwrap_or(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                config.daemon.port,
            ));
            if !addr.ip().is_loopback() {
                return Err(format!(
                    "desktop profile only binds loopback (got {addr}); use --profile server"
                )
                .into());
            }
            addr
        }
        Profile::Server => {
            let addr = bind
                .ok_or("server profile needs an explicit --bind (e.g. --bind 192.168.1.10:7341)")?;
            tracing::warn!(
                "server profile: NO authentication yet (API key planned for Phase 5). Anyone who can reach {addr} \
                 can transcribe, chat, and pull/delete models. Bind a private interface only."
            );
            if !addr.ip().is_unspecified() {
                extra_hosts.push(addr.ip().to_string());
            }
            addr
        }
    };

    let state =
        tokio::task::spawn_blocking(move || build_state(&config, profile, extra_hosts)).await??;
    tracing::info!(
        tier = %state.hw.tier(),
        fingerprint = %state.hw.fingerprint(),
        chat = state.chat.as_ref().map(|c| c.descriptor().id.clone()).unwrap_or_default(),
        "mirild {} ({profile:?} profile)",
        env!("CARGO_PKG_VERSION"),
    );

    let scheduler = state.scheduler.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tick.tick().await;
            scheduler.reap();
        }
    });

    let app = router(state.clone());
    let (stop_tx, stop_rx) = watch::channel(false);
    tokio::spawn(async move {
        shutdown_signal().await;
        let _ = stop_tx.send(true);
    });
    let stopped = |mut rx: watch::Receiver<bool>| async move {
        let _ = rx.wait_for(|s| *s).await;
    };

    let tcp = TcpListener::bind(addr)
        .await
        .map_err(|e| format!("cannot bind {addr}: {e} (is another mirild running?)"))?;
    tracing::info!("listening on http://{addr}");
    spawn_preload(state, preload_cfg);
    let tcp_server = axum::serve(tcp, app.clone()).with_graceful_shutdown(stopped(stop_rx.clone()));

    #[cfg(unix)]
    if profile == Profile::Desktop
        && let Some(path) = unix::socket_path()
    {
        let listener = unix::bind(&path)?;
        tracing::info!("listening on unix:{}", path.display());
        let unix_server = axum::serve(listener, app).with_graceful_shutdown(stopped(stop_rx));
        let result = tokio::try_join!(tcp_server.into_future(), unix_server.into_future());
        let _ = std::fs::remove_file(&path);
        result?;
        return Ok(());
    }
    tcp_server.await?;
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler");
        tokio::select! {
            _ = ctrl_c => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = ctrl_c.await;
    tracing::info!("shutting down");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runner_backend_validation() {
        assert_eq!(parse_runner_backend("auto").unwrap(), "auto");
        assert_eq!(parse_runner_backend(" CPU ").unwrap(), "cpu");
        assert_eq!(parse_runner_backend("Vulkan").unwrap(), "vulkan");
        assert!(parse_runner_backend("cuda").is_err());
        assert!(parse_runner_backend("").is_err());
    }

    #[test]
    fn model_loader_rejects_unsupported_runtimes_explicitly() {
        let loader = model_loader(None, RunnerSpawnOptions::default());
        let reg = ModelRegistry::with_default_models();

        let mut legacy = reg.resolve("whisper:tiny").unwrap().clone();
        legacy.runtime = ModelRuntime::WhisperCpp;
        let err = loader(&legacy, Path::new("/dev/null"))
            .err()
            .expect("legacy whisper.cpp runtime should be rejected");
        let msg = err.to_string();
        assert!(msg.contains("whisper.cpp"), "{msg}");
        assert!(msg.contains("transcribe.cpp"), "{msg}");

        let chat = reg.resolve("llama3.2:1b").unwrap();
        let err = loader(chat, Path::new("/dev/null"))
            .err()
            .expect("llama.cpp runtime should be rejected");
        let msg = err.to_string();
        assert!(msg.contains("llama.cpp"), "{msg}");
        assert!(msg.contains("not built yet"), "{msg}");
    }
}

#[cfg(unix)]
pub mod unix {
    use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
    use std::path::{Path, PathBuf};

    /// `$XDG_RUNTIME_DIR/miril/mirild.sock`; `None` without a runtime dir
    /// (a per-user, tmpfs, 0700 directory is what makes the socket private).
    pub fn socket_path() -> Option<PathBuf> {
        let dir = std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty());
        if dir.is_none() {
            tracing::warn!("XDG_RUNTIME_DIR unset: unix socket disabled, TCP only");
        }
        Some(PathBuf::from(dir?).join("miril").join("mirild.sock"))
    }

    /// Bind the socket with mode 0600 inside a 0700 directory, replacing a
    /// stale socket file but never a live daemon or a non-socket file.
    pub fn bind(path: &Path) -> Result<tokio::net::UnixListener, String> {
        let dir = path.parent().ok_or("socket path has no parent")?;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| format!("create {}: {e}", dir.display()))?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("chmod {}: {e}", dir.display()))?;
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            if std::os::unix::net::UnixStream::connect(path).is_ok() {
                return Err(format!("another mirild is listening on {}", path.display()));
            }
            if !meta.file_type().is_socket() {
                return Err(format!("{} exists and is not a socket", path.display()));
            }
            std::fs::remove_file(path).map_err(|e| format!("remove stale socket: {e}"))?;
        }
        let listener = tokio::net::UnixListener::bind(path)
            .map_err(|e| format!("bind {}: {e}", path.display()))?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("chmod {}: {e}", path.display()))?;
        Ok(listener)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[tokio::test]
        async fn socket_is_private_and_single_instance() {
            let dir = std::env::temp_dir().join(format!("mirild-sock-{}", std::process::id()));
            let path = dir.join("miril").join("mirild.sock");
            let listener = bind(&path).unwrap();
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&path), 0o600);
            assert_eq!(mode(path.parent().unwrap()), 0o700);
            assert!(bind(&path).unwrap_err().contains("another mirild"));
            drop(listener); // stale socket file left behind is replaced
            bind(&path).unwrap();
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }
}
