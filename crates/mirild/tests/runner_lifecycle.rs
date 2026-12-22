//! Subprocess runner lifecycle tests using `miril-runner-transcribe --fake`
//! (no model download, no network). Validates daemon dispatch and shared
//! `RunnerProcess` supervision across both Parakeet and Whisper model entries
//! (fake-mode tests validate dispatch/lifecycle, not real inference).

#![cfg(debug_assertions)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use miril_core::capability::Transcribe;
use miril_core::config::RoutingConfig;
use miril_core::runner::PROTOCOL_VERSION;
use miril_models::{DownloadManager, HardwareProfile, ModelInfo, ModelRegistry};
use mirild::runner::{RunnerSpawnOptions, RunnerTranscriber, TRANSCRIBE_RUNNER_BIN};
use mirild::scheduler::{KeepAlive, Loader, MemProbe, Scheduler};
use mirild::security::Security;
use mirild::serve::{model_loader, spawn_preload};
use mirild::{AppState, Profile, router};
use serde_json::Value;
use tower::ServiceExt;

/// Directory containing the built `miril-runner-transcribe` binary (same dir as `mirild`).
fn runner_bin_dir() -> PathBuf {
    let mirild_exe = PathBuf::from(env!("CARGO_BIN_EXE_mirild"));
    let dir = mirild_exe
        .parent()
        .expect("mirild binary has parent directory")
        .to_path_buf();
    let runner = dir.join(format!(
        "{TRANSCRIBE_RUNNER_BIN}{}",
        std::env::consts::EXE_SUFFIX
    ));
    assert!(
        runner.is_file(),
        "expected runner binary at {} — run `cargo build --workspace`",
        runner.display()
    );
    dir
}

fn fake_opts(extra: &[&str]) -> RunnerSpawnOptions {
    let mut extra_args = vec!["--fake".to_string()];
    extra_args.extend(extra.iter().map(|s| (*s).to_string()));
    RunnerSpawnOptions {
        runner_dir: Some(runner_bin_dir()),
        threads: 4,
        backend: "cpu".into(),
        extra_args,
        ..Default::default()
    }
}

/// Create sparse placeholder files of the manifest's exact size so
/// `DownloadManager::is_downloaded` treats the named models as pulled.
fn install_sparse_models(dir: &Path, registry: &ModelRegistry, refs: &[&str]) -> DownloadManager {
    let dm = DownloadManager::new(dir.to_path_buf());
    for r in refs {
        let info = registry.resolve(r).unwrap();
        let path = dm.model_path(info);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::File::create(&path)
            .unwrap()
            .set_len(info.size_bytes)
            .unwrap();
    }
    dm
}

