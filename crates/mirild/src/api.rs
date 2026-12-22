//! HTTP handlers: OpenAI-compatible `/v1/*`, Ollama-style `/api/*`, `/healthz`.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::multipart::MultipartError;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Multipart, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use miril_core::capability::{
    Capability, ChatMessage, ChatRole, CostHint, ProviderDescriptor, RoutePolicy, Transcribe,
};
use miril_core::{MirilError, Transcription};
use miril_models::{ModelInfo, ModelKind};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::scheduler::{KeepAlive, Lease, Priority, SchedError, parse_keep_alive};
use crate::{AppState, POLISH_MODEL, RouteError, route};

type St = State<Arc<AppState>>;

// ── Errors ───────────────────────────────────────────────────────────

/// An error response: OpenAI shape (`{"error":{"message","type"}}`) on
/// `/v1`, Ollama shape (`{"error":"..."}`) on `/api`.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    message: String,
    kind: &'static str,
    ollama: bool,
}

impl ApiError {
    fn new(status: StatusCode, kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            kind,
            ollama: false,
        }
    }
    fn bad_request(m: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_request_error", m)
    }
    fn not_found(m: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "model_not_found", m)
    }
    fn internal(m: impl std::fmt::Display) -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            m.to_string(),
        )
    }
    fn ollama(mut self) -> Self {
        self.ollama = true;
        self
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = if self.ollama {
            json!({ "error": self.message })
        } else {
            json!({ "error": { "message": self.message, "type": self.kind } })
        };
        (self.status, Json(body)).into_response()
    }
}

impl From<RouteError> for ApiError {
    fn from(e: RouteError) -> Self {
        let policy = |p: RoutePolicy| serde_json::to_value(p).unwrap_or_default();
        match e {
            RouteError::NotFound(id) => ApiError::not_found(format!(
                "model '{id}' is not available — see GET /v1/models"
            )),
            RouteError::Denied { id, policy: p } => ApiError::new(
                StatusCode::FORBIDDEN,
                "policy_denied",
                format!(
                    "model '{id}' is not allowed by routing policy {} (set [daemon.routing] in config.toml)",
                    policy(p)
                ),
            ),
            RouteError::NoneAvailable(p) => ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "no_model",
                format!(
                    "no model available under routing policy {} — pull one: `mirild pull whisper:small`",
                    policy(p)
                ),
            ),
        }
    }
}

