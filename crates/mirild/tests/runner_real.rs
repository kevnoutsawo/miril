//! Ignored real-model tests requiring already-pulled `parakeet:0.6b-v3` or
//! `whisper:tiny` weights. Run explicitly with:
//!
//! ```sh
//! cargo test --release -p mirild --test runner_real -- --ignored --nocapture
//! ```

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use miril_core::capability::Transcribe;
use miril_core::config::RoutingConfig;
use miril_models::{DownloadManager, HardwareProfiler, ModelRegistry};
use mirild::runner::{RunnerSpawnOptions, RunnerTranscriber, TRANSCRIBE_RUNNER_BIN};
use mirild::scheduler::Scheduler;
use mirild::security::Security;
use mirild::serve::model_loader;
use mirild::{AppState, Profile, router};
use serde_json::Value;
use tower::ServiceExt;

const EN_TEXT: &str = "Hello, this is a local speech recognition benchmark for the transcription engine. \
     The quick brown fox jumps over the lazy dog near the river on a clear autumn morning.";

const FR_TEXT: &str = "Bonjour, ceci est un test de reconnaissance vocale locale pour le moteur de transcription. \
     La maison bleue se trouve dans le jardin sur la colline verte.";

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
        "expected runner binary at {} — run `cargo build --release -p miril-runner-transcribe`",
        runner.display()
    );
    dir
}

/// Resolve a test WAV from an environment override or synthesize one with the
/// system `libespeak-ng.so.1` into `fallback_path`.
fn prepare_sample(env_var: &str, voice: &str, text: &str, fallback_path: &Path) -> PathBuf {
    if let Ok(path) = std::env::var(env_var) {
        let p = PathBuf::from(path);
        assert!(
            p.is_file(),
            "{env_var} points to missing file: {}",
            p.display()
        );
        return p;
    }

    let script = r#"
import ctypes, subprocess, sys, wave

voice, text, out_path = sys.argv[1], sys.argv[2], sys.argv[3]
lib = ctypes.CDLL("/lib/x86_64-linux-gnu/libespeak-ng.so.1")
CB = ctypes.CFUNCTYPE(ctypes.c_int, ctypes.POINTER(ctypes.c_int16), ctypes.c_int, ctypes.c_void_p)
lib.espeak_Initialize.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.c_char_p, ctypes.c_int]
lib.espeak_Initialize.restype = ctypes.c_int
lib.espeak_SetSynthCallback.argtypes = [CB]
lib.espeak_SetParameter.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.c_int]
lib.espeak_SetVoiceByName.argtypes = [ctypes.c_char_p]
lib.espeak_Synth.argtypes = [
    ctypes.c_char_p, ctypes.c_size_t, ctypes.c_uint, ctypes.c_int,
    ctypes.c_uint, ctypes.c_uint, ctypes.POINTER(ctypes.c_uint), ctypes.c_void_p,
]
sr = lib.espeak_Initialize(1, 0, None, 0)
assert sr > 0
chunks = []
@CB
def cb(ptr, n, _):
    if ptr and n > 0:
        chunks.append(ctypes.string_at(ptr, n * 2))
    return 0
lib.espeak_SetSynthCallback(cb)
lib.espeak_SetParameter(1, 145, 0)  # espeakRATE = 145 wpm for clear articulation
assert lib.espeak_SetVoiceByName(voice.encode()) == 0
data = text.encode("utf-8")
assert lib.espeak_Synth(data, len(data) + 1, 0, 1, 0, 1 | 0x1000, None, None) == 0
lib.espeak_Synchronize()
raw = out_path + ".raw.wav"
with wave.open(raw, "wb") as wf:
    wf.setnchannels(1)
    wf.setsampwidth(2)
    wf.setframerate(sr)
    wf.writeframes(b"".join(chunks))
subprocess.run(["sox", raw, "-r", "16000", "-c", "1", "-b", "16", out_path], check=True)
"#;

    let status = Command::new("python3")
        .args(["-c", script, voice, text])
        .arg(fallback_path)
        .status()
        .unwrap_or_else(|e| {
            panic!(
                "failed to synthesize {voice} WAV (set {env_var} to supply a WAV file directly): {e}"
            )
        });
    assert!(
        status.success(),
        "failed to synthesize {voice} WAV (set {env_var} to supply a WAV file directly)"
    );
    fallback_path.to_path_buf()
}

