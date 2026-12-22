//! Router-level tests with a fake transcription engine (no model download,
//! no network): security guard, body limits, routing errors, response
//! shapes, SSE, and the model-management endpoints.

use std::path::Path;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use miril_core::capability::{
    BoxFuture, Capability, CostHint, Provider, ProviderDescriptor, RoutePolicy, Transcribe,
    TranscribeSession,
};
use miril_core::config::RoutingConfig;
use miril_core::{AudioBuffer, MirilError, Transcription, TranscriptionSegment};
use miril_models::{DownloadManager, HardwareProfile, ModelInfo, ModelRegistry};
use miril_polish::{PassthroughBackend, PolishChat, PolishContext};
use mirild::scheduler::{Loader, Scheduler};
use mirild::security::Security;
use mirild::{AppState, POLISH_MODEL, Profile, router};
use serde_json::Value;
use tower::ServiceExt;

struct FakeAsr(ProviderDescriptor);

impl Provider for FakeAsr {
    fn descriptor(&self) -> &ProviderDescriptor {
        &self.0
    }
}

impl Transcribe for FakeAsr {
    fn transcribe(
        &self,
        audio: AudioBuffer,
        language: Option<String>,
    ) -> BoxFuture<'_, Result<Transcription, MirilError>> {
        Box::pin(async move {
            Ok(Transcription {
                text: " hello world".into(),
                language: language.unwrap_or_else(|| "en".into()),
                segments: vec![TranscriptionSegment {
                    start: 0.0,
                    end: audio.duration_secs(),
                    text: " hello world".into(),
                }],
                audio_duration_secs: audio.duration_secs(),
                timings: None,
            })
        })
    }
    fn start_session(&self) -> TranscribeSession {
        unimplemented!()
    }
}