impl From<SchedError> for ApiError {
    fn from(e: SchedError) -> Self {
        let status = match e {
            SchedError::InsufficientMemory { .. } => StatusCode::SERVICE_UNAVAILABLE,
            SchedError::Load(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        ApiError::new(status, "server_error", e.to_string())
    }
}

impl From<MirilError> for ApiError {
    fn from(e: MirilError) -> Self {
        match e {
            MirilError::InvalidInput(msg) => ApiError::bad_request(msg),
            MirilError::RunnerCrashed(msg) => {
                ApiError::new(StatusCode::BAD_GATEWAY, "runner_crashed", msg)
            }
            MirilError::RunnerTimeout(msg) => {
                ApiError::new(StatusCode::GATEWAY_TIMEOUT, "runner_timeout", msg)
            }
            other => ApiError::internal(other),
        }
    }
}

fn multipart_err(e: MultipartError) -> ApiError {
    ApiError::new(e.status(), "invalid_request_error", e.body_text())
}

fn json_err(e: JsonRejection) -> ApiError {
    ApiError::new(e.status(), "invalid_request_error", e.body_text())
}

// ── Helpers ──────────────────────────────────────────────────────────

/// `X-Miril-Priority: dictation` marks the desktop hotkey path.
fn priority(headers: &HeaderMap) -> Priority {
    match headers
        .get("x-miril-priority")
        .and_then(|v| v.to_str().ok())
    {
        Some(v) if v.eq_ignore_ascii_case("dictation") => Priority::Dictation,
        _ => Priority::Api,
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// RFC 3339 UTC timestamp (civil-from-days, Howard Hinnant's algorithm).
pub fn rfc3339(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

fn local_descriptor(m: &ModelInfo) -> ProviderDescriptor {
    ProviderDescriptor {
        id: m.reference.clone(),
        capabilities: vec![m.kind.capability()],
        streaming: false,
        local: true,
        cost_hint: CostHint::Free,
    }
}

/// Pulled transcription models (preferred first) plus the cloud provider.
fn transcribe_candidates(st: &AppState) -> Vec<ProviderDescriptor> {
    let mut local: Vec<&ModelInfo> = st
        .registry
        .by_kind(ModelKind::Asr)
        .into_iter()
        .filter(|m| st.downloads.is_downloaded(m))
        .collect();
    local.sort_by_key(|m| m.id != st.preferred_asr && m.reference != st.preferred_asr);
    let mut out: Vec<ProviderDescriptor> = local.into_iter().map(local_descriptor).collect();
    if let Some(c) = &st.cloud_asr {
        out.push(c.descriptor().clone());
    }
    out
}

// ── /healthz, /v1/models ─────────────────────────────────────────────

pub async fn healthz(State(st): St) -> Json<Value> {
    Json(json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "profile": format!("{:?}", st.profile).to_lowercase(),
        "tier": st.hw.tier(),
        "fingerprint": st.hw.fingerprint(),
    }))
}

pub async fn list_models(State(st): St) -> Json<Value> {
    let mut data: Vec<Value> = transcribe_candidates(&st)
        .into_iter()
        .map(|d| {
            json!({
                "id": d.id, "object": "model", "created": 0,
                "owned_by": if d.local { "miril" } else { "remote" },
                "capability": "transcribe", "local": d.local,
            })
        })
        .collect();
    if let Some(c) = &st.chat {
        let local = c.descriptor().local;
        data.push(json!({
            "id": POLISH_MODEL, "object": "model", "created": 0,
            "owned_by": if local { "miril" } else { "remote" },
            "capability": "chat", "local": local,
        }));
    }
    Json(json!({ "object": "list", "data": data }))
}

// ── POST /v1/audio/transcriptions ────────────────────────────────────

pub async fn transcriptions(
    State(st): St,
    headers: HeaderMap,
    mut form: Multipart,
) -> Result<Response, ApiError> {
    let (mut file, mut model, mut format, mut keep_alive, mut language) = (
        None::<Bytes>,
        String::new(),
        "json".to_string(),
        None::<KeepAlive>,
        None::<String>,
    );
    while let Some(field) = form.next_field().await.map_err(multipart_err)? {
        match field.name().unwrap_or_default() {
            "file" => file = Some(field.bytes().await.map_err(multipart_err)?),
            "model" => model = field.text().await.map_err(multipart_err)?,
            "response_format" => format = field.text().await.map_err(multipart_err)?,
            "keep_alive" => {
                let v = field.text().await.map_err(multipart_err)?;
                keep_alive = Some(parse_keep_alive(&v).map_err(ApiError::bad_request)?);
            }
            "language" => {
                let v = field.text().await.map_err(multipart_err)?;
                language = parse_language(&v)?;
            }
            // prompt / temperature / timestamp_granularities: accepted, ignored.
            _ => {}
        }
    }
    if !matches!(format.as_str(), "json" | "text" | "verbose_json") {
        return Err(ApiError::bad_request(format!(
            "response_format '{format}' not supported (json, text, verbose_json)"
        )));
    }
    let file = file.ok_or_else(|| ApiError::bad_request("missing 'file' field"))?;

    let prio = priority(&headers);
    let requested = match model.as_str() {
        "" | "whisper-1" | "default" => None,
        m => Some(match st.registry.resolve(m) {
            Ok(info) if info.kind != ModelKind::Asr => {
                return Err(ApiError::bad_request(format!(
                    "'{m}' is a {:?} model, not a transcription model",
                    info.kind.capability()
                )));
            }
            Ok(info) if !st.downloads.is_downloaded(info) => {
                return Err(ApiError::not_found(format!(
                    "model '{}' is not pulled — POST /api/pull {{\"model\":\"{}\"}}",
                    info.reference, info.reference
                )));
            }
            Ok(info) => info.reference.clone(),
            Err(_) => m.to_string(),
        }),
    };
    let candidates = transcribe_candidates(&st);
    let chosen = route(
        &candidates,
        requested.as_deref(),
        Capability::Transcribe,
        st.routing.transcribe,
    )?;

    let local_info = if chosen.local {
        Some(
            st.registry
                .resolve(&chosen.id)
                .map_err(ApiError::internal)?,
        )
    } else {
        None
    };
    if let Some(l) = language.as_deref() {
        check_model_language(l, local_info)?;
    }

    let audio =
        tokio::task::spawn_blocking(move || miril_audio::decode_wav(std::io::Cursor::new(file)))
            .await
            .map_err(ApiError::internal)?
            .map_err(|e| {
                ApiError::new(
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "invalid_request_error",
                    format!("{e} — this build decodes WAV (PCM/float) only"),
                )
            })?;
    if audio.is_empty() {
        return Err(ApiError::bad_request("audio file has no samples"));
    }

    /// Holds either a scheduler lease or the cloud provider without cloning
    /// `lease.provider`, so `Lease::drop` observes strong_count == 2 on
    /// `keep_alive = 0` both on completion and on cancellation.
    enum HeldProvider {
        Local(Lease),
        Cloud(Arc<dyn Transcribe>),
    }
    impl HeldProvider {
        fn as_transcribe(&self) -> &dyn Transcribe {
            match self {
                HeldProvider::Local(lease) => &*lease.provider,
                HeldProvider::Cloud(cloud) => &**cloud,
            }
        }
    }

    let t0 = Instant::now();
    let held = if let Some(info) = local_info {
        let lease = st
            .scheduler
            .acquire(info, st.downloads.model_path(info), keep_alive, prio)
            .await?;
        HeldProvider::Local(lease)
    } else {
        let cloud = st
            .cloud_asr
            .clone()
            .ok_or_else(|| ApiError::internal("cloud provider vanished"))?;
        HeldProvider::Cloud(cloud)
    };
    let t1 = Instant::now();
    let permit = match chosen.local {
        true => Some(st.scheduler.gate.acquire(prio).await),
        false => None,
    };
    let t2 = Instant::now();
    let result = held.as_transcribe().transcribe(audio, language).await;
    let t3 = Instant::now();
    drop((permit, held));
    let t = result.map_err(ApiError::from)?;

    let ms = |a: Instant, b: Instant| b.duration_since(a).as_secs_f64() * 1000.0;
    let load_ms = ms(t0, t1);
    let queue_ms = ms(t1, t2);
    let asr_ms = ms(t2, t3);
    let timing = match t.timings {
        Some(rt) => {
            let ipc_ms = (asr_ms - rt.total_compute_ms()).max(0.0);
            let prep_ms = rt.prep_ms();
            if rt.run_ms.is_some() {
                format!(
                    "load;dur={load_ms:.2}, queue;dur={queue_ms:.2}, ipc;dur={ipc_ms:.2}, \
                     prep;dur={prep_ms:.2}, mel;dur={:.2}, encode;dur={:.2}, decode;dur={:.2}, \
                     asr;dur={asr_ms:.2}",
                    rt.mel_ms, rt.encode_ms, rt.decode_ms
                )
            } else {
                format!(
                    "load;dur={load_ms:.2}, queue;dur={queue_ms:.2}, ipc;dur={ipc_ms:.2}, \
                     mel;dur={:.2}, encode;dur={:.2}, decode;dur={:.2}, asr;dur={asr_ms:.2}",
                    rt.mel_ms, rt.encode_ms, rt.decode_ms
                )
            }
        }
        None => format!("load;dur={load_ms:.1}, queue;dur={queue_ms:.1}, asr;dur={asr_ms:.1}"),
    };
    let mut resp = format_transcription(&t, &format, &chosen.id);
    if let Ok(v) = HeaderValue::from_str(&timing) {
        resp.headers_mut().insert("server-timing", v);
    }
    Ok(resp)
}

/// Canonical Whisper ISO 639 language codes (indices 0..=99 from whisper.cpp /
/// transcribe.cpp 0.6.0 `k_whisper_lang_codes`; `"yue"` is supported by
/// large-v3 / large-v3-turbo and rejected at runtime by 99-language models).
const WHISPER_LANGUAGES: &[&str] = &[
    "en", "zh", "de", "es", "ru", "ko", "fr", "ja", "pt", "tr", "pl", "ca", "nl", "ar", "sv", "it",
    "id", "hi", "fi", "vi", "he", "uk", "el", "ms", "cs", "ro", "da", "hu", "ta", "no", "th", "ur",
    "hr", "bg", "lt", "la", "mi", "ml", "cy", "sk", "te", "fa", "lv", "bn", "sr", "az", "sl", "kn",
    "et", "mk", "br", "eu", "is", "hy", "ne", "mn", "bs", "kk", "sq", "sw", "gl", "mr", "pa", "si",
    "km", "sn", "yo", "so", "af", "oc", "ka", "be", "tg", "sd", "gu", "am", "yi", "lo", "uz", "fo",
    "ht", "ps", "tk", "nn", "mt", "sa", "lb", "my", "bo", "tl", "mg", "as", "tt", "haw", "ln",
    "ha", "ba", "jw", "su", "yue",
];

fn whisper_supports_language(lang: &str) -> bool {
    lang == "auto" || WHISPER_LANGUAGES.contains(&lang)
}

/// Validate `lang` against the chosen model's manifest `languages` list
/// (`["*"]` and cloud providers use Whisper's language table; `"auto"` is
/// always accepted).
fn check_model_language(lang: &str, model: Option<&ModelInfo>) -> Result<(), ApiError> {
    if lang == "auto" {
        return Ok(());
    }
    match model {
        None => {
            if !whisper_supports_language(lang) {
                return Err(ApiError::bad_request(format!("unknown language '{lang}'")));
            }
        }
        Some(info) if info.is_multilingual() => {
            if !whisper_supports_language(lang) {
                return Err(ApiError::bad_request(format!("unknown language '{lang}'")));
            }
        }
        Some(info) => {
            if !info.languages.iter().any(|l| l == lang) {
                return Err(ApiError::bad_request(format!(
                    "language '{lang}' is not supported by '{}' (supported: {})",
                    info.reference,
                    info.languages.join(", ")
                )));
            }
        }
    }
    Ok(())
}

/// ISO 639 code (case-insensitive), "auto", or empty (= the config default).
fn parse_language(v: &str) -> Result<Option<String>, ApiError> {
    let v = v.trim().to_ascii_lowercase();
    if v.is_empty() {
        return Ok(None);
    }
    let well_formed =
        (v == "auto" || (2..=3).contains(&v.len())) && v.bytes().all(|b| b.is_ascii_lowercase());
    if !well_formed {
        return Err(ApiError::bad_request(format!(
            "invalid language '{v}' (ISO 639-1 code such as \"en\", or \"auto\")"
        )));
    }
    Ok(Some(v))
}

fn format_transcription(t: &Transcription, format: &str, model: &str) -> Response {
    let text = t.text.trim();
    match format {
        "text" => (
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            text.to_string(),
        )
            .into_response(),
        "verbose_json" => Json(json!({
            "task": "transcribe",
            "language": t.language,
            "duration": t.audio_duration_secs,
            "text": text,
            "model": model,
            "segments": t.segments.iter().enumerate().map(|(i, s)| json!({
                "id": i, "start": s.start, "end": s.end, "text": s.text.trim(),
            })).collect::<Vec<_>>(),
        }))
        .into_response(),
        _ => Json(json!({ "text": text })).into_response(),
    }
}

// ── POST /v1/chat/completions ────────────────────────────────────────

#[derive(Deserialize)]
pub struct ChatRequest {
    model: String,
    messages: Vec<RawMessage>,
    #[serde(default)]
    stream: bool,
}

#[derive(Deserialize)]
struct RawMessage {
    role: String,
    content: Value,
}

fn to_message(m: RawMessage) -> Result<ChatMessage, ApiError> {
    let role = match m.role.as_str() {
        "system" | "developer" => ChatRole::System,
        "user" => ChatRole::User,
        "assistant" => ChatRole::Assistant,
        r => return Err(ApiError::bad_request(format!("unsupported role '{r}'"))),
    };
    // `content` is a string, or an array of parts of which we take the text.
    let content = match m.content {
        Value::String(s) => s,
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(""),
        Value::Null => String::new(),
        _ => {
            return Err(ApiError::bad_request(
                "message content must be a string or parts",
            ));
        }
    };
    Ok(ChatMessage { role, content })
}

pub async fn chat_completions(
    State(st): St,
    headers: HeaderMap,
    body: Result<Json<ChatRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(req) = body.map_err(json_err)?;
    let messages = req
        .messages
        .into_iter()
        .map(to_message)
        .collect::<Result<Vec<_>, _>>()?;
    if let Ok(info) = st.registry.resolve(&req.model)
        && info.kind == ModelKind::Polish
    {
        return Err(ApiError::new(
            StatusCode::NOT_IMPLEMENTED,
            "not_implemented",
            format!(
                "'{}' needs the ggml runner (Phase 4); use model '{POLISH_MODEL}' for now",
                info.reference
            ),
        ));
    }
    let provider = st.chat.clone().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "no_model",
            "no chat provider: polish is disabled or set to passthrough in config.toml",
        )
    })?;
    let candidates = [provider.descriptor().clone()];
    route(
        &candidates,
        Some(req.model.as_str()),
        Capability::Chat,
        st.routing.chat,
    )?;