#[tokio::test]
#[ignore = "pulls/uses real parakeet:0.6b-v3 (~740 MB) to transcribe English and French speech"]
async fn parakeet_transcribes_english_and_french_samples() {
    let registry = ModelRegistry::with_default_models();
    let info = registry.resolve("parakeet:0.6b-v3").unwrap();
    let dm = DownloadManager::with_default_dir().expect("default model dir");
    if !dm.is_downloaded(info) {
        dm.download(info, None).expect("pull parakeet:0.6b-v3");
    }
    let model_path = dm.model_path(info);

    let tmp = std::env::temp_dir().join(format!("miril-real-test-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let en_wav = prepare_sample("MIRIL_TEST_EN_WAV", "en-us", EN_TEXT, &tmp.join("en.wav"));
    let fr_wav = prepare_sample("MIRIL_TEST_FR_WAV", "fr", FR_TEXT, &tmp.join("fr.wav"));

    let hw = HardwareProfiler::detect();
    let threads = if hw.physical_cores > 0 {
        hw.physical_cores
    } else {
        (hw.cpu_cores / 2).max(1)
    };
    let opts = RunnerSpawnOptions {
        runner_dir: Some(runner_bin_dir()),
        threads,
        backend: "cpu".into(),
        ..Default::default()
    };

    let runner = RunnerTranscriber::spawn(info, &model_path, None, &opts)
        .await
        .expect("spawn parakeet runner");
    assert_eq!(runner.ready_info().backend, "cpu");
    assert!(!runner.ready_info().can_force_language);

    let en_audio = miril_audio::load_wav(&en_wav).expect("load en.wav");
    let en_out = runner
        .transcribe(en_audio, None)
        .await
        .expect("transcribe English");
    let en_lower = en_out.text.to_lowercase();
    println!(
        "EN transcript (lang={:?}, timings={:?}): {}",
        en_out.language, en_out.timings, en_out.text
    );
    for word in ["speech", "recognition", "quick", "brown", "fox", "river"] {
        assert!(
            en_lower.contains(word),
            "expected English word '{word}' in transcript: {:?}",
            en_out.text
        );
    }
    let en_timings = en_out.timings.expect("runner timings");
    assert!(en_timings.mel_ms > 0.0 && en_timings.encode_ms > 0.0 && en_timings.decode_ms > 0.0);
    // Note: transcribe-cpp 0.6.0 does not populate `detected_language` for Parakeet TDT
    // (it transcribes 25 European languages implicitly without a language-ID head).
    // Assert exact code whenever the model reports one.
    if !en_out.language.is_empty() {
        assert_eq!(en_out.language, "en");
    }

    let fr_audio = miril_audio::load_wav(&fr_wav).expect("load fr.wav");
    let fr_out = runner
        .transcribe(fr_audio.clone(), None)
        .await
        .expect("transcribe French");
    let fr_lower = fr_out.text.to_lowercase();
    println!(
        "FR transcript (lang={:?}, timings={:?}): {}",
        fr_out.language, fr_out.timings, fr_out.text
    );
    for word in [
        "bonjour",
        "reconnaissance",
        "vocale",
        "transcription",
        "maison",
        "jardin",
    ] {
        assert!(
            fr_lower.contains(word),
            "expected French word '{word}' in transcript: {:?}",
            fr_out.text
        );
    }
    if !fr_out.language.is_empty() {
        assert_eq!(fr_out.language, "fr");
    }

    // Passing a listed language hint succeeds without breaking transcription.
    let fr_hint = runner
        .transcribe(fr_audio, Some("fr".into()))
        .await
        .expect("transcribe French with language hint");
    assert!(fr_hint.text.to_lowercase().contains("bonjour"));

    drop(runner);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
#[ignore = "uses already-installed whisper:tiny .bin weights through mirild HTTP API"]
async fn whisper_transcribes_speech_via_api_with_runner_metadata() {
    let registry = ModelRegistry::with_default_models();
    let info = registry.resolve("whisper:tiny").unwrap();
    let dm = DownloadManager::with_default_dir().expect("default model dir");
    assert!(
        dm.is_downloaded(info),
        "whisper:tiny must already be installed in {} (no automatic download)",
        dm.model_path(info).display()
    );

    let wav_path = std::env::var("MIRIL_TEST_WHISPER_WAV")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/usr/share/sounds/speech-dispatcher/dummy-message.wav"));
    assert!(
        wav_path.is_file(),
        "speech WAV fixture not found at {}",
        wav_path.display()
    );
    let wav_bytes = std::fs::read(&wav_path).expect("read speech WAV");

    let hw = HardwareProfiler::detect();
    let threads = if hw.physical_cores > 0 {
        hw.physical_cores
    } else {
        (hw.cpu_cores / 2).max(1)
    };
    let opts = RunnerSpawnOptions {
        runner_dir: Some(runner_bin_dir()),
        threads,
        backend: "cpu".into(),
        ..Default::default()
    };

    let state = Arc::new(AppState {
        profile: Profile::Desktop,
        registry,
        downloads: dm,
        hw,
        scheduler: Scheduler::new(
            model_loader(Some("en".into()), opts),
            Arc::new(HardwareProfiler::available_ram_mb),
            0,
            None,
            1,
        ),
        routing: RoutingConfig::default(),
        preferred_asr: "whisper:tiny".into(),
        cloud_asr: None,
        chat: None,
        pulls: Default::default(),
        max_upload_bytes: 25 * 1024 * 1024,
        security: Security::new(&[], &[]),
    });
    let app = router(state.clone());

    let boundary = "WhIsPeRrEaLbOuNdArY";
    let make_req = |fields: &[(&str, &str)]| {
        let mut body = Vec::new();
        for (k, v) in fields {
            body.extend(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n"
                )
                .as_bytes(),
            );
        }
        body.extend(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"speech.wav\"\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend(&wav_bytes);
        body.extend(format!("\r\n--{boundary}--\r\n").as_bytes());
        Request::post("/v1/audio/transcriptions")
            .header(header::HOST, "127.0.0.1:7341")
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(body))
            .unwrap()
    };

    // 1. Auto-detect language via verbose_json.
    let resp = app
        .clone()
        .oneshot(make_req(&[
            ("model", "whisper:tiny"),
            ("language", "auto"),
            ("response_format", "verbose_json"),
        ]))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let timing = resp.headers()["server-timing"]
        .to_str()
        .unwrap()
        .to_string();
    let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let v: Value = serde_json::from_slice(&body).unwrap();
    println!("Whisper API verbose_json (auto): {v}");
    println!("Whisper Server-Timing: {timing}");

    let lower = v["text"].as_str().unwrap().to_lowercase();
    for expected in ["dummy", "output", "module", "working"] {
        assert!(
            lower.contains(expected),
            "expected '{expected}' in Whisper transcript: {v}"
        );
    }
    assert_eq!(v["language"], "en");
    assert_eq!(v["model"], "whisper:tiny");
    assert!(!v["segments"].as_array().unwrap().is_empty());
    for stage in ["load", "queue", "ipc", "mel", "encode", "decode", "asr"] {
        assert!(
            timing.contains(&format!("{stage};dur=")),
            "missing '{stage}' in Server-Timing: {timing}"
        );
    }

    // 2. Verify /api/ps exposes runner PID and residency metadata.
    let ps_resp = app
        .clone()
        .oneshot(
            Request::get("/api/ps")
                .header(header::HOST, "127.0.0.1:7341")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ps_resp.status(), StatusCode::OK);
    let ps_body = to_bytes(ps_resp.into_body(), usize::MAX).await.unwrap();
    let ps: Value = serde_json::from_slice(&ps_body).unwrap();
    println!("Whisper /api/ps: {ps}");
    let entry = &ps["models"][0];
    assert_eq!(entry["name"], "whisper:tiny");
    assert_eq!(entry["backend"], "cpu");
    let pid = entry["pid"].as_u64().unwrap();
    assert!(pid > 0);
    assert!(entry["threads"].as_u64().unwrap() > 0);

    // 3. Second request (default configured language) reuses the same runner PID.
    let resp2 = app
        .clone()
        .oneshot(make_req(&[
            ("model", "whisper:tiny"),
            ("response_format", "verbose_json"),
        ]))
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    let body2 = to_bytes(resp2.into_body(), usize::MAX).await.unwrap();
    let v2: Value = serde_json::from_slice(&body2).unwrap();
    assert_eq!(v2["language"], "en");
    let ps_resp2 = app
        .clone()
        .oneshot(
            Request::get("/api/ps")
                .header(header::HOST, "127.0.0.1:7341")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let ps2: Value =
        serde_json::from_slice(&to_bytes(ps_resp2.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(ps2["models"][0]["pid"].as_u64().unwrap(), pid);

    // 4. Runtime-unsupported language for 99-language whisper:tiny (`yue`) returns 400.
    let bad_resp = app
        .clone()
        .oneshot(make_req(&[("model", "whisper:tiny"), ("language", "yue")]))
        .await
        .unwrap();
    assert_eq!(
        bad_resp.status(),
        StatusCode::BAD_REQUEST,
        "whisper:tiny (99 langs) should reject 'yue' with 400"
    );

    state.scheduler.unload("whisper:tiny");
}
