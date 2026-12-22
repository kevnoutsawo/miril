//! Shared subprocess runner transport and lifecycle supervisor (`RunnerProcess`).
//!
//! Model-family agnostic core extracted from `mirild::runner` (docs/RUNNER.md
//! D3/D4/D6): owns executable-adjacent discovery, sanitized spawn, startup
//! handshake and protocol version check, request IDs and pending response
//! routing, whole-frame writes, cancellation, deadlines, stderr capture,
//! health/crash notification, and bounded non-blocking shutdown/reaping.
//!
//! Capability adapters (such as `RunnerTranscriber`) layer typed request and
//! response payloads on top without duplicating process management.

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use miril_core::MirilError;
use miril_core::runner::{
    FRAME_HEADER_LEN, FrameError, FrameKind, MAX_FRAME_LEN, PROTOCOL_VERSION, ReadyMessage,
    ReadyOk, RunnerError, RunnerErrorKind, RunnerInfo, RunnerRequest, decode_header, encode_header,
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::oneshot;

/// Bytes of runner stderr retained for crash diagnostics (D3).
const STDERR_TAIL_MAX: usize = 4096;

/// Default startup handshake timeout (D6).
pub const DEFAULT_READY_TIMEOUT: Duration = Duration::from_secs(60);

/// Default base request deadline before capability-specific slack (D6).
pub const DEFAULT_DEADLINE_BASE: Duration = Duration::from_secs(10);

/// Grace period after sending `cancel` on deadline or closing stdin on drop (D6).
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// Upper bound on synchronous `child.wait()` after `SIGKILL` before handing
/// an uninterruptible kernel wait off to a background reaper task.
const FORCED_REAP_TIMEOUT: Duration = Duration::from_millis(500);

/// Launch specification for any subprocess runner speaking protocol v1.
#[derive(Debug, Clone)]
pub struct RunnerProcessConfig<'a> {
    /// Executable basename (e.g. `"miril-runner-transcribe"`).
    pub bin_name: &'a str,
    /// Optional directory override containing runner binaries (never consults `PATH`).
    pub runner_dir: Option<&'a Path>,
    /// Label for logs and error messages (typically the model reference).
    pub label: &'a str,
    /// CLI arguments passed to the runner binary.
    pub args: Vec<OsString>,
    /// Additional environment variable prefixes forwarded beyond the base
    /// allowlist (`PATH`, `HOME`, `LANG`, `XDG_*`), e.g. `&["TRANSCRIBE_"]`.
    pub extra_env_prefixes: &'a [&'a str],
    /// Startup handshake timeout.
    pub ready_timeout: Duration,
    /// Base timeout used for frame writes and as the adapter's default deadline base.
    pub deadline_base: Duration,
}

/// Optional binary frame written atomically after a JSON request frame.
pub enum RequestBinary {
    /// Raw 16 kHz mono `f32` PCM samples encoded as a [`FrameKind::Pcm`] frame.
    Pcm(Vec<f32>),
}

/// Decoded outcome of one runner request at the transport boundary.
#[derive(Debug)]
pub enum ProcessReply {
    /// `ok: true` response carrying the raw JSON frame bytes for the adapter to parse.
    Ok(Vec<u8>),
    /// `ok: false` structured runner error (`cancelled` | `invalid_input` | `inference`).
    Err(RunnerError),
}

/// Resolve a runner binary next to `mirild`'s own executable, or inside
/// `runner_dir` when set. Never consults `PATH` (D6).
pub fn runner_binary_path(
    runner_dir: Option<&Path>,
    bin_name: &str,
) -> Result<PathBuf, MirilError> {
    let dir = match runner_dir.filter(|d| !d.as_os_str().is_empty()) {
        Some(d) => d.to_path_buf(),
        None => std::env::current_exe()
            .map_err(|e| MirilError::Model(format!("cannot locate mirild executable: {e}")))?
            .parent()
            .ok_or_else(|| MirilError::Model("mirild executable has no parent directory".into()))?
            .to_path_buf(),
    };
    let filename = format!("{bin_name}{}", std::env::consts::EXE_SUFFIX);
    let candidate = dir.join(filename);
    if candidate.is_file() {
        Ok(candidate)
    } else {
        Err(MirilError::Model(format!(
            "runner binary not found at {} — build it with `cargo build --release -p {bin_name}` \
             (or set [daemon] runner_dir in config.toml)",
            candidate.display()
        )))
    }
}

/// Environment variables forwarded into a runner subprocess (D6).
pub(crate) fn allowed_env_key(key: &str, extra_prefixes: &[&str]) -> bool {
    matches!(key, "PATH" | "HOME" | "LANG")
        || key.starts_with("XDG_")
        || extra_prefixes.iter().any(|p| key.starts_with(p))
}

fn build_command(bin: &Path, args: &[OsString], extra_env_prefixes: &[&str]) -> Command {
    let mut cmd = Command::new(bin);
    cmd.kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear();

    for (k, v) in std::env::vars_os() {
        if let Some(key) = k.to_str()
            && allowed_env_key(key, extra_env_prefixes)
        {
            cmd.env(k, v);
        }
    }

    cmd.args(args);
    cmd
}

// ── Async frame codec (reusing miril-core header validation) ─────────