    let permit = match provider.descriptor().local {
        true => Some(st.scheduler.gate.acquire(priority(&headers)).await),
        false => None,
    };
    let mut rx = provider.chat(messages);
    let (id, created, model) = (format!("chatcmpl-{}", unix_now()), unix_now(), req.model);

    if !req.stream {
        let mut content = String::new();
        while let Some(delta) = rx.recv().await {
            content.push_str(&delta.map_err(ApiError::internal)?);
        }
        drop(permit);
        return Ok(Json(json!({
            "id": id, "object": "chat.completion", "created": created, "model": model,
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": content },
                "finish_reason": "stop",
            }],
        }))
        .into_response());
    }

    let chunk = move |delta: Value, finish: Value| {
        json!({
            "id": id, "object": "chat.completion.chunk", "created": created, "model": model,
            "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }],
        })
        .to_string()
    };
    // States: 0 = first delta, 1 = later deltas, 2 = send [DONE], 3 = end.
    // The permit lives in the stream state, so the slot is held until the
    // last token is out.
    let stream = futures_util::stream::unfold((rx, permit, 0u8), move |(mut rx, permit, s)| {
        let chunk = chunk.clone();
        async move {
            let event = |data: String| Ok::<_, Infallible>(Event::default().data(data));
            match s {
                0 | 1 => match rx.recv().await {
                    Some(Ok(text)) => {
                        let delta = if s == 0 {
                            json!({ "role": "assistant", "content": text })
                        } else {
                            json!({ "content": text })
                        };
                        Some((event(chunk(delta, Value::Null)), (rx, permit, 1)))
                    }
                    Some(Err(e)) => {
                        let err = json!({ "error": { "message": e.to_string(), "type": "server_error" } });
                        Some((event(err.to_string()), (rx, permit, 2)))
                    }
                    None => Some((event(chunk(json!({}), json!("stop"))), (rx, permit, 2))),
                },
                2 => Some((event("[DONE]".into()), (rx, None, 3))),
                _ => None,
            }
        }
    });
    Ok(Sse::new(stream).into_response())
}