struct Fixture {
    app: axum::Router,
    state: Arc<AppState>,
    dir: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // Drop resident runners cleanly before removing temp files.
        for r in self.state.scheduler.resident() {
            self.state.scheduler.unload(&r.info.reference);
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn build_fixture(
    name: &str,
    models: &[&str],
    loader: Loader,
    mem_probe: MemProbe,
    keep_alive: KeepAlive,
    parallel: usize,
    profile: Profile,
) -> Fixture {
    let dir = std::env::temp_dir().join(format!("mirild-runner-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let registry = ModelRegistry::with_default_models();
    let downloads = install_sparse_models(&dir, &registry, models);
    let state = Arc::new(AppState {
        profile,
        registry,
        downloads,
        hw: HardwareProfile::default(),
        scheduler: Scheduler::new(loader, mem_probe, 0, keep_alive, parallel),
        routing: RoutingConfig::default(),
        preferred_asr: models.first().copied().unwrap_or("parakeet:0.6b-v3").into(),
        cloud_asr: None,
        chat: None,
        pulls: Default::default(),
        max_upload_bytes: 16 * 1024 * 1024,
        security: Security::new(&[], &[]),
    });
    Fixture {
        app: router(state.clone()),
        state,
        dir,
    }
}

fn wav(seconds: f32) -> Vec<u8> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 16_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut out = std::io::Cursor::new(Vec::new());
    let mut w = hound::WavWriter::new(&mut out, spec).unwrap();
    for i in 0..(16_000.0 * seconds) as i32 {
        w.write_sample(((i % 100) * 100) as i16).unwrap();
    }
    w.finalize().unwrap();
    out.into_inner()
}

fn multipart(fields: &[(&str, &str)], file: &[u8]) -> (String, Vec<u8>) {
    let b = "RuNnErBoUnDaRy";
    let mut body = Vec::new();
    for (k, v) in fields {
        body.extend(
            format!("--{b}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n")
                .as_bytes(),
        );
    }
    body.extend(
        format!(
            "--{b}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend(file);
    body.extend(format!("\r\n--{b}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={b}"), body)
}

fn transcribe_req(fields: &[(&str, &str)], file: &[u8]) -> Request<Body> {
    let (ct, body) = multipart(fields, file);
    Request::post("/v1/audio/transcriptions")
        .header(header::HOST, "localhost:7341")
        .header(header::CONTENT_TYPE, ct)
        .body(Body::from(body))
        .unwrap()
}

fn get_req(uri: &str) -> Request<Body> {
    Request::get(uri)
        .header(header::HOST, "127.0.0.1:7341")
        .body(Body::empty())
        .unwrap()
}

async fn send(
    app: &axum::Router,
    req: Request<Body>,
) -> (StatusCode, axum::http::HeaderMap, String) {
    let resp = app.clone().oneshot(req).await.unwrap();
    let (status, headers) = (resp.status(), resp.headers().clone());
    let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, headers, String::from_utf8_lossy(&body).into_owned())
}

fn parse_stage_ms(server_timing: &str, name: &str) -> Option<f64> {
    server_timing
        .split(',')
        .find_map(|part| part.trim().strip_prefix(name)?.strip_prefix(";dur="))
        .and_then(|v| v.parse::<f64>().ok())
}

/// Returns `true` while `pid` is alive and not a zombie/dead task.
#[cfg(target_os = "linux")]
fn pid_alive(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let state = stat
        .rsplit_once(')')
        .and_then(|(_, rest)| rest.split_whitespace().next());
    !matches!(state, Some("Z" | "X" | "x"))
}

#[cfg(target_os = "linux")]
async fn wait_until_exited(pid: u32, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if !pid_alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    !pid_alive(pid)
}

#[tokio::test]
async fn transcription_returns_fake_text_all_server_timing_ps_and_language_checks() {
    let f = build_fixture(
        "basic",
        &["parakeet:0.6b-v3"],
        model_loader(None, fake_opts(&[])),
        Arc::new(|| 16 * 1024),
        None,
        1,
        Profile::Desktop,
    );
    let audio = wav(0.5); // 8000 samples

    let (status, headers, body) = send(
        &f.app,
        transcribe_req(&[("model", "parakeet:0.6b-v3")], &audio),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["text"], "fake: 8000 samples");

    let timing = headers["server-timing"].to_str().unwrap();
    for stage in ["load", "queue", "ipc", "mel", "encode", "decode", "asr"] {
        assert!(
            parse_stage_ms(timing, stage).is_some(),
            "missing stage '{stage}' in Server-Timing: {timing}"
        );
    }

    // `/api/ps` exposes runner metadata and VRAM.
    let (status, _, ps_body) = send(&f.app, get_req("/api/ps")).await;
    assert_eq!(status, StatusCode::OK);
    let ps: Value = serde_json::from_str(&ps_body).unwrap();
    let entry = &ps["models"][0];
    assert_eq!(entry["name"], "parakeet:0.6b-v3");
    assert_eq!(entry["backend"], "cpu");
    assert_eq!(entry["device"], "fake-device");
    assert_eq!(entry["threads"], 4);
    assert_eq!(entry["size_vram"], 0);
    let pid = entry["pid"].as_u64().unwrap() as u32;
    assert!(pid > 0);
    #[cfg(target_os = "linux")]
    assert!(pid_alive(pid));

    // Per-model language check: Parakeet rejects unsupported languages with the list,
    // and accepts its listed languages and `auto`.
    let (status, _, err_body) = send(
        &f.app,
        transcribe_req(&[("model", "parakeet:0.6b-v3"), ("language", "ja")], &audio),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{err_body}");
    assert!(
        err_body.contains("fr") && err_body.contains("en") && err_body.contains("uk"),
        "expected supported list in error: {err_body}"
    );

    for ok_lang in ["fr", "auto"] {
        let (status, _, ok_body) = send(
            &f.app,
            transcribe_req(
                &[("model", "parakeet:0.6b-v3"), ("language", ok_lang)],
                &audio,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{ok_lang}: {ok_body}");
    }
}

#[tokio::test]
async fn keep_alive_zero_ends_runner_process_after_response() {
    let pids: Arc<Mutex<Vec<u32>>> = Arc::new(Mutex::new(Vec::new()));
    let inner_loader = model_loader(None, fake_opts(&[]));
    let pids_rec = Arc::clone(&pids);
    let loader: Loader = Arc::new(move |info: &ModelInfo, path: &Path| {
        let provider = inner_loader(info, path)?;
        if let Some(ri) = provider.runner_info() {
            pids_rec.lock().unwrap().push(ri.pid);
        }
        Ok(provider)
    });

    let f = build_fixture(
        "keep-alive-0",
        &["parakeet:0.6b-v3"],
        loader,
        Arc::new(|| 16 * 1024),
        None,
        1,
        Profile::Desktop,
    );

    let (status, _, body) = send(
        &f.app,
        transcribe_req(
            &[("model", "parakeet:0.6b-v3"), ("keep_alive", "0")],
            &wav(0.2),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let spawned = pids.lock().unwrap().clone();
    assert_eq!(spawned.len(), 1);
    let pid = spawned[0];

    let (_, _, ps_body) = send(&f.app, get_req("/api/ps")).await;
    let ps: Value = serde_json::from_str(&ps_body).unwrap();
    assert!(ps["models"].as_array().unwrap().is_empty(), "{ps}");

    #[cfg(target_os = "linux")]
    assert!(
        wait_until_exited(pid, Duration::from_secs(2)).await,
        "runner pid {pid} still alive after keep_alive=0"
    );
}

#[tokio::test]
async fn lru_eviction_ends_evicted_runner_process() {
    // parakeet:0.6b-v3 estimates ~945 MB, parakeet:0.6b-v3-q4 estimates ~642 MB.
    // Start with 1200 MB free, drop to 300 MB once the first model is loaded so
    // loading the second MUST evict the first.
    let free_mb = Arc::new(AtomicU64::new(1200));
    let free_probe = Arc::clone(&free_mb);
    let mem_probe: MemProbe = Arc::new(move || free_probe.load(Ordering::SeqCst));

    let f = build_fixture(
        "lru-evict",
        &["parakeet:0.6b-v3", "parakeet:0.6b-v3-q4"],
        model_loader(None, fake_opts(&[])),
        mem_probe,
        None,
        1,
        Profile::Desktop,
    );

    let (status, _, body) = send(
        &f.app,
        transcribe_req(&[("model", "parakeet:0.6b-v3")], &wav(0.1)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (_, _, ps1) = send(&f.app, get_req("/api/ps")).await;
    let ps1: Value = serde_json::from_str(&ps1).unwrap();
    let pid1 = ps1["models"][0]["pid"].as_u64().unwrap() as u32;
    #[cfg(target_os = "linux")]
    assert!(pid_alive(pid1));

    // Simulate the first model occupying ~900 MB of the 1200 MB pool.
    free_mb.store(300, Ordering::SeqCst);

    let (status, _, body) = send(
        &f.app,
        transcribe_req(&[("model", "parakeet:0.6b-v3-q4")], &wav(0.1)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (_, _, ps2) = send(&f.app, get_req("/api/ps")).await;
    let ps2: Value = serde_json::from_str(&ps2).unwrap();
    let models = ps2["models"].as_array().unwrap();
    assert_eq!(models.len(), 1, "{ps2}");
    assert_eq!(models[0]["name"], "parakeet:0.6b-v3-q4");
    let pid2 = models[0]["pid"].as_u64().unwrap() as u32;
    assert_ne!(pid1, pid2);

    #[cfg(target_os = "linux")]
    assert!(
        wait_until_exited(pid1, Duration::from_secs(2)).await,
        "evicted runner pid {pid1} still alive"
    );
}

#[tokio::test]
async fn crash_returns_502_with_stderr_tail_and_next_request_respawns() {
    let spawns = Arc::new(AtomicUsize::new(0));
    let pids: Arc<Mutex<Vec<u32>>> = Arc::new(Mutex::new(Vec::new()));
    let spawns_l = Arc::clone(&spawns);
    let pids_l = Arc::clone(&pids);

    // First spawn crashes on request #1; subsequent spawns succeed cleanly.
    let loader: Loader = Arc::new(move |info: &ModelInfo, path: &Path| {
        let n = spawns_l.fetch_add(1, Ordering::SeqCst);
        let opts = if n == 0 {
            fake_opts(&["--fake-crash-after", "1"])
        } else {
            fake_opts(&[])
        };
        let runner = tokio::runtime::Handle::current()
            .block_on(RunnerTranscriber::spawn(info, path, None, &opts))?;
        pids_l.lock().unwrap().push(runner.info().pid);
        Ok(Arc::new(runner) as Arc<dyn Transcribe>)
    });

    let f = build_fixture(
        "crash",
        &["parakeet:0.6b-v3"],
        loader,
        Arc::new(|| 16 * 1024),
        None,
        1,
        Profile::Desktop,
    );

    let (status, _, body) = send(
        &f.app,
        transcribe_req(&[("model", "parakeet:0.6b-v3")], &wav(0.2)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    let err: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(err["error"]["type"], "runner_crashed");
    assert!(
        err["error"]["message"]
            .as_str()
            .unwrap()
            .contains("deliberate crash"),
        "expected stderr tail in crash message: {body}"
    );

    let (status, _, body) = send(
        &f.app,
        transcribe_req(&[("model", "parakeet:0.6b-v3")], &wav(0.2)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["text"],
        "fake: 3200 samples"
    );

    let recorded = pids.lock().unwrap().clone();
    assert_eq!(recorded.len(), 2);
    assert_ne!(recorded[0], recorded[1]);

    let (_, _, ps_body) = send(&f.app, get_req("/api/ps")).await;
    let ps: Value = serde_json::from_str(&ps_body).unwrap();
    assert_eq!(ps["models"][0]["pid"], recorded[1]);
    #[cfg(target_os = "linux")]
    assert!(wait_until_exited(recorded[0], Duration::from_secs(2)).await);
}

#[tokio::test]
async fn delay_beyond_deadline_returns_504_and_kills_runner() {
    // `--fake-ignore-cancel` simulates a hung runner that ignores cancel past
    // the 2 s grace period (a runner that obeys cancel is kept alive by F8).
    let mut opts = fake_opts(&["--fake-delay-ms", "5000", "--fake-ignore-cancel"]);
    opts.deadline_base = Duration::from_millis(200);

    let pids: Arc<Mutex<Vec<u32>>> = Arc::new(Mutex::new(Vec::new()));
    let inner_loader = model_loader(None, opts);
    let pids_l = Arc::clone(&pids);
    let loader: Loader = Arc::new(move |info: &ModelInfo, path: &Path| {
        let p = inner_loader(info, path)?;
        if let Some(ri) = p.runner_info() {
            pids_l.lock().unwrap().push(ri.pid);
        }
        Ok(p)
    });

    let f = build_fixture(
        "timeout",
        &["parakeet:0.6b-v3"],
        loader,
        Arc::new(|| 16 * 1024),
        None,
        1,
        Profile::Desktop,
    );

    let (status, _, body) = send(
        &f.app,
        transcribe_req(&[("model", "parakeet:0.6b-v3")], &wav(0.1)),
    )
    .await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{body}");
    let err: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(err["error"]["type"], "runner_timeout");

    let pid = pids.lock().unwrap()[0];
    #[cfg(target_os = "linux")]
    assert!(
        wait_until_exited(pid, Duration::from_secs(2)).await,
        "timed-out runner pid {pid} was not killed"
    );
}

#[tokio::test]
async fn dropping_inflight_request_cancels_runner_so_queued_dictation_runs_promptly() {
    let opts = fake_opts(&["--fake-delay-ms", "2000"]);
    let f = build_fixture(
        "cancel",
        &["parakeet:0.6b-v3"],
        model_loader(None, opts),
        Arc::new(|| 16 * 1024),
        None,
        1,
        Profile::Desktop,
    );

    // Preload the runner so request A enters inference immediately without spawn jitter.
    let info = f
        .state
        .registry
        .resolve("parakeet:0.6b-v3")
        .unwrap()
        .clone();
    let path = f.state.downloads.model_path(&info);
    let warm = f
        .state
        .scheduler
        .acquire(&info, path, None, mirild::scheduler::Priority::Api)
        .await
        .unwrap();
    drop(warm);

    let audio = wav(0.1);
    let app_a = f.app.clone();
    let audio_a = audio.clone();
    let task_a = tokio::spawn(async move {
        send(
            &app_a,
            transcribe_req(&[("model", "parakeet:0.6b-v3")], &audio_a),
        )
        .await
    });

    // Wait until request A holds the inference slot and is sleeping in the runner.
    tokio::time::sleep(Duration::from_millis(120)).await;

    let app_b = f.app.clone();
    let task_b = tokio::spawn(async move {
        let mut req = transcribe_req(&[("model", "parakeet:0.6b-v3")], &audio);
        req.headers_mut()
            .insert("x-miril-priority", "dictation".parse().unwrap());
        send(&app_b, req).await
    });

    // Let request B queue behind A on the priority gate, then drop A mid-flight.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let dropped_at = Instant::now();
    task_a.abort();
    let _ = task_a.await;

    let (status, headers, body) = task_b.await.unwrap();
    let after_drop = dropped_at.elapsed();
    assert_eq!(status, StatusCode::OK, "{body}");

    // Without cancelling A, B would wait the remaining ~1.8 s of A plus its own 2.0 s (~3.8 s).
    assert!(
        after_drop < Duration::from_millis(2800),
        "queued dictation waited for cancelled request's delay: {after_drop:?}"
    );
    let timing = headers["server-timing"].to_str().unwrap();
    let asr_ms = parse_stage_ms(timing, "asr").unwrap();
    assert!(
        asr_ms < 2600.0,
        "runner compute thread did not cancel A promptly (asr={asr_ms:.1} ms, timing={timing})"
    );
}

#[tokio::test]
async fn protocol_mismatch_and_missing_binary_return_500_with_actionable_errors() {
    let f = build_fixture(
        "proto-mismatch",
        &["parakeet:0.6b-v3"],
        model_loader(None, fake_opts(&["--fake-protocol", "99"])),
        Arc::new(|| 16 * 1024),
        None,
        1,
        Profile::Desktop,
    );

    let (status, _, body) = send(
        &f.app,
        transcribe_req(&[("model", "parakeet:0.6b-v3")], &wav(0.1)),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(
        body.contains("99") && body.contains(&PROTOCOL_VERSION.to_string()),
        "expected both protocol numbers in error: {body}"
    );

    // Missing runner binary in an empty runner_dir.
    let empty_dir =
        std::env::temp_dir().join(format!("mirild-empty-runner-dir-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&empty_dir);
    std::fs::create_dir_all(&empty_dir).unwrap();
    let missing_opts = RunnerSpawnOptions {
        runner_dir: Some(empty_dir.clone()),
        ..Default::default()
    };
    let f_missing = build_fixture(
        "missing-bin",
        &["parakeet:0.6b-v3"],
        model_loader(None, missing_opts),
        Arc::new(|| 16 * 1024),
        None,
        1,
        Profile::Desktop,
    );
    let (status, _, body) = send(
        &f_missing.app,
        transcribe_req(&[("model", "parakeet:0.6b-v3")], &wav(0.1)),
    )
    .await;
    let _ = std::fs::remove_dir_all(&empty_dir);
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(
        body.contains(&empty_dir.display().to_string()) && body.contains("cargo build"),
        "expected searched path and build hint in error: {body}"
    );
}

#[tokio::test]
async fn desktop_profile_preloads_runner_for_zero_load_ms_and_server_skips_by_default() {
    let f_desk = build_fixture(
        "preload-desktop",
        &["parakeet:0.6b-v3"],
        model_loader(None, fake_opts(&[])),
        Arc::new(|| 16 * 1024),
        None,
        1,
        Profile::Desktop,
    );
    let handle = spawn_preload(f_desk.state.clone(), None).expect("desktop should preload");
    handle.await.unwrap();

    // Runner is already warm: first request pays zero load time.
    let (status, headers, body) = send(
        &f_desk.app,
        transcribe_req(&[("model", "parakeet:0.6b-v3")], &wav(0.2)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let load_ms = parse_stage_ms(headers["server-timing"].to_str().unwrap(), "load").unwrap();
    assert!(
        load_ms < 5.0,
        "expected resident load ~0 ms after preload, got {load_ms:.2} ms"
    );

    // Server profile skips preload when `preload` is omitted.
    let f_srv = build_fixture(
        "preload-server",
        &["parakeet:0.6b-v3"],
        model_loader(None, fake_opts(&[])),
        Arc::new(|| 16 * 1024),
        None,
        1,
        Profile::Server,
    );
    assert!(spawn_preload(f_srv.state.clone(), None).is_none());
    assert!(f_srv.state.scheduler.resident().is_empty());

    // Preload failure (missing binary) is logged and non-fatal.
    let bad_opts = RunnerSpawnOptions {
        runner_dir: Some(f_srv.dir.join("no-such-bin-dir")),
        ..Default::default()
    };
    let f_fail = build_fixture(
        "preload-fail",
        &["parakeet:0.6b-v3"],
        model_loader(None, bad_opts),
        Arc::new(|| 16 * 1024),
        None,
        1,
        Profile::Desktop,
    );
    let handle = spawn_preload(f_fail.state.clone(), Some(true)).unwrap();
    handle.await.unwrap();
    assert!(f_fail.state.scheduler.resident().is_empty());
}

#[tokio::test]
async fn shared_lifecycle_covers_whisper_and_parakeet_dispatch_preload_language_and_keep_alive() {
    // Route both whisper:tiny and parakeet:0.6b-v3 through `serve::model_loader`
    // in one daemon, configuring fake runner capabilities to mirror each family
    // (Whisper forces configured default + detects on `auto`; Parakeet does not
    // force language and emits no language-ID token).
    let whisper_loader = model_loader(
        Some("en".into()),
        fake_opts(&["--fake-detect-language", "fr"]),
    );
    let parakeet_loader = model_loader(
        Some("en".into()),
        fake_opts(&["--fake-no-force-language", "--fake-detect-language", ""]),
    );
    let tiny_pids: Arc<Mutex<Vec<u32>>> = Arc::new(Mutex::new(Vec::new()));
    let tiny_pids_l = Arc::clone(&tiny_pids);
    let loader: Loader = Arc::new(move |info: &ModelInfo, path: &Path| {
        let p = if info.reference.starts_with("whisper:") {
            whisper_loader(info, path)?
        } else {
            parakeet_loader(info, path)?
        };
        if info.reference == "whisper:tiny"
            && let Some(ri) = p.runner_info()
        {
            tiny_pids_l.lock().unwrap().push(ri.pid);
        }
        Ok(p)
    });

    let f = build_fixture(
        "shared-whisper-parakeet",
        &["whisper:small", "whisper:tiny", "parakeet:0.6b-v3"],
        loader,
        Arc::new(|| 16 * 1024),
        None,
        1,
        Profile::Desktop,
    );

    // Desktop preload works for Whisper (preferred_asr = whisper:small) and reuses the PID.
    let preload = spawn_preload(f.state.clone(), None).expect("desktop should preload whisper");
    preload.await.unwrap();
    let (_, _, ps_pre) = send(&f.app, get_req("/api/ps")).await;
    let ps_pre: Value = serde_json::from_str(&ps_pre).unwrap();
    assert_eq!(ps_pre["models"].as_array().unwrap().len(), 1);
    assert_eq!(ps_pre["models"][0]["name"], "whisper:small");
    let preloaded_pid = ps_pre["models"][0]["pid"].as_u64().unwrap() as u32;
    assert!(preloaded_pid > 0);

    let audio = wav(0.5); // 8000 samples

    // First request on preloaded Whisper pays ~0 ms load and reuses the same runner PID,
    // forcing the configured default language ("en") in verbose_json.
    let (status, headers, body) = send(
        &f.app,
        transcribe_req(
            &[
                ("model", "whisper:small"),
                ("response_format", "verbose_json"),
            ],
            &audio,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let timing = headers["server-timing"].to_str().unwrap();
    for stage in ["load", "queue", "ipc", "mel", "encode", "decode", "asr"] {
        assert!(
            parse_stage_ms(timing, stage).is_some(),
            "missing stage '{stage}' in Whisper Server-Timing: {timing}"
        );
    }
    assert!(
        parse_stage_ms(timing, "load").unwrap() < 5.0,
        "expected resident load ~0 ms after Whisper preload: {timing}"
    );
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["model"], "whisper:small");
    assert_eq!(v["text"], "fake: 8000 samples");
    assert_eq!(v["language"], "en");
    assert_eq!(v["segments"].as_array().unwrap().len(), 1);

    // Whisper explicit language override (`ja` is accepted for Whisper) and `auto` detection.
    let (status, _, body) = send(
        &f.app,
        transcribe_req(
            &[
                ("model", "whisper:small"),
                ("language", "ja"),
                ("response_format", "verbose_json"),
            ],
            &audio,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["language"],
        "ja"
    );

    let (status, _, body) = send(
        &f.app,
        transcribe_req(
            &[
                ("model", "whisper:small"),
                ("language", "auto"),
                ("response_format", "verbose_json"),
            ],
            &audio,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["language"],
        "fr",
        "language=auto must override configured default and return detected language"
    );

    // Whisper text response_format and unknown-language rejection.
    let (status, _, text_body) = send(
        &f.app,
        transcribe_req(
            &[("model", "whisper:small"), ("response_format", "text")],
            &audio,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text_body}");
    assert_eq!(text_body, "fake: 8000 samples");

    let (status, _, bad_lang) = send(
        &f.app,
        transcribe_req(&[("model", "whisper:small"), ("language", "zz")], &audio),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bad_lang}");

    // Parakeet in the same daemon spawns its own distinct runner PID, does not
    // force configured default language, and rejects unlisted languages (`ja`).
    let (status, _, body) = send(
        &f.app,
        transcribe_req(
            &[
                ("model", "parakeet:0.6b-v3"),
                ("response_format", "verbose_json"),
            ],
            &audio,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let pv: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(pv["model"], "parakeet:0.6b-v3");
    assert_eq!(
        pv["language"], "",
        "Parakeet must not claim a forced language when model emits no language ID"
    );

    let (status, _, bad_pk_lang) = send(
        &f.app,
        transcribe_req(&[("model", "parakeet:0.6b-v3"), ("language", "ja")], &audio),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bad_pk_lang}");

    // Both Whisper and Parakeet are resident simultaneously on distinct PIDs.
    let (_, _, ps_both) = send(&f.app, get_req("/api/ps")).await;
    let ps_both: Value = serde_json::from_str(&ps_both).unwrap();
    let models = ps_both["models"].as_array().unwrap();
    assert_eq!(models.len(), 2, "{ps_both}");
    let ws = models
        .iter()
        .find(|m| m["name"] == "whisper:small")
        .unwrap();
    let pk = models
        .iter()
        .find(|m| m["name"] == "parakeet:0.6b-v3")
        .unwrap();
    assert_eq!(ws["pid"].as_u64().unwrap() as u32, preloaded_pid);
    assert_ne!(ws["pid"], pk["pid"]);
    assert_eq!(ws["backend"], "cpu");
    assert_eq!(pk["backend"], "cpu");

    // Whisper keep_alive=0 unloads and ends its runner process after the response.
    let (status, _, body) = send(
        &f.app,
        transcribe_req(&[("model", "whisper:tiny"), ("keep_alive", "0")], &wav(0.2)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, _, ps_after) = send(&f.app, get_req("/api/ps")).await;
    let ps_after: Value = serde_json::from_str(&ps_after).unwrap();
    assert!(
        ps_after["models"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m["name"] != "whisper:tiny"),
        "whisper:tiny should be unloaded after keep_alive=0: {ps_after}"
    );
    let tiny_pid = tiny_pids.lock().unwrap()[0];
    #[cfg(target_os = "linux")]
    assert!(
        wait_until_exited(tiny_pid, Duration::from_secs(2)).await,
        "whisper:tiny runner pid {tiny_pid} survived keep_alive=0"
    );
}

#[tokio::test]
async fn whisper_runner_handles_cancellation_timeout_crash_respawn_and_protocol_errors() {
    // 1. Cancellation: dropping an in-flight Whisper request cancels the runner so
    //    a queued dictation request runs promptly on the same PID.
    let f_cancel = build_fixture(
        "whisper-cancel",
        &["whisper:tiny"],
        model_loader(Some("en".into()), fake_opts(&["--fake-delay-ms", "2000"])),
        Arc::new(|| 16 * 1024),
        None,
        1,
        Profile::Desktop,
    );
    let preload = spawn_preload(f_cancel.state.clone(), Some(true)).unwrap();
    preload.await.unwrap();

    let audio = wav(0.1);
    let app_a = f_cancel.app.clone();
    let audio_a = audio.clone();
    let task_a = tokio::spawn(async move {
        send(
            &app_a,
            transcribe_req(&[("model", "whisper:tiny")], &audio_a),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(120)).await;

    let app_b = f_cancel.app.clone();
    let task_b = tokio::spawn(async move {
        let mut req = transcribe_req(&[("model", "whisper:tiny")], &audio);
        req.headers_mut()
            .insert("x-miril-priority", "dictation".parse().unwrap());
        send(&app_b, req).await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let dropped_at = Instant::now();
    task_a.abort();
    let _ = task_a.await;
    let (status, _, body) = task_b.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        dropped_at.elapsed() < Duration::from_millis(2800),
        "Whisper dictation waited for cancelled request: {:?}",
        dropped_at.elapsed()
    );
    drop(f_cancel);

    // 2. Timeout: hung Whisper runner returns 504 `runner_timeout` and is killed.
    let mut timeout_opts = fake_opts(&["--fake-delay-ms", "5000", "--fake-ignore-cancel"]);
    timeout_opts.deadline_base = Duration::from_millis(200);
    let timeout_pids: Arc<Mutex<Vec<u32>>> = Arc::new(Mutex::new(Vec::new()));
    let inner_timeout = model_loader(Some("en".into()), timeout_opts);
    let timeout_pids_l = Arc::clone(&timeout_pids);
    let f_timeout = build_fixture(
        "whisper-timeout",
        &["whisper:tiny"],
        Arc::new(move |info, path| {
            let p = inner_timeout(info, path)?;
            if let Some(ri) = p.runner_info() {
                timeout_pids_l.lock().unwrap().push(ri.pid);
            }
            Ok(p)
        }),
        Arc::new(|| 16 * 1024),
        None,
        1,
        Profile::Desktop,
    );
    let (status, _, body) = send(
        &f_timeout.app,
        transcribe_req(&[("model", "whisper:tiny")], &wav(0.1)),
    )
    .await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["error"]["type"],
        "runner_timeout"
    );
    let timeout_pid = timeout_pids.lock().unwrap()[0];
    #[cfg(target_os = "linux")]
    assert!(wait_until_exited(timeout_pid, Duration::from_secs(2)).await);
    drop(f_timeout);

    // 3. Crash/respawn + protocol error: first spawn crashes on request #1 (502),
    //    second spawn sends protocol garbage on request #2 (502 + fast kill),
    //    third spawn succeeds on a fresh PID.
    let spawns = Arc::new(AtomicUsize::new(0));
    let pids: Arc<Mutex<Vec<u32>>> = Arc::new(Mutex::new(Vec::new()));
    let spawns_l = Arc::clone(&spawns);
    let pids_l = Arc::clone(&pids);
    let f_fault = build_fixture(
        "whisper-fault",
        &["whisper:tiny"],
        Arc::new(move |info, path| {
            let n = spawns_l.fetch_add(1, Ordering::SeqCst);
            let opts = match n {
                0 => fake_opts(&["--fake-crash-after", "1"]),
                1 => fake_opts(&["--fake-garbage-after", "1"]),
                _ => fake_opts(&[]),
            };
            let p = model_loader(Some("en".into()), opts)(info, path)?;
            if let Some(ri) = p.runner_info() {
                pids_l.lock().unwrap().push(ri.pid);
            }
            Ok(p)
        }),
        Arc::new(|| 16 * 1024),
        None,
        1,
        Profile::Desktop,
    );

    // Spawn 0 crashes on first request -> 502 with stderr tail.
    let (status, _, body) = send(
        &f_fault.app,
        transcribe_req(&[("model", "whisper:tiny")], &wav(0.1)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert!(body.contains("deliberate crash"), "{body}");

    // Spawn 1 succeeds once, then sends an invalid frame kind -> 502 in < 1 s.
    let (status, _, body) = send(
        &f_fault.app,
        transcribe_req(&[("model", "whisper:tiny")], &wav(0.1)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let t0 = Instant::now();
    let (status, _, body) = send(
        &f_fault.app,
        transcribe_req(&[("model", "whisper:tiny")], &wav(0.1)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "Whisper protocol error took {:?} to fail",
        t0.elapsed()
    );

    // Spawn 2 recovers cleanly on a third distinct PID.
    let (status, _, body) = send(
        &f_fault.app,
        transcribe_req(&[("model", "whisper:tiny")], &wav(0.1)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let recorded = pids.lock().unwrap().clone();
    assert_eq!(recorded.len(), 3);
    assert_ne!(recorded[0], recorded[1]);
    assert_ne!(recorded[1], recorded[2]);
    #[cfg(target_os = "linux")]
    {
        assert!(wait_until_exited(recorded[0], Duration::from_secs(2)).await);
        assert!(wait_until_exited(recorded[1], Duration::from_secs(2)).await);
        assert!(pid_alive(recorded[2]));
    }

    // 4. Protocol version mismatch on Whisper returns 500 naming both protocol numbers.
    let f_proto = build_fixture(
        "whisper-proto",
        &["whisper:tiny"],
        model_loader(Some("en".into()), fake_opts(&["--fake-protocol", "99"])),
        Arc::new(|| 16 * 1024),
        None,
        1,
        Profile::Desktop,
    );
    let (status, _, body) = send(
        &f_proto.app,
        transcribe_req(&[("model", "whisper:tiny")], &wav(0.1)),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(
        body.contains("99") && body.contains(&PROTOCOL_VERSION.to_string()),
        "expected both protocol numbers in Whisper mismatch error: {body}"
    );
}

/// Drop guard so the spawned `mirild` child is always terminated even on test panic.
struct ChildGuard(Option<std::process::Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn sigkill_mirild_ends_idle_runner_within_one_second() {
    use std::os::unix::fs::PermissionsExt;

    let root = std::env::temp_dir().join(format!("mirild-sigkill-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let cfg_home = root.join("config");
    let data_home = root.join("data");
    let run_dir = root.join("run");
    let bin_dir = root.join("bin");
    for d in [&cfg_home, &data_home, &run_dir, &bin_dir] {
        std::fs::create_dir_all(d).unwrap();
    }

    // Install sparse parakeet model in the isolated XDG_DATA_HOME.
    let registry = ModelRegistry::with_default_models();
    let _ = install_sparse_models(
        &data_home.join("miril").join("models"),
        &registry,
        &["parakeet:0.6b-v3"],
    );

    // Thin wrapper that execs the real debug runner in `--fake` mode so the
    // child PID IS `miril-runner-transcribe` inheriting mirild's stdin pipe directly.
    let real_runner = runner_bin_dir().join(TRANSCRIBE_RUNNER_BIN);
    let wrapper = bin_dir.join(TRANSCRIBE_RUNNER_BIN);
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nexec \"{}\" --fake \"$@\"\n",
            real_runner.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();

    // Pick a free loopback port.
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };

    let miril_cfg_dir = cfg_home.join("miril");
    std::fs::create_dir_all(&miril_cfg_dir).unwrap();
    std::fs::write(
        miril_cfg_dir.join("config.toml"),
        format!(
            "[asr]\nmodel = \"parakeet:0.6b-v3\"\n\n\
             [polish]\nbackend = \"none\"\n\n\
             [daemon]\nport = {port}\nkeep_alive = \"-1\"\n\
             runner_dir = \"{}\"\npreload = false\n",
            bin_dir.display()
        ),
    )
    .unwrap();

    let child = std::process::Command::new(env!("CARGO_BIN_EXE_mirild"))
        .args([
            "serve",
            "--profile",
            "desktop",
            "--bind",
            &format!("127.0.0.1:{port}"),
        ])
        .env("XDG_CONFIG_HOME", &cfg_home)
        .env("XDG_DATA_HOME", &data_home)
        .env("XDG_RUNTIME_DIR", &run_dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn mirild");
    let mut guard = ChildGuard(Some(child));

    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(5)))
        .build()
        .into();
    let base = format!("http://127.0.0.1:{port}");

    // Wait for mirild to listen.
    let ready_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if agent
            .get(format!("{base}/healthz"))
            .call()
            .is_ok_and(|r| r.status() == 200)
        {
            break;
        }
        assert!(
            Instant::now() < ready_deadline,
            "mirild did not become healthy in time"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    // Trigger runner spawn with one transcription request.
    let (ct, body) = multipart(&[("model", "parakeet:0.6b-v3")], &wav(0.1));
    let resp = agent
        .post(format!("{base}/v1/audio/transcriptions"))
        .header("Content-Type", &ct)
        .send(&body[..])
        .expect("transcribe request");
    assert_eq!(resp.status(), 200);

    // Inspect the idle runner's PID via /api/ps.
    let ps_text = agent
        .get(format!("{base}/api/ps"))
        .call()
        .unwrap()
        .into_body()
        .read_to_string()
        .unwrap();
    let ps: Value = serde_json::from_str(&ps_text).unwrap();
    let runner_pid = ps["models"][0]["pid"].as_u64().unwrap() as u32;
    assert!(pid_alive(runner_pid), "runner pid {runner_pid} not alive");

    // SIGKILL mirild (no graceful shutdown) and confirm the idle runner exits
    // within 1 s upon observing stdin EOF.
    let killed_at = Instant::now();
    {
        let child = guard.0.as_mut().unwrap();
        child.kill().expect("SIGKILL mirild");
        let _ = child.wait();
        guard.0 = None;
    }

    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline && pid_alive(runner_pid) {
        std::thread::sleep(Duration::from_millis(10));
    }
    let gone = !pid_alive(runner_pid);
    let elapsed = killed_at.elapsed();
    let _ = std::fs::remove_dir_all(&root);

    assert!(
        gone,
        "idle runner pid {runner_pid} survived > 1s after SIGKILL of mirild"
    );
    assert!(
        elapsed < Duration::from_secs(1),
        "runner took {elapsed:?} to exit after SIGKILL of mirild"
    );
}

#[tokio::test]
async fn dropped_write_never_corrupts_pipe_framing() {
    use miril_core::AudioBuffer;

    let registry = ModelRegistry::with_default_models();
    let info = registry.resolve("parakeet:0.6b-v3").unwrap();
    let opts = fake_opts(&[]);
    let runner = RunnerTranscriber::spawn(info, Path::new("/dev/null"), None, &opts)
        .await
        .expect("spawn fake runner");
    let pid = runner.info().pid;

    // 60 s of 16 kHz mono f32 PCM (~3.84 MB): large enough that dropping after
    // 0..=2 ms routinely interrupts the future mid-write.
    let big_pcm = vec![0.1f32; 60 * 16_000];
    let small_pcm = vec![0.25f32; 1600];

    for i in 0..40u64 {
        let drop_after = Duration::from_micros((i * 2_000) / 39);
        let _ = tokio::time::timeout(
            drop_after,
            runner.transcribe(AudioBuffer::new(big_pcm.clone()), None),
        )
        .await;

        let out = runner
            .transcribe(AudioBuffer::new(small_pcm.clone()), None)
            .await
            .unwrap_or_else(|e| panic!("iteration {i} failed after drop ({drop_after:?}): {e}"));
        assert_eq!(out.text, "fake: 1600 samples");
        assert_eq!(runner.info().pid, pid);
        assert!(runner.is_healthy());
        #[cfg(target_os = "linux")]
        assert!(pid_alive(pid), "runner pid {pid} died on iteration {i}");
    }
}

#[tokio::test]
async fn dropping_request_during_deadline_grace_still_kills_hung_runner() {
    use miril_core::AudioBuffer;

    let registry = ModelRegistry::with_default_models();
    let info = registry.resolve("parakeet:0.6b-v3").unwrap();
    let mut opts = fake_opts(&["--fake-delay-ms", "10000", "--fake-ignore-cancel"]);
    opts.deadline_base = Duration::from_millis(150);
    let runner = RunnerTranscriber::spawn(info, Path::new("/dev/null"), None, &opts)
        .await
        .expect("spawn fake runner");
    let pid = runner.info().pid;

    // 0.1 s audio + 150 ms deadline_base = 250 ms deadline. Drop the request
    // future 100 ms after the deadline (mid-grace); the spawned deadline task
    // must finish the grace wait and still kill the hung runner while `runner`
    // remains alive in scope.
    let drop_at = opts.deadline_base + Duration::from_millis(100) + Duration::from_millis(100);
    let dropped = tokio::time::timeout(
        drop_at,
        runner.transcribe(AudioBuffer::new(vec![0.0f32; 1600]), None),
    )
    .await;
    assert!(
        dropped.is_err(),
        "expected request future to still be in deadline grace when dropped"
    );

    #[cfg(target_os = "linux")]
    assert!(
        wait_until_exited(pid, Duration::from_secs(4)).await,
        "hung runner pid {pid} survived > 4s after dropping request during deadline grace"
    );
    // Give the kill_runner task a moment to finish updating `alive` if exit beat it.
    let health_deadline = Instant::now() + Duration::from_secs(1);
    while runner.is_healthy() && Instant::now() < health_deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !runner.is_healthy(),
        "runner still reports healthy after hung deadline kill"
    );
    drop(runner);
}

#[tokio::test]
async fn protocol_error_fails_pending_request_fast_and_kills_runner() {
    use miril_core::{AudioBuffer, MirilError};

    let registry = ModelRegistry::with_default_models();
    let info = registry.resolve("parakeet:0.6b-v3").unwrap();
    let opts = fake_opts(&["--fake-garbage-after", "1"]);
    let runner = RunnerTranscriber::spawn(info, Path::new("/dev/null"), None, &opts)
        .await
        .expect("spawn fake runner");
    let pid = runner.info().pid;

    let ok = runner
        .transcribe(AudioBuffer::new(vec![0.1f32; 1600]), None)
        .await
        .expect("first response should succeed");
    assert_eq!(ok.text, "fake: 1600 samples");

    let t0 = Instant::now();
    let err = runner
        .transcribe(AudioBuffer::new(vec![0.1f32; 1600]), None)
        .await
        .unwrap_err();
    let elapsed = t0.elapsed();
    assert!(
        matches!(err, MirilError::RunnerCrashed(_)),
        "expected RunnerCrashed, got {err:?}"
    );
    assert!(
        elapsed < Duration::from_secs(1),
        "protocol error took {elapsed:?} to fail request"
    );

    #[cfg(target_os = "linux")]
    assert!(
        wait_until_exited(pid, Duration::from_secs(1)).await,
        "runner pid {pid} remained alive after protocol error"
    );
    assert!(!runner.is_healthy());
}

#[tokio::test]
async fn dropping_runner_returns_immediately_and_exits_in_background() {
    use miril_core::AudioBuffer;

    let registry = ModelRegistry::with_default_models();
    let info = registry.resolve("parakeet:0.6b-v3").unwrap();
    let opts = fake_opts(&[]);
    let runner = RunnerTranscriber::spawn(info, Path::new("/dev/null"), None, &opts)
        .await
        .expect("spawn fake runner");
    let pid = runner.info().pid;

    let out = runner
        .transcribe(AudioBuffer::new(vec![0.1f32; 1600]), None)
        .await
        .expect("transcribe before drop");
    assert_eq!(out.text, "fake: 1600 samples");
    #[cfg(target_os = "linux")]
    assert!(pid_alive(pid));

    let t0 = Instant::now();
    drop(runner);
    let drop_elapsed = t0.elapsed();
    assert!(
        drop_elapsed < Duration::from_millis(5),
        "dropping RunnerTranscriber blocked for {drop_elapsed:?}"
    );

    #[cfg(target_os = "linux")]
    assert!(
        wait_until_exited(pid, Duration::from_secs(3)).await,
        "dropped runner pid {pid} did not exit within 3s"
    );
}

#[tokio::test]
async fn frozen_runner_blocked_write_times_out_and_kills_without_deadlock() {
    use miril_core::{AudioBuffer, MirilError};

    let registry = ModelRegistry::with_default_models();
    let info = registry.resolve("parakeet:0.6b-v3").unwrap();
    let mut opts = fake_opts(&["--fake-stop-reading"]);
    opts.deadline_base = Duration::from_millis(200);
    let runner = RunnerTranscriber::spawn(info, Path::new("/dev/null"), None, &opts)
        .await
        .expect("spawn fake runner");
    let pid = runner.info().pid;

    // 60 s of 16 kHz mono f32 PCM (~3.84 MB) exceeds the kernel pipe buffer so
    // the writer blocks holding the stdin mutex until the runner is killed.
    let big_pcm = vec![0.0f32; 60 * 16_000];
    let t0 = Instant::now();
    let err = runner
        .transcribe(AudioBuffer::new(big_pcm), None)
        .await
        .unwrap_err();
    let elapsed = t0.elapsed();

    assert!(
        matches!(err, MirilError::RunnerTimeout(_)),
        "expected RunnerTimeout, got {err:?}"
    );
    let max_wait = opts.deadline_base + Duration::from_secs(2) + Duration::from_secs(2);
    assert!(
        elapsed < max_wait,
        "frozen runner took {elapsed:?} (limit {max_wait:?})"
    );
    #[cfg(target_os = "linux")]
    assert!(
        wait_until_exited(pid, Duration::from_secs(2)).await,
        "frozen runner pid {pid} was not killed"
    );
    assert!(!runner.is_healthy());
}

#[tokio::test]
async fn stray_runner_stdout_does_not_corrupt_framing() {
    use miril_core::AudioBuffer;

    let registry = ModelRegistry::with_default_models();
    let info = registry.resolve("parakeet:0.6b-v3").unwrap();
    let opts = fake_opts(&["--fake-print-stdout"]);
    let runner = RunnerTranscriber::spawn(info, Path::new("/dev/null"), None, &opts)
        .await
        .expect("spawn fake runner");

    for samples in [1600usize, 3200, 8000] {
        let out = runner
            .transcribe(AudioBuffer::new(vec![0.1f32; samples]), None)
            .await
            .expect("transcription should succeed despite stray stdout");
        assert_eq!(out.text, format!("fake: {samples} samples"));
    }
}

#[tokio::test]
async fn deadline_keeps_runner_that_obeys_cancel_and_returns_grace_result() {
    use miril_core::{AudioBuffer, MirilError};

    let registry = ModelRegistry::with_default_models();
    let info = registry.resolve("parakeet:0.6b-v3").unwrap();

    // Runner obeys cancel: 1 s delay past a 250 ms deadline returns RunnerTimeout
    // without killing the runner, so the next request succeeds on the same pid.
    let mut opts = fake_opts(&["--fake-delay-ms", "1000"]);
    opts.deadline_base = Duration::from_millis(150);
    let runner = RunnerTranscriber::spawn(info, Path::new("/dev/null"), None, &opts)
        .await
        .expect("spawn fake runner");
    let pid = runner.info().pid;

    let err = runner
        .transcribe(AudioBuffer::new(vec![0.1f32; 1600]), None)
        .await
        .unwrap_err();
    assert!(
        matches!(err, MirilError::RunnerTimeout(_)),
        "expected RunnerTimeout, got {err:?}"
    );
    assert!(
        runner.is_healthy(),
        "runner obeying cancel should remain healthy"
    );
    #[cfg(target_os = "linux")]
    assert!(
        pid_alive(pid),
        "runner pid {pid} was killed despite obeying cancel"
    );

    // Next request has 3 s of audio (deadline = 3.15 s > 1 s delay) and must
    // succeed on the exact same runner pid.
    let ok = runner
        .transcribe(AudioBuffer::new(vec![0.1f32; 3 * 16_000]), None)
        .await
        .expect("subsequent request on surviving runner should succeed");
    assert_eq!(ok.text, "fake: 48000 samples");
    assert_eq!(runner.info().pid, pid);
    assert!(runner.is_healthy());
    #[cfg(target_os = "linux")]
    assert!(pid_alive(pid));

    // A real result arriving during the 2 s grace window is returned instead of
    // being discarded, and the runner stays alive.
    let mut grace_opts = fake_opts(&["--fake-delay-ms", "500", "--fake-ignore-cancel"]);
    grace_opts.deadline_base = Duration::from_millis(150);
    let grace_runner = RunnerTranscriber::spawn(info, Path::new("/dev/null"), None, &grace_opts)
        .await
        .expect("spawn grace fake runner");
    let grace_pid = grace_runner.info().pid;
    let out = grace_runner
        .transcribe(AudioBuffer::new(vec![0.1f32; 1600]), None)
        .await
        .expect("result arriving within 2s grace should be returned");
    assert_eq!(out.text, "fake: 1600 samples");
    assert!(grace_runner.is_healthy());
    #[cfg(target_os = "linux")]
    assert!(pid_alive(grace_pid));
}

#[tokio::test]
async fn compute_thread_panic_exits_runner_fast_with_panic_message() {
    use miril_core::{AudioBuffer, MirilError};

    let registry = ModelRegistry::with_default_models();
    let info = registry.resolve("parakeet:0.6b-v3").unwrap();
    let opts = fake_opts(&["--fake-panic-after", "1"]);
    let runner = RunnerTranscriber::spawn(info, Path::new("/dev/null"), None, &opts)
        .await
        .expect("spawn fake runner");
    let pid = runner.info().pid;

    let ok = runner
        .transcribe(AudioBuffer::new(vec![0.1f32; 1600]), None)
        .await
        .expect("first request before panic should succeed");
    assert_eq!(ok.text, "fake: 1600 samples");

    let t0 = Instant::now();
    let err = runner
        .transcribe(AudioBuffer::new(vec![0.1f32; 1600]), None)
        .await
        .unwrap_err();
    let elapsed = t0.elapsed();

    match err {
        MirilError::RunnerCrashed(msg) => {
            assert!(
                msg.contains("deliberate panic"),
                "expected panic message in RunnerCrashed error, got: {msg}"
            );
        }
        other => panic!("expected RunnerCrashed, got {other:?}"),
    }
    assert!(
        elapsed < Duration::from_secs(1),
        "compute-thread panic took {elapsed:?} to fail request"
    );
    #[cfg(target_os = "linux")]
    assert!(
        wait_until_exited(pid, Duration::from_secs(1)).await,
        "runner pid {pid} survived compute-thread panic"
    );
    assert!(!runner.is_healthy());
}

#[tokio::test]
#[ignore = "IPC micro-benchmark: prints p50/p90 for 10 s PCM (640 KB) over 200 round trips"]
async fn ipc_microbenchmark_10s_pcm_200_round_trips() {
    use miril_core::AudioBuffer;
    use miril_core::timing::percentile;

    let registry = ModelRegistry::with_default_models();
    let info = registry.resolve("parakeet:0.6b-v3").unwrap();
    let opts = fake_opts(&[]);
    let runner = RunnerTranscriber::spawn(info, Path::new("/dev/null"), None, &opts)
        .await
        .expect("spawn fake runner");

    // 10 s of 16 kHz mono f32 PCM = 160,000 samples = 640,000 bytes.
    let pcm: Vec<f32> = (0..160_000)
        .map(|i| ((i % 256) as f32 - 128.0) / 128.0)
        .collect();

    // Warm up pipes and allocator.
    for _ in 0..10 {
        let out = runner
            .transcribe(AudioBuffer::new(pcm.clone()), None)
            .await
            .expect("warm-up transcribe");
        assert_eq!(out.text, "fake: 160000 samples");
    }

    let mut durations_ms = Vec::with_capacity(200);
    for _ in 0..200 {
        let buf = AudioBuffer::new(pcm.clone());
        let t0 = Instant::now();
        let out = runner.transcribe(buf, None).await.expect("ipc transcribe");
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(out.text, "fake: 160000 samples");
        durations_ms.push(elapsed_ms);
    }

    durations_ms.sort_by(f64::total_cmp);
    println!(
        "IPC micro-benchmark (10 s PCM = 640 KB, 200 round trips, fake runner, debug build): \
         min={:.2} ms, p50={:.2} ms, p90={:.2} ms, p95={:.2} ms, max={:.2} ms",
        durations_ms[0],
        percentile(&durations_ms, 50.0),
        percentile(&durations_ms, 90.0),
        percentile(&durations_ms, 95.0),
        durations_ms[durations_ms.len() - 1],
    );
}