/// Read one length-prefixed frame asynchronously. Returns `Ok(None)` on clean
/// EOF at a frame boundary.
pub async fn read_frame_async<R: AsyncRead + Unpin>(
    r: &mut R,
) -> Result<Option<(FrameKind, Vec<u8>)>, FrameError> {
    let mut header = [0u8; FRAME_HEADER_LEN];
    let mut got = 0;
    while got < header.len() {
        let n = r.read(&mut header[got..]).await?;
        if n == 0 {
            return if got == 0 {
                Ok(None)
            } else {
                Err(FrameError::UnexpectedEof)
            };
        }
        got += n;
    }
    let (kind, len) = decode_header(header)?;
    let mut payload = vec![0u8; len];
    if let Err(e) = r.read_exact(&mut payload).await {
        return Err(if e.kind() == std::io::ErrorKind::UnexpectedEof {
            FrameError::UnexpectedEof
        } else {
            FrameError::Io(e)
        });
    }
    Ok(Some((kind, payload)))
}

/// Write a JSON frame and flush.
pub async fn write_json_async<W: AsyncWrite + Unpin, T: Serialize>(
    w: &mut W,
    msg: &T,
) -> Result<(), FrameError> {
    let payload = serde_json::to_vec(msg)?;
    write_json_bytes_async(w, &payload).await
}

async fn write_json_bytes_async<W: AsyncWrite + Unpin>(
    w: &mut W,
    payload: &[u8],
) -> Result<(), FrameError> {
    let header = encode_header(FrameKind::Json, payload.len())?;
    let mut frame = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    frame.extend_from_slice(&header);
    frame.extend_from_slice(payload);
    w.write_all(&frame).await?;
    w.flush().await?;
    Ok(())
}

/// Write a request JSON frame and optional trailing binary frame, flushing once.
pub(crate) async fn write_request_async<W: AsyncWrite + Unpin>(
    w: &mut W,
    json: &[u8],
    binary: Option<&RequestBinary>,
) -> Result<(), FrameError> {
    match binary {
        None => write_json_bytes_async(w, json).await,
        Some(RequestBinary::Pcm(samples)) => {
            let json_header = encode_header(FrameKind::Json, json.len())?;
            let pcm_bytes = samples.len().checked_mul(4).ok_or(FrameError::Oversize {
                len: usize::MAX,
                max: MAX_FRAME_LEN,
            })?;
            let pcm_header = encode_header(FrameKind::Pcm, pcm_bytes)?;

            // Coalesce JSON header, JSON body, and PCM header into a single write.
            let mut prefix = Vec::with_capacity(FRAME_HEADER_LEN + json.len() + FRAME_HEADER_LEN);
            prefix.extend_from_slice(&json_header);
            prefix.extend_from_slice(json);
            prefix.extend_from_slice(&pcm_header);
            w.write_all(&prefix).await?;

            // ponytail: one copy of the audio per request through the pipe. If IPC ever
            // exceeds 1 ms p50 (hour-long uploads on the server profile), pass samples
            // through a shared-memory file (memfd) instead.
            let mut buf = [0u8; 64 * 1024];
            for chunk in samples.chunks(buf.len() / 4) {
                let out = &mut buf[..chunk.len() * 4];
                for (dst, &sample) in out.chunks_exact_mut(4).zip(chunk) {
                    dst.copy_from_slice(&sample.to_le_bytes());
                }
                w.write_all(out).await?;
            }
            w.flush().await?;
            Ok(())
        }
    }
}

// ── Rolling stderr buffer (last 4 KB) ────────────────────────────────

#[derive(Default)]
struct StderrTail {
    buf: VecDeque<u8>,
}

impl StderrTail {
    fn push(&mut self, bytes: &[u8]) {
        if bytes.len() >= STDERR_TAIL_MAX {
            self.buf.clear();
            self.buf.extend(&bytes[bytes.len() - STDERR_TAIL_MAX..]);
            return;
        }
        let excess = (self.buf.len() + bytes.len()).saturating_sub(STDERR_TAIL_MAX);
        if excess > 0 {
            self.buf.drain(..excess);
        }
        self.buf.extend(bytes);
    }

    fn text(&self) -> String {
        let (a, b) = self.buf.as_slices();
        let mut all = Vec::with_capacity(a.len() + b.len());
        all.extend_from_slice(a);
        all.extend_from_slice(b);
        String::from_utf8_lossy(&all).trim().to_string()
    }
}

fn spawn_stderr_task(
    stderr: tokio::process::ChildStderr,
    label: String,
    tail: Arc<Mutex<StderrTail>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut reader = BufReader::new(stderr);
        let mut line = Vec::new();
        loop {
            line.clear();
            match reader.read_until(b'\n', &mut line).await {
                Ok(0) => break,
                Ok(_) => {
                    tail.lock().unwrap_or_else(|e| e.into_inner()).push(&line);
                    let text = String::from_utf8_lossy(&line);
                    let trimmed = text.trim_end_matches(['\r', '\n']);
                    if !trimmed.is_empty() {
                        if trimmed.starts_with("runner:") {
                            tracing::info!(target: "miril_runner", model = %label, "{trimmed}");
                        } else {
                            tracing::debug!(target: "miril_runner", model = %label, "{trimmed}");
                        }
                    }
                }
                Err(e) => {
                    tracing::debug!(model = %label, "runner stderr read ended: {e}");
                    break;
                }
            }
        }
    })
}

// ── Generic response envelope routing ────────────────────────────────