// ── Ollama-style model management ────────────────────────────────────

#[derive(Deserialize)]
pub struct ModelRequest {
    model: Option<String>,
    name: Option<String>,
    stream: Option<bool>,
}

impl ModelRequest {
    /// Parsed whatever the Content-Type: Ollama accepts `curl -d '{...}'`,
    /// which sends `application/x-www-form-urlencoded`.
    fn parse(body: &[u8]) -> Result<Self, ApiError> {
        serde_json::from_slice(body)
            .map_err(|e| ApiError::bad_request(format!("invalid JSON body: {e}")).ollama())
    }

    fn resolve<'a>(&self, st: &'a AppState) -> Result<&'a ModelInfo, ApiError> {
        let r = self
            .model
            .as_deref()
            .or(self.name.as_deref())
            .ok_or_else(|| ApiError::bad_request("missing 'model'").ollama())?;
        st.registry
            .resolve(r)
            .map_err(|e| ApiError::not_found(e).ollama())
    }
}

/// Removes the in-flight marker however the pull ends.
struct PullGuard(Arc<AppState>, String);

impl Drop for PullGuard {
    fn drop(&mut self) {
        self.0.pulls.lock().unwrap().remove(&self.1);
    }
}

pub async fn pull(State(st): St, body: Bytes) -> Result<Response, ApiError> {
    let req = ModelRequest::parse(&body)?;
    let info = req.resolve(&st)?.clone();
    if !st.pulls.lock().unwrap().insert(info.reference.clone()) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "conflict",
            format!("a pull of '{}' is already running", info.reference),
        )
        .ollama());
    }
    let guard = PullGuard(st.clone(), info.reference.clone());
    let (tx, mut rx) = mpsc::channel::<Value>(64);
    let job = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        run_pull(&st, &info, &tx)
    });

    if req.stream.unwrap_or(true) {
        let lines = futures_util::stream::unfold(rx, |mut rx| async move {
            let v = rx.recv().await?;
            Some((Ok::<_, Infallible>(Bytes::from(format!("{v}\n"))), rx))
        });
        return Ok((
            [(header::CONTENT_TYPE, "application/x-ndjson")],
            Body::from_stream(lines),
        )
            .into_response());
    }
    // Keep receiving until the end: dropping `rx` would cancel the download.
    while rx.recv().await.is_some() {}
    match job.await.map_err(ApiError::internal)? {
        Ok(()) => Ok(Json(json!({ "status": "success" })).into_response()),
        Err(e @ miril_models::DownloadError::Busy(_)) => {
            Err(ApiError::new(StatusCode::CONFLICT, "conflict", e.to_string()).ollama())
        }
        Err(e) => Err(ApiError::internal(e).ollama()),
    }
}