struct Fixture {
    app: axum::Router,
    state: Arc<AppState>,
    dir: std::path::PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// whisper:tiny "installed" as a sparse file of the manifest's exact size.
fn fixture(name: &str) -> Fixture {
    let dir = std::env::temp_dir().join(format!("mirild-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let registry = ModelRegistry::with_default_models();
    let downloads = DownloadManager::new(dir.clone());
    let tiny = registry.resolve("whisper:tiny").unwrap();
    let path = downloads.model_path(tiny);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::File::create(&path)
        .unwrap()
        .set_len(tiny.size_bytes)
        .unwrap();

    let loader: Loader = Arc::new(|info: &ModelInfo, _: &Path| {
        Ok(Arc::new(FakeAsr(ProviderDescriptor {
            id: info.reference.clone(),
            capabilities: vec![Capability::Transcribe],
            streaming: false,
            local: true,
            cost_hint: CostHint::Free,
        })) as Arc<dyn Transcribe>)
    });
    let chat = PolishChat::new(
        Arc::new(PassthroughBackend::new()),
        PolishContext::default(),
        true,
        CostHint::Free,
    )
    .with_id(POLISH_MODEL);
    let state = Arc::new(AppState {
        profile: Profile::Desktop,
        registry,
        downloads,
        hw: HardwareProfile::default(),
        scheduler: Scheduler::new(loader, Arc::new(|| 1 << 20), 0, None, 1),
        routing: RoutingConfig::default(),
        preferred_asr: "whisper-tiny".into(),
        cloud_asr: None,
        chat: Some(Arc::new(chat)),
        pulls: Default::default(),
        max_upload_bytes: 64 * 1024,
        security: Security::new(&[], &["http://localhost:5173".into()]),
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

fn multipart(fields: &[(&str, &str)], file: Option<&[u8]>) -> (String, Vec<u8>) {
    let b = "XbOuNdArY";
    let mut body = Vec::new();
    for (k, v) in fields {
        body.extend(
            format!("--{b}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n")
                .as_bytes(),
        );
    }
    if let Some(f) = file {
        body.extend(
            format!(
                "--{b}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend(f);
        body.extend(b"\r\n");
    }
    body.extend(format!("--{b}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={b}"), body)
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

fn get(uri: &str) -> Request<Body> {
    Request::get(uri)
        .header(header::HOST, "127.0.0.1:7341")
        .body(Body::empty())
        .unwrap()
}

fn post_json(uri: &str, json: Value) -> Request<Body> {
    Request::post(uri)
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json.to_string()))
        .unwrap()
}

fn transcribe_req(fields: &[(&str, &str)], file: Option<&[u8]>) -> Request<Body> {
    let (ct, body) = multipart(fields, file);
    Request::post("/v1/audio/transcriptions")
        .header(header::HOST, "localhost:7341")
        .header(header::CONTENT_TYPE, ct)
        .body(Body::from(body))
        .unwrap()
}

#[tokio::test]
async fn host_guard_blocks_dns_rebinding() {
    let f = fixture("host");
    assert_eq!(send(&f.app, get("/healthz")).await.0, StatusCode::OK);
    for host in ["evil.com", "localhost.evil.com", "127.0.0.1.nip.io:7341"] {
        let req = Request::get("/healthz")
            .header(header::HOST, host)
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&f.app, req).await.0, StatusCode::FORBIDDEN, "{host}");
    }
    let no_host = Request::get("/healthz").body(Body::empty()).unwrap();
    assert_eq!(send(&f.app, no_host).await.0, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn cross_origin_requests_are_refused_unless_allowlisted() {
    let f = fixture("cors");
    // A "simple" multipart POST from a web page: refused before any work.
    let mut req = transcribe_req(&[], Some(&wav(0.2)));
    req.headers_mut()
        .insert(header::ORIGIN, "https://evil.example".parse().unwrap());
    assert_eq!(send(&f.app, req).await.0, StatusCode::FORBIDDEN);

    let mut req = get("/v1/models");
    req.headers_mut()
        .insert(header::ORIGIN, "http://localhost:5173".parse().unwrap());
    let (status, headers, _) = send(&f.app, req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "http://localhost:5173"
    );

    let preflight = Request::options("/v1/chat/completions")
        .header(header::HOST, "localhost")
        .header(header::ORIGIN, "http://localhost:5173")
        .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
        .body(Body::empty())
        .unwrap();
    let (status, headers, _) = send(&f.app, preflight).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(
        headers[header::ACCESS_CONTROL_ALLOW_METHODS]
            .to_str()
            .unwrap()
            .contains("POST")
    );
}

#[tokio::test]
async fn transcription_formats_and_timing() {
    let f = fixture("asr");
    let audio = wav(1.0);
    let (status, headers, body) = send(
        &f.app,
        transcribe_req(&[("model", "whisper-1")], Some(&audio)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["text"],
        "hello world"
    );
    assert!(
        headers["server-timing"]
            .to_str()
            .unwrap()
            .contains("asr;dur=")
    );

    let (_, _, text) = send(
        &f.app,
        transcribe_req(&[("response_format", "text")], Some(&audio)),
    )
    .await;
    assert_eq!(text, "hello world");

    let (_, _, body) = send(
        &f.app,
        transcribe_req(
            &[
                ("model", "whisper:tiny"),
                ("response_format", "verbose_json"),
            ],
            Some(&audio),
        ),
    )
    .await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["model"], "whisper:tiny");
    assert_eq!(v["language"], "en"); // config default
    assert!((v["duration"].as_f64().unwrap() - 1.0).abs() < 0.01);
    assert_eq!(v["segments"][0]["text"], "hello world");

    // Request language reaches the provider.
    let (_, _, body) = send(
        &f.app,
        transcribe_req(
            &[("language", "FR"), ("response_format", "verbose_json")],
            Some(&audio),
        ),
    )
    .await;
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["language"],
        "fr"
    );

    // Loaded and reported by /api/ps, kept (default keep_alive = forever here).
    let (_, _, ps) = send(&f.app, get("/api/ps")).await;
    let ps: Value = serde_json::from_str(&ps).unwrap();
    assert_eq!(ps["models"][0]["name"], "whisper:tiny");
    assert!(ps["models"][0]["expires_at"].is_null());
}

#[tokio::test]
async fn transcription_request_errors() {
    let f = fixture("asr-err");
    let audio = wav(0.2);
    type Case<'a> = (
        &'a [(&'a str, &'a str)],
        Option<&'a [u8]>,
        StatusCode,
        &'a str,
    );
    let cases: [Case; 8] = [
        (
            &[("language", "klingon")],
            Some(&audio),
            StatusCode::BAD_REQUEST,
            "language",
        ),
        (
            &[("response_format", "srt")],
            Some(&audio),
            StatusCode::BAD_REQUEST,
            "not supported",
        ),
        (&[], None, StatusCode::BAD_REQUEST, "missing 'file'"),
        (
            &[],
            Some(b"ID3 mp3 bytes"),
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "WAV",
        ),
        (
            &[("model", "whisper:base")],
            Some(&audio),
            StatusCode::NOT_FOUND,
            "not pulled",
        ),
        (
            &[("model", "openai-whisper-api")],
            Some(&audio),
            StatusCode::NOT_FOUND,
            "not available",
        ),
        (
            &[("model", "llama3.2:1b")],
            Some(&audio),
            StatusCode::BAD_REQUEST,
            "not a transcription",
        ),
        (
            &[("keep_alive", "soon")],
            Some(&audio),
            StatusCode::BAD_REQUEST,
            "keep_alive",
        ),
    ];
    for (fields, file, want, msg) in cases {
        let (status, _, body) = send(&f.app, transcribe_req(fields, file)).await;
        assert_eq!(status, want, "{fields:?}: {body}");
        assert!(body.contains(msg), "{fields:?}: {body}");
        // OpenAI error envelope.
        assert!(serde_json::from_str::<Value>(&body).unwrap()["error"]["message"].is_string());
    }
}

#[tokio::test]
async fn body_limits() {
    let f = fixture("limits");
    let big = vec![0u8; 100 * 1024]; // over the fixture's 64 KiB upload cap
    let (status, _, _) = send(&f.app, transcribe_req(&[], Some(&big))).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);

    let huge = "x".repeat(2 * 1024 * 1024); // over the 1 MiB JSON cap
    let req = post_json(
        "/v1/chat/completions",
        serde_json::json!({"model": POLISH_MODEL, "messages": [{"role": "user", "content": huge}]}),
    );
    assert_eq!(send(&f.app, req).await.0, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn chat_completions_plain_and_sse() {
    let f = fixture("chat");
    let body = |stream: bool, model: &str| {
        serde_json::json!({
            "model": model, "stream": stream,
            "messages": [{"role": "system", "content": "be terse"}, {"role": "user", "content": "um hello there"}],
        })
    };
    let (status, _, resp) = send(
        &f.app,
        post_json("/v1/chat/completions", body(false, POLISH_MODEL)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    let v: Value = serde_json::from_str(&resp).unwrap();
    assert_eq!(v["choices"][0]["message"]["content"], "um hello there");
    assert_eq!(v["object"], "chat.completion");

    let (status, headers, sse) = send(
        &f.app,
        post_json("/v1/chat/completions", body(true, POLISH_MODEL)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    let events: Vec<&str> = sse
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .collect();
    assert_eq!(events.last(), Some(&"[DONE]"));
    let first: Value = serde_json::from_str(events[0]).unwrap();
    assert_eq!(first["choices"][0]["delta"]["role"], "assistant");
    assert_eq!(first["choices"][0]["delta"]["content"], "um hello there");
    let finish: Value = serde_json::from_str(events[events.len() - 2]).unwrap();
    assert_eq!(finish["choices"][0]["finish_reason"], "stop");

    let (status, _, resp) = send(
        &f.app,
        post_json("/v1/chat/completions", body(false, "llama3.2:1b")),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{resp}");
    let (status, _, _) = send(
        &f.app,
        post_json("/v1/chat/completions", body(false, "gpt-4o")),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let bad = post_json(
        "/v1/chat/completions",
        serde_json::json!({"model": POLISH_MODEL}),
    );
    assert_eq!(send(&f.app, bad).await.0, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn routing_policy_is_enforced_per_capability() {
    let f = fixture("policy");
    let state = Arc::new(AppState {
        routing: RoutingConfig {
            transcribe: RoutePolicy::Cloud,
            chat: RoutePolicy::Cloud,
        },
        registry: ModelRegistry::with_default_models(),
        downloads: DownloadManager::new(f.dir.clone()),
        scheduler: f.state.scheduler.clone(),
        chat: f.state.chat.clone(),
        security: f.state.security.clone(),
        preferred_asr: String::new(),
        pulls: Default::default(),
        hw: HardwareProfile::default(),
        cloud_asr: None,
        profile: Profile::Desktop,
        max_upload_bytes: 1 << 20,
    });
    let app = router(state);
    // Cloud-only policy, local model named explicitly: refused, not substituted.
    let (status, _, body) = send(
        &app,
        transcribe_req(&[("model", "whisper:tiny")], Some(&wav(0.2))),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, _, _) = send(&app, transcribe_req(&[], Some(&wav(0.2)))).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let req = post_json(
        "/v1/chat/completions",
        serde_json::json!({"model": POLISH_MODEL, "messages": [{"role": "user", "content": "x"}]}),
    );
    assert_eq!(send(&app, req).await.0, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn model_management() {
    let f = fixture("models");
    let (_, _, models) = send(&f.app, get("/v1/models")).await;
    let ids: Vec<String> = serde_json::from_str::<Value>(&models).unwrap()["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ids, ["whisper:tiny", POLISH_MODEL]);

    // Load it, then delete: unloaded and file removed.
    send(&f.app, transcribe_req(&[], Some(&wav(0.2)))).await;
    assert_eq!(f.state.scheduler.resident().len(), 1);
    let del = |m: &str| {
        Request::delete("/api/delete")
            .header(header::HOST, "localhost")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::json!({ "model": m }).to_string()))
            .unwrap()
    };
    // Another process (e.g. `mirild pull`) holding a model's flock -> 409.
    let hold = |r: &str| {
        let path = f
            .state
            .downloads
            .model_path(f.state.registry.resolve(r).unwrap());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut lock_path = path.into_os_string();
        lock_path.push(".lock");
        let held = std::fs::File::create(lock_path).unwrap();
        held.try_lock().unwrap();
        held
    };
    let held = hold("whisper:tiny");
    assert_eq!(
        send(&f.app, del("whisper:tiny")).await.0,
        StatusCode::CONFLICT
    );
    drop(held);
    let held = hold("whisper:base"); // lock is taken before any network I/O
    let (status, _, _) = send(
        &f.app,
        post_json(
            "/api/pull",
            serde_json::json!({"model": "whisper:base", "stream": false}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    drop(held);
    assert_eq!(send(&f.app, del("whisper:tiny")).await.0, StatusCode::OK);
    assert!(f.state.scheduler.resident().is_empty());
    let tiny = f.state.registry.resolve("whisper:tiny").unwrap();
    assert!(!f.state.downloads.model_path(tiny).exists());
    let (status, _, body) = send(&f.app, del("whisper:tiny")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(serde_json::from_str::<Value>(&body).unwrap()["error"].is_string()); // Ollama shape

    // Ollama-style `curl -d '{...}'`: no JSON Content-Type, still parsed.
    let no_ctype = Request::post("/api/pull")
        .header(header::HOST, "localhost")
        .body(Body::from(r#"{"model":"nope:1"}"#))
        .unwrap();
    let (status, _, _) = send(&f.app, no_ctype).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // A pull already in flight is refused (no network touched).
    f.state.pulls.lock().unwrap().insert("whisper:base".into());
    let (status, _, _) = send(
        &f.app,
        post_json("/api/pull", serde_json::json!({"model": "whisper:base"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn every_documented_route_is_served() {
    let f = fixture("routes");
    for (method, path) in mirild::openapi::ROUTES {
        let req = Request::builder()
            .method(method.to_uppercase().as_str())
            .uri(*path)
            .header(header::HOST, "localhost")
            .body(Body::empty())
            .unwrap();
        let status = send(&f.app, req).await.0;
        assert!(
            status != StatusCode::NOT_FOUND && status != StatusCode::METHOD_NOT_ALLOWED,
            "{method} {path} -> {status}"
        );
    }
    let (_, _, doc) = send(&f.app, get("/openapi.json")).await;
    assert_eq!(
        serde_json::from_str::<Value>(&doc).unwrap()["openapi"],
        "3.1.0"
    );
}