#[derive(Deserialize)]
struct ResponseEnvelope {
    id: u64,
    ok: bool,
    #[serde(default)]
    error: Option<RunnerError>,
}

enum ProcessResponse {
    Ok { id: u64, payload: Vec<u8> },
    Err { id: u64, error: RunnerError },
}

impl ProcessResponse {
    fn id(&self) -> u64 {
        match self {
            ProcessResponse::Ok { id, .. } | ProcessResponse::Err { id, .. } => *id,
        }
    }
}

fn decode_response_frame(payload: Vec<u8>) -> Result<ProcessResponse, String> {
    let env: ResponseEnvelope =
        serde_json::from_slice(&payload).map_err(|e| format!("invalid JSON response: {e}"))?;
    if env.ok {
        Ok(ProcessResponse::Ok {
            id: env.id,
            payload,
        })
    } else {
        let error = env
            .error
            .ok_or_else(|| "invalid JSON response: missing field `error`".to_string())?;
        Ok(ProcessResponse::Err { id: env.id, error })
    }
}

// ── Pending map, cancellation, and reaping ───────────────────────────

type PendingMap = HashMap<u64, oneshot::Sender<Result<ProcessResponse, MirilError>>>;

// Registration and teardown share this lock. Teardown sets alive=false before
// draining, so a request is either rejected or included in that drain.
fn register_pending(
    pending: &Mutex<PendingMap>,
    alive: &AtomicBool,
    id: u64,
    tx: oneshot::Sender<Result<ProcessResponse, MirilError>>,
) -> bool {
    let mut pending = pending.lock().unwrap_or_else(|e| e.into_inner());
    if !alive.load(Ordering::Acquire) {
        return false;
    }
    pending.insert(id, tx);
    true
}

async fn reap_killed_child(mut child: Child) {
    // SIGKILL cannot immediately terminate an uninterruptible kernel wait.
    // Bound the caller's wait; retain ownership to reap when the kernel returns.
    if tokio::time::timeout(FORCED_REAP_TIMEOUT, child.wait())
        .await
        .is_err()
    {
        tokio::spawn(async move {
            let _ = child.wait().await;
        });
    }
}

/// Sends `cancel` and removes a pending request if its future is dropped mid-flight.
struct CancelGuard {
    id: u64,
    armed: bool,
    pending: Arc<Mutex<PendingMap>>,
    stdin: Arc<tokio::sync::Mutex<Option<ChildStdin>>>,
    alive: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.cancelled.store(true, Ordering::Release);
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
        if self.alive.load(Ordering::Acquire) {
            let stdin = Arc::clone(&self.stdin);
            let id = self.id;
            tokio::spawn(async move {
                let _ = tokio::time::timeout(SHUTDOWN_GRACE, async {
                    let mut guard = stdin.lock().await;
                    if let Some(w) = guard.as_mut() {
                        let _ = write_json_async(w, &RunnerRequest::Cancel { id }).await;
                    }
                })
                .await;
            });
        }
    }
}

struct ProcessInner {
    label: String,
    deadline_base: Duration,
    ready: ReadyOk,
    info: RunnerInfo,
    stdin: Arc<tokio::sync::Mutex<Option<ChildStdin>>>,
    pending: Arc<Mutex<PendingMap>>,
    next_id: AtomicU64,
    alive: Arc<AtomicBool>,
    dead_reason: Arc<Mutex<Option<String>>>,
    stderr_tail: Arc<Mutex<StderrTail>>,
    child: Arc<Mutex<Option<Child>>>,
}