/// Blocking pull with Ollama-style NDJSON progress on `tx`.
fn run_pull(
    st: &AppState,
    info: &ModelInfo,
    tx: &mpsc::Sender<Value>,
) -> Result<(), miril_models::DownloadError> {
    let send = |v: Value| {
        let _ = tx.blocking_send(v);
    };
    let sha = info.sha256.clone().unwrap_or_default();
    let digest = format!("sha256:{sha}");
    send(json!({ "status": "pulling manifest" }));
    if st.downloads.is_downloaded(info) {
        send(json!({ "status": "verifying sha256 digest" }));
        match st.downloads.verify(info) {
            Ok(()) => {
                send(json!({ "status": "success" }));
                return Ok(());
            }
            Err(e) => {
                tracing::warn!(model = %info.reference, "installed file failed verification: {e}");
                let _ = st.downloads.delete(info);
            }
        }
    }
    // The receiver is the HTTP response: once the client disconnects it is
    // dropped, and the download stops at the next chunk (partial kept).
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (progress_tx, flag) = (tx.clone(), cancel.clone());
    let (status, size) = (
        format!("pulling {}", &sha[..12.min(sha.len())]),
        info.size_bytes,
    );
    let last = std::sync::Mutex::new(Instant::now() - Duration::from_secs(1));
    let progress: miril_models::ProgressCallback = Box::new(move |done, total| {
        if progress_tx.is_closed() {
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
            return;
        }
        let mut last = last.lock().unwrap();
        if last.elapsed() >= Duration::from_millis(250) {
            *last = Instant::now();
            // Lossy on purpose: a slow reader must not stall the download.
            let _ = progress_tx.try_send(json!({
                "status": status, "digest": digest,
                "total": total.unwrap_or(size), "completed": done,
            }));
        }
    });
    match st
        .downloads
        .download_cancellable(info, Some(progress), &cancel)
    {
        Ok(_) => {
            send(json!({ "status": "verifying sha256 digest" }));
            send(json!({ "status": "success" }));
            Ok(())
        }
        Err(e) => {
            send(json!({ "error": e.to_string() }));
            Err(e)
        }
    }
}