impl Drop for ProcessInner {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);

        // Close stdin without blocking so the runner sees EOF and exits cleanly.
        // If a background write/cancel task momentarily holds the lock, let the
        // background shutdown task close stdin so Drop itself never sleeps.
        let stdin_closed = if let Ok(mut guard) = self.stdin.try_lock() {
            *guard = None;
            true
        } else {
            false
        };

        // Hand waiting/killing off to the background so dropping an entry never
        // stalls the scheduler's `loaded` mutex or callers with keep_alive = 0.
        let Some(mut child) = self.child.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return;
        };

        let label = self.label.clone();
        let pid = self.info.pid;
        let pending_stdin = (!stdin_closed).then(|| Arc::clone(&self.stdin));

        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Some(stdin) = pending_stdin
                    && let Ok(mut guard) = tokio::time::timeout(SHUTDOWN_GRACE, stdin.lock()).await
                {
                    *guard = None;
                }
                if tokio::time::timeout(SHUTDOWN_GRACE, child.wait())
                    .await
                    .is_err()
                {
                    tracing::warn!(
                        model = %label,
                        pid,
                        "runner did not exit within 2s after stdin EOF; killing"
                    );
                    let _ = child.kill().await;
                }
            });
        } else {
            let _ = std::thread::Builder::new()
                .name("runner-reap".into())
                .spawn(move || {
                    if let Some(stdin) = pending_stdin {
                        let lock_deadline = Instant::now() + SHUTDOWN_GRACE;
                        while Instant::now() < lock_deadline {
                            if let Ok(mut guard) = stdin.try_lock() {
                                *guard = None;
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }
                    let deadline = Instant::now() + SHUTDOWN_GRACE;
                    let mut wait_ms = 1u64;
                    let exited = loop {
                        match child.try_wait() {
                            Ok(Some(_)) => break true,
                            Ok(None) if Instant::now() >= deadline => break false,
                            Ok(None) => {
                                std::thread::sleep(Duration::from_millis(wait_ms));
                                wait_ms = (wait_ms * 2).min(10);
                            }
                            Err(_) => break true,
                        }
                    };
                    if !exited {
                        tracing::warn!(
                            model = %label,
                            pid,
                            "runner did not exit within 2s after stdin EOF; killing"
                        );
                        let _ = child.start_kill();
                        let reap_deadline = Instant::now() + FORCED_REAP_TIMEOUT;
                        while Instant::now() < reap_deadline {
                            if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }
                });
        }
    }
}

impl ProcessInner {
    fn crash_message(&self) -> String {
        if let Some(reason) = self
            .dead_reason
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            return reason.clone();
        }
        let tail = self
            .stderr_tail
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .text();
        if tail.is_empty() {
            format!("runner for '{}' exited unexpectedly", self.label)
        } else {
            format!("runner for '{}' exited unexpectedly: {tail}", self.label)
        }
    }

    async fn kill_runner(&self, reason: String) {
        self.alive.store(false, Ordering::Release);
        {
            let mut slot = self.dead_reason.lock().unwrap_or_else(|e| e.into_inner());
            if slot.is_none() {
                *slot = Some(reason.clone());
            }
        }

        // Kill the child first so any task blocked in `write_all` on a full
        // stdin pipe gets EPIPE and releases the stdin lock before we close it.
        let maybe_child = self.child.lock().unwrap_or_else(|e| e.into_inner()).take();
        let mut child_to_reap = maybe_child;
        if let Some(child) = child_to_reap.as_mut() {
            let _ = child.start_kill();
        }

        if let Ok(mut guard) = tokio::time::timeout(SHUTDOWN_GRACE, self.stdin.lock()).await {
            *guard = None;
        }

        let drained: Vec<_> = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .collect();
        for (_, tx) in drained {
            let _ = tx.send(Err(MirilError::RunnerCrashed(reason.clone())));
        }
        if let Some(child) = child_to_reap {
            reap_killed_child(child).await;
        }
    }

    fn finish_response(
        &self,
        res: Result<Result<ProcessResponse, MirilError>, oneshot::error::RecvError>,
        timeout_msg: Option<String>,
    ) -> Result<ProcessReply, MirilError> {
        match res {
            Ok(Ok(ProcessResponse::Ok { payload, .. })) => Ok(ProcessReply::Ok(payload)),
            Ok(Ok(ProcessResponse::Err { error, .. }))
                if error.kind == RunnerErrorKind::Cancelled =>
            {
                if let Some(msg) = timeout_msg {
                    Err(MirilError::RunnerTimeout(msg))
                } else {
                    Ok(ProcessReply::Err(error))
                }
            }
            Ok(Ok(ProcessResponse::Err { error, .. })) => Ok(ProcessReply::Err(error)),
            Ok(Err(crash)) => Err(crash),
            Err(_closed) => Err(MirilError::RunnerCrashed(self.crash_message())),
        }
    }

    fn spawn_deadline_cleanup(
        self: &Arc<Self>,
        id: u64,
        mut rx: oneshot::Receiver<Result<ProcessResponse, MirilError>>,
        deadline: Duration,
    ) -> tokio::task::JoinHandle<Result<ProcessReply, MirilError>> {
        let inner = Arc::clone(self);
        tokio::spawn(async move {
            let msg = format!(
                "runner timed out after {:.1}s on '{}'",
                deadline.as_secs_f64(),
                inner.label
            );
            let cancel_sent = tokio::time::timeout(SHUTDOWN_GRACE, async {
                let mut stdin_guard = inner.stdin.lock().await;
                if let Some(w) = stdin_guard.as_mut() {
                    write_json_async(w, &RunnerRequest::Cancel { id })
                        .await
                        .is_ok()
                } else {
                    false
                }
            })
            .await
            .unwrap_or(false);

            let reply = if cancel_sent {
                tokio::time::timeout(SHUTDOWN_GRACE, &mut rx).await.ok()
            } else {
                // Stdin was wedged or closed; check if a reply already arrived
                // without waiting an additional grace window.
                match rx.try_recv() {
                    Ok(r) => Some(Ok(r)),
                    Err(oneshot::error::TryRecvError::Closed) => {
                        return Err(MirilError::RunnerCrashed(inner.crash_message()));
                    }
                    Err(oneshot::error::TryRecvError::Empty) => None,
                }
            };

            if let Some(res) = reply {
                return inner.finish_response(res, Some(msg));
            }

            inner
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            if let Ok(r) = rx.try_recv() {
                return inner.finish_response(Ok(r), Some(msg));
            }

            inner.kill_runner(msg.clone()).await;
            Err(MirilError::RunnerTimeout(msg))
        })
    }

    async fn request<F>(
        self: Arc<Self>,
        build_json: F,
        binary: Option<RequestBinary>,
        deadline: Duration,
    ) -> Result<ProcessReply, MirilError>
    where
        F: FnOnce(u64) -> Result<Vec<u8>, FrameError>,
    {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let json = build_json(id)
            .map_err(|e| MirilError::InvalidInput(format!("failed to encode request: {e}")))?;
        let (tx, mut rx) = oneshot::channel();
        if !register_pending(&self.pending, &self.alive, id, tx) {
            return Err(MirilError::RunnerCrashed(self.crash_message()));
        }
        let cancelled = Arc::new(AtomicBool::new(false));

        let mut guard = CancelGuard {
            id,
            armed: true,
            pending: Arc::clone(&self.pending),
            stdin: Arc::clone(&self.stdin),
            alive: Arc::clone(&self.alive),
            cancelled: Arc::clone(&cancelled),
        };

        let started = tokio::time::Instant::now();
        let write_deadline = self.deadline_base;
        let stdin = Arc::clone(&self.stdin);

        // Run the lock + write inside a detached task so dropping the request
        // future mid-write cannot leave half a frame on the pipe. Bound waiting
        // on the write by `deadline_base` so a frozen runner whose pipe filled
        // up enters the deadline path instead of hanging forever.
        let write_cancelled = Arc::clone(&cancelled);
        let write_task = tokio::spawn(async move {
            let mut stdin_guard = stdin.lock().await;
            // Check while holding stdin: a cancel either prevents this request
            // entirely or follows its complete frame, never overtaking it.
            if write_cancelled.load(Ordering::Acquire) {
                return Ok(());
            }
            match stdin_guard.as_mut() {
                Some(w) => write_request_async(w, &json, binary.as_ref()).await,
                None => Err(FrameError::UnexpectedEof),
            }
        });
        let write_result = match tokio::time::timeout(write_deadline, write_task).await {
            Ok(Ok(res)) => res,
            Ok(Err(e)) => Err(FrameError::Io(std::io::Error::other(format!(
                "runner write task failed: {e}"
            )))),
            Err(_elapsed) => {
                cancelled.store(true, Ordering::Release);
                guard.armed = false;
                let handle = self.spawn_deadline_cleanup(id, rx, write_deadline);
                return match handle.await {
                    Ok(res) => res,
                    Err(e) => Err(MirilError::RunnerCrashed(format!(
                        "runner timeout task failed: {e}"
                    ))),
                };
            }
        };
        if let Err(e) = write_result {
            guard.armed = false;
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            // If stdout reader already saw the exit, wait briefly for exit status + stderr tail.
            if self.alive.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let detail = self.crash_message();
            return Err(MirilError::RunnerCrashed(format!("{detail} (write: {e})")));
        }

        match tokio::time::timeout_at(started + deadline, &mut rx).await {
            Ok(res) => {
                guard.armed = false;
                self.finish_response(res, None)
            }
            Err(_elapsed) => {
                // Deadline exceeded (D6): run cancel, grace wait, and kill in a
                // detached task owning `Arc<ProcessInner>` so dropping the
                // request future mid-grace cannot leave a hung runner alive.
                guard.armed = false;
                let handle = self.spawn_deadline_cleanup(id, rx, deadline);
                match handle.await {
                    Ok(res) => res,
                    Err(e) => Err(MirilError::RunnerCrashed(format!(
                        "runner timeout task failed: {e}"
                    ))),
                }
            }
        }
    }
}

/// Supervised handle to one live runner subprocess speaking protocol v1.
#[derive(Clone)]
pub struct RunnerProcess {
    inner: Arc<ProcessInner>,
}

impl RunnerProcess {
    /// Locate `cfg.bin_name`, spawn it with sanitized environment and piped
    /// stdio, and wait for its `ready` handshake.
    pub async fn spawn(cfg: RunnerProcessConfig<'_>) -> Result<Self, MirilError> {
        let bin = runner_binary_path(cfg.runner_dir, cfg.bin_name)?;
        let mut cmd = build_command(&bin, &cfg.args, cfg.extra_env_prefixes);
        let mut child = cmd.spawn().map_err(|e| {
            MirilError::Model(format!("failed to spawn runner {}: {e}", bin.display()))
        })?;
        let pid = child.id().unwrap_or(0);
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| MirilError::Model("runner stdin pipe unavailable".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| MirilError::Model("runner stdout pipe unavailable".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| MirilError::Model("runner stderr pipe unavailable".into()))?;

        let stderr_tail = Arc::new(Mutex::new(StderrTail::default()));
        let stderr_task =
            spawn_stderr_task(stderr, cfg.label.to_string(), Arc::clone(&stderr_tail));
        let mut stdout_reader = BufReader::new(stdout);

        let ready = match wait_for_ready(
            &mut stdout_reader,
            &mut child,
            &stderr_tail,
            cfg.ready_timeout,
            cfg.label,
            cfg.bin_name,
        )
        .await
        {
            Ok(ok) => ok,
            Err(err) => {
                let _ = child.start_kill();
                reap_killed_child(child).await;
                let _ = tokio::time::timeout(Duration::from_millis(100), stderr_task).await;
                return Err(err);
            }
        };

        let runner_info = ready.runner_info(pid);
        tracing::info!(
            model = %cfg.label,
            pid,
            variant = %ready.variant,
            backend = %ready.backend,
            device = %ready.device,
            threads = ready.threads,
            load_ms = format_args!("{:.1}", ready.load_ms),
            warmup_ms = format_args!("{:.1}", ready.warmup_ms),
            rss_mb = ready.rss_mb,
            vram_mb = ready.vram_mb,
            "runner ready"
        );

        let pending = Arc::new(Mutex::new(HashMap::new()));
        let alive = Arc::new(AtomicBool::new(true));
        let dead_reason = Arc::new(Mutex::new(None));
        let child_slot = Arc::new(Mutex::new(Some(child)));

        spawn_stdout_task(
            stdout_reader,
            stderr_task,
            cfg.label.to_string(),
            Arc::clone(&pending),
            Arc::clone(&alive),
            Arc::clone(&dead_reason),
            Arc::clone(&stderr_tail),
            Arc::clone(&child_slot),
        );

        let inner = Arc::new(ProcessInner {
            label: cfg.label.to_string(),
            deadline_base: cfg.deadline_base,
            ready,
            info: runner_info,
            stdin: Arc::new(tokio::sync::Mutex::new(Some(stdin))),
            pending,
            next_id: AtomicU64::new(1),
            alive,
            dead_reason,
            stderr_tail,
            child: child_slot,
        });

        Ok(Self { inner })
    }

    /// Send one request frame (plus optional trailing binary frame) and await
    /// its correlated response with cancellation and deadline enforcement.
    pub async fn request<F>(
        &self,
        build_json: F,
        binary: Option<RequestBinary>,
        deadline: Duration,
    ) -> Result<ProcessReply, MirilError>
    where
        F: FnOnce(u64) -> Result<Vec<u8>, FrameError>,
    {
        Arc::clone(&self.inner)
            .request(build_json, binary, deadline)
            .await
    }

    /// Terminate the runner after an adapter-level protocol decode failure.
    pub async fn fail_protocol(&self, reason: String) {
        self.inner.kill_runner(reason).await;
    }

    /// `false` once the runner subprocess has exited or been killed.
    pub fn is_healthy(&self) -> bool {
        self.inner.alive.load(Ordering::Acquire)
    }

    /// Process metadata reported by the runner in its startup handshake.
    pub fn info(&self) -> &RunnerInfo {
        &self.inner.info
    }

    /// Full `ready` handshake payload from this runner.
    pub fn ready_info(&self) -> &ReadyOk {
        &self.inner.ready
    }

    /// Configured base deadline for requests on this process.
    pub fn deadline_base(&self) -> Duration {
        self.inner.deadline_base
    }
}

async fn wait_for_ready(
    stdout: &mut BufReader<ChildStdout>,
    child: &mut Child,
    stderr_tail: &Arc<Mutex<StderrTail>>,
    timeout: Duration,
    label: &str,
    bin_name: &str,
) -> Result<ReadyOk, MirilError> {
    let frame = match tokio::time::timeout(timeout, read_frame_async(stdout)).await {
        Ok(Ok(Some((FrameKind::Json, payload)))) => payload,
        Ok(Ok(Some((other, _)))) => {
            return Err(MirilError::Model(format!(
                "runner for '{label}' sent unexpected frame kind {other:?} before ready"
            )));
        }
        Ok(Ok(None)) => {
            let status = tokio::time::timeout(FORCED_REAP_TIMEOUT, child.wait())
                .await
                .ok()
                .and_then(Result::ok);
            tokio::time::sleep(Duration::from_millis(20)).await;
            let tail = stderr_tail.lock().unwrap_or_else(|e| e.into_inner()).text();
            let status_str = status
                .map(|s| s.to_string())
                .unwrap_or_else(|| "unknown status".into());
            return Err(MirilError::Model(if tail.is_empty() {
                format!("runner for '{label}' exited before ready ({status_str})")
            } else {
                format!("runner for '{label}' exited before ready ({status_str}): {tail}")
            }));
        }
        Ok(Err(e)) => {
            return Err(MirilError::Model(format!(
                "runner for '{label}' handshake frame error: {e}"
            )));
        }
        Err(_) => {
            let tail = stderr_tail.lock().unwrap_or_else(|e| e.into_inner()).text();
            return Err(MirilError::Model(if tail.is_empty() {
                format!(
                    "runner for '{label}' timed out waiting for ready after {}s",
                    timeout.as_secs()
                )
            } else {
                format!(
                    "runner for '{label}' timed out waiting for ready after {}s: {tail}",
                    timeout.as_secs()
                )
            }));
        }
    };

    let msg: ReadyMessage = serde_json::from_slice(&frame).map_err(|e| {
        MirilError::Model(format!("runner for '{label}' sent invalid ready JSON: {e}"))
    })?;
    match msg {
        ReadyMessage::Err { error } => Err(MirilError::Model(format!(
            "runner for '{label}' failed to start: {error}"
        ))),
        ReadyMessage::Ok(ok) => {
            if ok.protocol != PROTOCOL_VERSION {
                return Err(MirilError::Model(format!(
                    "runner protocol mismatch for '{label}': runner reported protocol {}, \
                     mirild expects protocol {PROTOCOL_VERSION} — rebuild {bin_name}",
                    ok.protocol
                )));
            }
            Ok(ok)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_stdout_task(
    mut stdout: BufReader<ChildStdout>,
    stderr_task: tokio::task::JoinHandle<()>,
    label: String,
    pending: Arc<Mutex<PendingMap>>,
    alive: Arc<AtomicBool>,
    dead_reason: Arc<Mutex<Option<String>>>,
    stderr_tail: Arc<Mutex<StderrTail>>,
    child_slot: Arc<Mutex<Option<Child>>>,
) {
    tokio::spawn(async move {
        let mut read_err: Option<String> = None;
        loop {
            match read_frame_async(&mut stdout).await {
                Ok(None) => break,
                Ok(Some((FrameKind::Json, payload))) => match decode_response_frame(payload) {
                    Ok(resp) => {
                        let id = resp.id();
                        let tx = pending
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&id);
                        if let Some(tx) = tx {
                            let _ = tx.send(Ok(resp));
                        }
                    }
                    Err(e) => {
                        read_err = Some(e);
                        break;
                    }
                },
                Ok(Some((other, _))) => {
                    read_err = Some(format!("unexpected frame kind {other:?}"));
                    break;
                }
                Err(e) => {
                    read_err = Some(e.to_string());
                    break;
                }
            }
        }

        let was_alive = alive.swap(false, Ordering::AcqRel);
        let maybe_child = child_slot.lock().unwrap_or_else(|e| e.into_inner()).take();

        if let Some(err) = read_err {
            // Protocol or frame error while the runner may still be alive:
            // kill it immediately and fail pending requests before awaiting
            // exit so callers never stall on an orphaned process.
            let mut child_to_reap = maybe_child;
            if let Some(child) = child_to_reap.as_mut() {
                let _ = child.start_kill();
            }

            let tail = stderr_tail.lock().unwrap_or_else(|e| e.into_inner()).text();
            let msg = if tail.is_empty() {
                format!("runner protocol error ({err})")
            } else {
                format!("runner protocol error ({err}): {tail}")
            };

            {
                let mut slot = dead_reason.lock().unwrap_or_else(|e| e.into_inner());
                if slot.is_none() {
                    *slot = Some(msg.clone());
                }
            }
            if was_alive {
                tracing::warn!(model = %label, "{msg}");
            }

            let drained: Vec<_> = pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .drain()
                .collect();
            for (_, tx) in drained {
                let _ = tx.send(Err(MirilError::RunnerCrashed(msg.clone())));
            }

            if let Some(child) = child_to_reap {
                reap_killed_child(child).await;
            }
            let _ = tokio::time::timeout(Duration::from_millis(100), stderr_task).await;
            return;
        }

        let status_text = if let Some(mut child) = maybe_child {
            match tokio::time::timeout(FORCED_REAP_TIMEOUT, child.wait()).await {
                Ok(Ok(s)) => s.to_string(),
                Ok(Err(e)) => format!("wait error: {e}"),
                Err(_) => {
                    let _ = child.start_kill();
                    tokio::spawn(reap_killed_child(child));
                    "stdout closed without exit".into()
                }
            }
        } else {
            "terminated".to_string()
        };

        // Allow stderr reader to finish draining the crash message before reading tail.
        let _ = tokio::time::timeout(Duration::from_millis(100), stderr_task).await;
        let tail = stderr_tail.lock().unwrap_or_else(|e| e.into_inner()).text();

        let msg = if tail.is_empty() {
            format!("runner exited ({status_text})")
        } else {
            format!("runner exited ({status_text}): {tail}")
        };

        {
            let mut slot = dead_reason.lock().unwrap_or_else(|e| e.into_inner());
            if slot.is_none() {
                *slot = Some(msg.clone());
            }
        }
        if was_alive {
            tracing::warn!(model = %label, "{msg}");
        }

        let drained: Vec<_> = pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .collect();
        for (_, tx) in drained {
            let _ = tx.send(Err(MirilError::RunnerCrashed(msg.clone())));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use miril_core::runner::{RunnerResponse, RunnerTimings, TranscribeOk, bytes_to_pcm};

    #[test]
    fn registration_waiting_on_teardown_cannot_escape_pending_drain() {
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let alive = Arc::new(AtomicBool::new(true));
        let mut locked = pending.lock().unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let thread_pending = pending.clone();
        let thread_alive = alive.clone();
        let (tx, mut rx) = oneshot::channel();
        let registration = std::thread::spawn(move || {
            // Simulate the old optimistic health check before teardown.
            assert!(thread_alive.load(Ordering::Acquire));
            started_tx.send(()).unwrap();
            register_pending(&thread_pending, &thread_alive, 1, tx)
        });
        started_rx.recv().unwrap();
        alive.store(false, Ordering::Release);
        locked.clear();
        drop(locked);
        assert!(!registration.join().unwrap());
        assert!(pending.lock().unwrap().is_empty());
        assert!(matches!(
            rx.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropped_request_before_stdin_lock_never_writes_transcribe_frame() {
        // A pipe echo process lets us inspect the exact wire, independently of
        // whether the fake engine happens to process a queued cancellation.
        let mut child = Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let ready: ReadyOk = serde_json::from_value(serde_json::json!({"protocol": 1})).unwrap();
        let inner = Arc::new(ProcessInner {
            label: "wire-test".into(),
            deadline_base: Duration::from_secs(5),
            info: ready.runner_info(child.id().unwrap()),
            ready,
            stdin: Arc::new(tokio::sync::Mutex::new(Some(stdin))),
            pending: Arc::new(Mutex::new(HashMap::new())),
            next_id: AtomicU64::new(1),
            alive: Arc::new(AtomicBool::new(true)),
            dead_reason: Arc::new(Mutex::new(None)),
            stderr_tail: Arc::new(Mutex::new(StderrTail::default())),
            child: Arc::new(Mutex::new(None)),
        });
        let locked = inner.stdin.lock().await;
        let mut request = Box::pin(inner.clone().request(
            |id| {
                serde_json::to_vec(&RunnerRequest::Transcribe { id, language: None })
                    .map_err(FrameError::from)
            },
            Some(RequestBinary::Pcm(vec![0.1; 1600])),
            Duration::from_secs(5),
        ));
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(request.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        drop(request);
        drop(locked);
        let (kind, payload) =
            tokio::time::timeout(Duration::from_secs(2), read_frame_async(&mut stdout))
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        assert_eq!(kind, FrameKind::Json);
        assert_eq!(
            serde_json::from_slice::<RunnerRequest>(&payload).unwrap(),
            RunnerRequest::Cancel { id: 1 }
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), read_frame_async(&mut stdout))
                .await
                .is_err(),
            "cancelled request must not write a Transcribe or PCM frame after Cancel"
        );
        assert!(inner.pending.lock().unwrap().is_empty());
        drop(inner);
        child.kill().await.unwrap();
    }

    #[test]
    fn env_allowlist_strips_secrets() {
        let extra = &["TRANSCRIBE_"];
        assert!(allowed_env_key("PATH", extra));
        assert!(allowed_env_key("HOME", extra));
        assert!(allowed_env_key("LANG", extra));
        assert!(allowed_env_key("XDG_CACHE_HOME", extra));
        assert!(allowed_env_key("TRANSCRIBE_NO_MMAP", extra));
        assert!(!allowed_env_key("TRANSCRIBE_NO_MMAP", &[]));
        assert!(!allowed_env_key("MIRIL_ASR_API_KEY", extra));
        assert!(!allowed_env_key("OPENAI_API_KEY", extra));
        assert!(!allowed_env_key("AWS_SECRET_ACCESS_KEY", extra));
    }

    #[test]
    fn stderr_tail_keeps_last_4kb() {
        let mut tail = StderrTail::default();
        tail.push(&vec![b'a'; 3000]);
        tail.push(&vec![b'b'; 2000]);
        let s = tail.text();
        assert_eq!(s.len(), STDERR_TAIL_MAX);
        assert!(s.ends_with(&"b".repeat(2000)));
        assert!(s.starts_with(&"a".repeat(STDERR_TAIL_MAX - 2000)));
    }

    #[test]
    fn missing_runner_names_path_and_build_command() {
        let dir = std::env::temp_dir().join(format!("mirild-no-runner-{}", std::process::id()));
        let err = runner_binary_path(Some(&dir), "miril-runner-transcribe").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains(&dir.display().to_string()), "{msg}");
        assert!(msg.contains("cargo build"), "{msg}");
    }

    #[test]
    fn decode_response_frame_validates_ok_and_error_envelopes() {
        let ok_bytes = serde_json::to_vec(&serde_json::json!({
            "id": 7,
            "ok": true,
            "text": "hi"
        }))
        .unwrap();
        match decode_response_frame(ok_bytes.clone()).unwrap() {
            ProcessResponse::Ok { id, payload } => {
                assert_eq!(id, 7);
                assert_eq!(payload, ok_bytes);
            }
            ProcessResponse::Err { .. } => panic!("expected Ok"),
        }

        let err_bytes = serde_json::to_vec(&serde_json::json!({
            "id": 8,
            "ok": false,
            "error": { "kind": "invalid_input", "message": "bad" }
        }))
        .unwrap();
        match decode_response_frame(err_bytes).unwrap() {
            ProcessResponse::Err { id, error } => {
                assert_eq!(id, 8);
                assert_eq!(error.kind, RunnerErrorKind::InvalidInput);
                assert_eq!(error.message, "bad");
            }
            ProcessResponse::Ok { .. } => panic!("expected Err"),
        }

        let missing_err = serde_json::to_vec(&serde_json::json!({
            "id": 9,
            "ok": false
        }))
        .unwrap();
        assert!(decode_response_frame(missing_err).is_err());
    }

    #[tokio::test]
    async fn async_codec_roundtrip() {
        let mut wire = Vec::new();
        let req = RunnerRequest::Transcribe {
            id: 5,
            language: Some("en".into()),
        };
        let req_bytes = serde_json::to_vec(&req).unwrap();
        let samples = vec![-0.5f32, 0.0, 0.25, 1.0];
        let binary = RequestBinary::Pcm(samples.clone());
        write_request_async(&mut wire, &req_bytes, Some(&binary))
            .await
            .unwrap();
        let resp = RunnerResponse::Ok {
            id: 5,
            output: TranscribeOk {
                text: "ok".into(),
                language: "en".into(),
                duration_s: 0.25,
                segments: vec![],
                timings: RunnerTimings {
                    mel_ms: 1.0,
                    encode_ms: 2.0,
                    decode_ms: 3.0,
                    run_ms: Some(6.0),
                },
            },
        };
        write_json_async(&mut wire, &resp).await.unwrap();

        let mut cursor = std::io::Cursor::new(wire);
        let (k1, p1) = read_frame_async(&mut cursor).await.unwrap().unwrap();
        assert_eq!(k1, FrameKind::Json);
        assert_eq!(serde_json::from_slice::<RunnerRequest>(&p1).unwrap(), req);

        let (k2, p2) = read_frame_async(&mut cursor).await.unwrap().unwrap();
        assert_eq!(k2, FrameKind::Pcm);
        assert_eq!(bytes_to_pcm(&p2).unwrap(), samples);

        let (k3, p3) = read_frame_async(&mut cursor).await.unwrap().unwrap();
        assert_eq!(k3, FrameKind::Json);
        assert_eq!(serde_json::from_slice::<RunnerResponse>(&p3).unwrap(), resp);

        assert!(read_frame_async(&mut cursor).await.unwrap().is_none());
    }
}