pub async fn ps(State(st): St) -> Json<Value> {
    let models: Vec<Value> = st
        .scheduler
        .resident()
        .into_iter()
        .map(|r| {
            let size_vram = r.runner.as_ref().map_or(0, |i| i.vram_mb * 1024 * 1024);
            let mut obj = json!({
                "name": r.info.reference,
                "model": r.info.reference,
                "size": r.mem_mb * 1024 * 1024,
                "size_vram": size_vram,
                "digest": r.info.sha256,
                "expires_at": r.expires_at.map(rfc3339),
                "in_use": r.in_use,
                "details": {
                    "capability": r.info.kind,
                    "license": r.info.license,
                },
            });
            if let Some(info) = r.runner
                && let Some(map) = obj.as_object_mut()
            {
                map.insert("backend".into(), json!(info.backend));
                map.insert("device".into(), json!(info.device));
                map.insert("threads".into(), json!(info.threads));
                map.insert("pid".into(), json!(info.pid));
            }
            obj
        })
        .collect();
    Json(json!({ "models": models }))
}

pub async fn delete_model(State(st): St, body: Bytes) -> Result<StatusCode, ApiError> {
    let req = ModelRequest::parse(&body)?;
    let info = req.resolve(&st)?.clone();
    if st.pulls.lock().unwrap().contains(&info.reference) {
        return Err(ApiError::new(StatusCode::CONFLICT, "conflict", "pull in progress").ollama());
    }
    let unloaded = st.scheduler.unload(&info.reference);
    let present = st.downloads.status(&info) != miril_models::DownloadStatus::Pending;
    if !present && !unloaded {
        return Err(
            ApiError::not_found(format!("model '{}' is not pulled", info.reference)).ollama(),
        );
    }
    // Blocking: file removal, and the lock may wait briefly (see `lock`).
    let deleted = tokio::task::spawn_blocking(move || st.downloads.delete(&info))
        .await
        .map_err(ApiError::internal)?;
    deleted.map_err(|e| {
        match e {
            // `mirild pull` in another process holds the model's lock.
            miril_models::DownloadError::Busy(_) => {
                ApiError::new(StatusCode::CONFLICT, "conflict", e.to_string())
            }
            e => ApiError::internal(e),
        }
        .ollama()
    })?;
    Ok(StatusCode::OK)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_language_validation_covers_whisper_parakeet_and_cloud() {
        let reg = miril_models::ModelRegistry::with_default_models();
        let whisper = reg.resolve("whisper:tiny").unwrap();
        let parakeet = reg.resolve("parakeet:0.6b-v3").unwrap();

        for code in ["en", "fr", "ja", "yue", "auto"] {
            assert!(
                check_model_language(code, Some(whisper)).is_ok(),
                "whisper should accept {code}"
            );
            assert!(
                check_model_language(code, None).is_ok(),
                "cloud should accept {code}"
            );
        }
        assert_eq!(
            check_model_language("zz", Some(whisper))
                .unwrap_err()
                .status,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            check_model_language("zz", None).unwrap_err().status,
            StatusCode::BAD_REQUEST
        );

        assert!(check_model_language("fr", Some(parakeet)).is_ok());
        assert!(check_model_language("auto", Some(parakeet)).is_ok());
        let err = check_model_language("ja", Some(parakeet)).unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert!(err.message.contains("fr") && err.message.contains("en"));
    }

    #[test]
    fn miril_error_maps_invalid_input_to_400_and_asr_to_500() {
        let bad = ApiError::from(MirilError::InvalidInput("clip too short".into()));
        assert_eq!(bad.status, StatusCode::BAD_REQUEST);
        assert_eq!(bad.kind, "invalid_request_error");
        assert_eq!(bad.message, "clip too short");

        let err = ApiError::from(MirilError::Asr("inference failed".into()));
        assert_eq!(err.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(err.kind, "server_error");
        assert!(err.message.contains("inference failed"));
    }

    #[test]
    fn rfc3339_formats_utc() {
        assert_eq!(rfc3339(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        let t = UNIX_EPOCH + Duration::from_secs(1_709_210_096); // leap day
        assert_eq!(rfc3339(t), "2024-02-29T12:34:56Z");
    }

    #[test]
    fn message_content_forms() {
        let m = |c: Value| {
            to_message(RawMessage {
                role: "user".into(),
                content: c,
            })
        };
        assert_eq!(m(json!("hi")).unwrap().content, "hi");
        assert_eq!(
            m(json!([{"type":"text","text":"a"},{"type":"image_url"},{"type":"text","text":"b"}]))
                .unwrap()
                .content,
            "ab"
        );
        assert!(m(json!(3)).is_err());
        assert!(
            to_message(RawMessage {
                role: "tool".into(),
                content: json!("x")
            })
            .is_err()
        );
    }
}
