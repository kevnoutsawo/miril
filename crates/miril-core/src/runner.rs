//! Subprocess runner wire protocol: length-prefixed framing and JSON messages.
//!
//! Transport (D3): stdin/stdout pipes carrying frames of
//! `[u32 LE length][u8 kind][payload]`, where kind `1` is UTF-8 JSON and
//! kind `2` is raw 16 kHz mono `f32` LE PCM belonging to the preceding JSON
//! request. Blocking `Read`/`Write` helpers live here; `mirild` reuses
//! [`encode_header`] / [`decode_header`] and the message types over Tokio pipes.

use std::io::{ErrorKind, Read, Write};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

use crate::TranscriptionSegment;

/// Wire protocol version. `mirild` rejects a runner reporting any other value.
pub const PROTOCOL_VERSION: u32 = 1;

/// Maximum payload bytes per PCM frame (512 MiB — an hour of 16 kHz f32 PCM is ~230 MB).
pub const MAX_FRAME_LEN: usize = 512 * 1024 * 1024;

/// Maximum payload bytes per JSON frame (1 MiB) so corrupt headers cannot trigger huge allocations.
pub const MAX_JSON_FRAME_LEN: usize = 1024 * 1024;

/// Maximum payload length permitted for `kind`.
pub const fn max_frame_len(kind: FrameKind) -> usize {
    match kind {
        FrameKind::Json => MAX_JSON_FRAME_LEN,
        FrameKind::Pcm => MAX_FRAME_LEN,
    }
}

/// Size of the fixed frame prefix (`u32` LE length + `u8` kind).
pub const FRAME_HEADER_LEN: usize = 5;

/// Frame payload discriminator.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameKind {
    Json = 1,
    Pcm = 2,
}

impl TryFrom<u8> for FrameKind {
    type Error = FrameError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Json),
            2 => Ok(Self::Pcm),
            other => Err(FrameError::UnknownKind(other)),
        }
    }
}

/// Errors produced by frame encoding, decoding, or wire validation.
#[derive(Debug, Error)]
pub enum FrameError {
    #[error("frame payload too large ({len} bytes, max {max})")]
    Oversize { len: usize, max: usize },

    #[error("unknown frame kind {0}")]
    UnknownKind(u8),

    #[error("unexpected end of stream while reading frame")]
    UnexpectedEof,

    #[error("PCM frame length {0} is not a multiple of 4 bytes")]
    InvalidPcmLength(usize),

    #[error("invalid JSON frame: {0}")]
    Json(#[from] serde_json::Error),

    #[error("frame I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Encode the 5-byte frame prefix, rejecting payloads larger than the per-kind limit.
pub fn encode_header(kind: FrameKind, len: usize) -> Result<[u8; FRAME_HEADER_LEN], FrameError> {
    let max = max_frame_len(kind);
    if len > max {
        return Err(FrameError::Oversize { len, max });
    }
    let mut header = [0u8; FRAME_HEADER_LEN];
    header[..4].copy_from_slice(&(len as u32).to_le_bytes());
    header[4] = kind as u8;
    Ok(header)
}

/// Decode and validate a 5-byte frame prefix before allocating a payload buffer.
pub fn decode_header(header: [u8; FRAME_HEADER_LEN]) -> Result<(FrameKind, usize), FrameError> {
    let kind = FrameKind::try_from(header[4])?;
    let len = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
    let max = max_frame_len(kind);
    if len > max {
        return Err(FrameError::Oversize { len, max });
    }
    Ok((kind, len))
}

/// Write one length-prefixed frame and flush the stream.
pub fn write_frame(w: &mut impl Write, kind: FrameKind, payload: &[u8]) -> Result<(), FrameError> {
    let header = encode_header(kind, payload.len())?;
    w.write_all(&header)?;
    w.write_all(payload)?;
    w.flush()?;
    Ok(())
}

/// Serialize `msg` as a JSON frame and flush.
pub fn write_json<T: Serialize>(w: &mut impl Write, msg: &T) -> Result<(), FrameError> {
    let bytes = serde_json::to_vec(msg)?;
    write_frame(w, FrameKind::Json, &bytes)
}

/// Write 16 kHz mono `f32` samples as a PCM frame without an intermediate full-buffer copy.
pub fn write_pcm(w: &mut impl Write, samples: &[f32]) -> Result<(), FrameError> {
    let byte_len = samples.len().checked_mul(4).ok_or(FrameError::Oversize {
        len: usize::MAX,
        max: MAX_FRAME_LEN,
    })?;
    let header = encode_header(FrameKind::Pcm, byte_len)?;
    w.write_all(&header)?;
    // 64 KiB matches Linux's default pipe buffer, minimizing write syscalls
    // while avoiding a heap allocation for the byte representation.
    let mut buf = [0u8; 64 * 1024];
    for chunk in samples.chunks(buf.len() / 4) {
        let out = &mut buf[..chunk.len() * 4];
        for (dst, &sample) in out.chunks_exact_mut(4).zip(chunk) {
            dst.copy_from_slice(&sample.to_le_bytes());
        }
        w.write_all(out)?;
    }
    w.flush()?;
    Ok(())
}

/// Convert `f32` samples into little-endian raw bytes for a PCM frame payload.
pub fn pcm_to_bytes(samples: &[f32]) -> Result<Vec<u8>, FrameError> {
    let byte_len = samples
        .len()
        .checked_mul(4)
        .filter(|&n| n <= MAX_FRAME_LEN)
        .ok_or(FrameError::Oversize {
            len: samples.len().saturating_mul(4),
            max: MAX_FRAME_LEN,
        })?;
    let mut out = Vec::with_capacity(byte_len);
    for &sample in samples {
        out.extend_from_slice(&sample.to_le_bytes());
    }
    Ok(out)
}

/// Decode a raw little-endian PCM frame payload into `f32` samples.
pub fn bytes_to_pcm(bytes: &[u8]) -> Result<Vec<f32>, FrameError> {
    if !bytes.len().is_multiple_of(4) {
        return Err(FrameError::InvalidPcmLength(bytes.len()));
    }
    let mut samples = Vec::with_capacity(bytes.len() / 4);
    for chunk in bytes.chunks_exact(4) {
        samples.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
    Ok(samples)
}

/// Read the next frame from `r`. Returns `Ok(None)` on a clean EOF at a frame
/// boundary, and `Err(FrameError::UnexpectedEof)` on a truncated frame.
pub fn read_frame(r: &mut impl Read) -> Result<Option<(FrameKind, Vec<u8>)>, FrameError> {
    let mut header = [0u8; FRAME_HEADER_LEN];
    let mut got = 0;
    while got < header.len() {
        match r.read(&mut header[got..]) {
            Ok(0) => {
                return if got == 0 {
                    Ok(None)
                } else {
                    Err(FrameError::UnexpectedEof)
                };
            }
            Ok(n) => got += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(FrameError::Io(e)),
        }
    }
    let (kind, len) = decode_header(header)?;
    let mut payload = vec![0u8; len];
    if let Err(e) = r.read_exact(&mut payload) {
        return Err(if e.kind() == ErrorKind::UnexpectedEof {
            FrameError::UnexpectedEof
        } else {
            FrameError::Io(e)
        });
    }
    Ok(Some((kind, payload)))
}

// ── Messages (D4, D7) ────────────────────────────────────────────────

/// Metadata from a live runner subprocess, exposed by `Provider::runner_info`
/// and `/api/ps`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerInfo {
    pub pid: u32,
    pub backend: String,
    pub device: String,
    pub threads: u32,
    pub rss_mb: u64,
    pub vram_mb: u64,
}

/// Payload of a successful startup handshake (`ready: true`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReadyOk {
    pub protocol: u32,
    #[serde(default)]
    pub variant: String,
    #[serde(default)]
    pub backend: String,
    #[serde(default)]
    pub device: String,
    #[serde(default)]
    pub threads: u32,
    #[serde(default)]
    pub languages: Vec<String>,
    #[serde(default)]
    pub can_force_language: bool,
    #[serde(default)]
    pub load_ms: f64,
    #[serde(default)]
    pub warmup_ms: f64,
    #[serde(default)]
    pub rss_mb: u64,
    #[serde(default)]
    pub vram_mb: u64,
}

impl ReadyOk {
    /// Convert handshake fields + child PID into [`RunnerInfo`].
    pub fn runner_info(&self, pid: u32) -> RunnerInfo {
        RunnerInfo {
            pid,
            backend: self.backend.clone(),
            device: self.device.clone(),
            threads: self.threads,
            rss_mb: self.rss_mb,
            vram_mb: self.vram_mb,
        }
    }
}

/// First message sent by a runner after loading and warming up (or on failure).
#[derive(Debug, Clone, PartialEq)]
pub enum ReadyMessage {
    Ok(ReadyOk),
    Err { error: String },
}

#[derive(Serialize)]
struct ReadyOkWire<'a> {
    ready: bool,
    #[serde(flatten)]
    info: &'a ReadyOk,
}

#[derive(Serialize)]
struct ReadyErrWire<'a> {
    ready: bool,
    error: &'a str,
}

impl Serialize for ReadyMessage {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            ReadyMessage::Ok(info) => ReadyOkWire { ready: true, info }.serialize(serializer),
            ReadyMessage::Err { error } => ReadyErrWire {
                ready: false,
                error,
            }
            .serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for ReadyMessage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        let ready = value
            .get("ready")
            .and_then(serde_json::Value::as_bool)
            .ok_or_else(|| serde::de::Error::missing_field("ready"))?;
        if ready {
            let info: ReadyOk = serde_json::from_value(value).map_err(serde::de::Error::custom)?;
            Ok(ReadyMessage::Ok(info))
        } else {
            let error = value
                .get("error")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("runner failed to start")
                .to_string();
            Ok(ReadyMessage::Err { error })
        }
    }
}

/// Request sent from `mirild` to a transcription runner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum RunnerRequest {
    /// Followed immediately by one [`FrameKind::Pcm`] frame.
    Transcribe {
        id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        language: Option<String>,
    },
    /// Cancel a running or queued transcription request.
    Cancel { id: u64 },
}

/// Per-stage compute timings reported by the runner (milliseconds).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct RunnerTimings {
    pub mel_ms: f64,
    pub encode_ms: f64,
    pub decode_ms: f64,
    /// Total wall time spent inside the engine's `session.run()` call.
    /// In `transcribe.cpp` 0.6.0, Parakeet builds/allocates the encoder graph
    /// and computes positional embeddings between `mel_ms` and `encode_ms`, so
    /// `run_ms` exceeds `mel_ms + encode_ms + decode_ms`; tracking it keeps
    /// engine prep separate from pipe IPC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_ms: Option<f64>,
}

impl RunnerTimings {
    /// Sum of the three model compute stages reported by `transcribe.cpp` (ms).
    pub fn compute_ms(&self) -> f64 {
        self.mel_ms + self.encode_ms + self.decode_ms
    }

    /// Total wall time inside `session.run()` (ms), floored at [`Self::compute_ms`].
    pub fn total_compute_ms(&self) -> f64 {
        self.run_ms
            .map_or_else(|| self.compute_ms(), |r| r.max(self.compute_ms()))
    }

    /// Time inside `session.run()` outside `mel + encode + decode` (e.g. per-run
    /// ggml graph build/alloc and positional embeddings in `transcribe.cpp`).
    pub fn prep_ms(&self) -> f64 {
        (self.total_compute_ms() - self.compute_ms()).max(0.0)
    }
}

/// Successful transcription payload returned by the runner.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscribeOk {
    pub text: String,
    pub language: String,
    pub duration_s: f32,
    #[serde(default)]
    pub segments: Vec<TranscriptionSegment>,
    #[serde(default)]
    pub timings: RunnerTimings,
}

/// Structured error kind returned by a runner for a single request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunnerErrorKind {
    Cancelled,
    InvalidInput,
    Inference,
}

/// Error body inside an `ok: false` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerError {
    pub kind: RunnerErrorKind,
    pub message: String,
}

/// Per-request response sent from the runner back to `mirild`.
#[derive(Debug, Clone, PartialEq)]
pub enum RunnerResponse {
    Ok { id: u64, output: TranscribeOk },
    Err { id: u64, error: RunnerError },
}

impl RunnerResponse {
    pub fn id(&self) -> u64 {
        match self {
            RunnerResponse::Ok { id, .. } | RunnerResponse::Err { id, .. } => *id,
        }
    }
}

#[derive(Serialize)]
struct ResponseOkWire<'a> {
    id: u64,
    ok: bool,
    #[serde(flatten)]
    output: &'a TranscribeOk,
}

#[derive(Serialize)]
struct ResponseErrWire<'a> {
    id: u64,
    ok: bool,
    error: &'a RunnerError,
}

impl Serialize for RunnerResponse {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            RunnerResponse::Ok { id, output } => ResponseOkWire {
                id: *id,
                ok: true,
                output,
            }
            .serialize(serializer),
            RunnerResponse::Err { id, error } => ResponseErrWire {
                id: *id,
                ok: false,
                error,
            }
            .serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for RunnerResponse {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        let id = value
            .get("id")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| serde::de::Error::missing_field("id"))?;
        let ok = value
            .get("ok")
            .and_then(serde_json::Value::as_bool)
            .ok_or_else(|| serde::de::Error::missing_field("ok"))?;
        if ok {
            let output: TranscribeOk =
                serde_json::from_value(value).map_err(serde::de::Error::custom)?;
            Ok(RunnerResponse::Ok { id, output })
        } else {
            let err_val = value
                .get("error")
                .cloned()
                .ok_or_else(|| serde::de::Error::missing_field("error"))?;
            let error: RunnerError =
                serde_json::from_value(err_val).map_err(serde::de::Error::custom)?;
            Ok(RunnerResponse::Err { id, error })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// Wraps a reader and returns at most `max_chunk` bytes per `read` call.
    struct ShortReader<'a> {
        data: &'a [u8],
        pos: usize,
        max_chunk: usize,
    }

    impl Read for ShortReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let rem = self.data.len().saturating_sub(self.pos);
            if rem == 0 {
                return Ok(0);
            }
            let n = rem.min(buf.len()).min(self.max_chunk);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    #[test]
    fn json_and_pcm_frames_roundtrip() {
        let mut wire = Vec::new();
        let req = RunnerRequest::Transcribe {
            id: 7,
            language: Some("fr".into()),
        };
        write_json(&mut wire, &req).unwrap();
        let samples: Vec<f32> = vec![-1.0, -0.25, 0.0, 0.5, 1.0, 0.123_456_79];
        write_pcm(&mut wire, &samples).unwrap();

        let ready = ReadyMessage::Ok(ReadyOk {
            protocol: PROTOCOL_VERSION,
            variant: "parakeet-tdt-0.6b-v3".into(),
            backend: "cpu".into(),
            device: "test-cpu".into(),
            threads: 8,
            languages: vec!["en".into(), "fr".into()],
            can_force_language: false,
            load_ms: 912.4,
            warmup_ms: 140.2,
            rss_mb: 820,
            vram_mb: 0,
        });
        write_json(&mut wire, &ready).unwrap();

        let ready_err = ReadyMessage::Err {
            error: "missing model".into(),
        };
        write_json(&mut wire, &ready_err).unwrap();

        let ok_resp = RunnerResponse::Ok {
            id: 7,
            output: TranscribeOk {
                text: "bonjour".into(),
                language: "fr".into(),
                duration_s: 1.5,
                segments: vec![TranscriptionSegment {
                    start: 0.0,
                    end: 1.5,
                    text: "bonjour".into(),
                }],
                timings: RunnerTimings {
                    mel_ms: 2.1,
                    encode_ms: 40.3,
                    decode_ms: 7.0,
                    run_ms: Some(54.4),
                },
            },
        };
        write_json(&mut wire, &ok_resp).unwrap();

        let err_resp = RunnerResponse::Err {
            id: 8,
            error: RunnerError {
                kind: RunnerErrorKind::Cancelled,
                message: "cancelled".into(),
            },
        };
        write_json(&mut wire, &err_resp).unwrap();

        let mut cur = Cursor::new(wire);
        let (k, p) = read_frame(&mut cur).unwrap().unwrap();
        assert_eq!(k, FrameKind::Json);
        assert_eq!(serde_json::from_slice::<RunnerRequest>(&p).unwrap(), req);

        let (k, p) = read_frame(&mut cur).unwrap().unwrap();
        assert_eq!(k, FrameKind::Pcm);
        assert_eq!(bytes_to_pcm(&p).unwrap(), samples);

        let (k, p) = read_frame(&mut cur).unwrap().unwrap();
        assert_eq!(k, FrameKind::Json);
        assert_eq!(serde_json::from_slice::<ReadyMessage>(&p).unwrap(), ready);

        let (k, p) = read_frame(&mut cur).unwrap().unwrap();
        assert_eq!(k, FrameKind::Json);
        assert_eq!(
            serde_json::from_slice::<ReadyMessage>(&p).unwrap(),
            ready_err
        );

        let (k, p) = read_frame(&mut cur).unwrap().unwrap();
        assert_eq!(k, FrameKind::Json);
        assert_eq!(
            serde_json::from_slice::<RunnerResponse>(&p).unwrap(),
            ok_resp
        );

        let (k, p) = read_frame(&mut cur).unwrap().unwrap();
        assert_eq!(k, FrameKind::Json);
        assert_eq!(
            serde_json::from_slice::<RunnerResponse>(&p).unwrap(),
            err_resp
        );

        // Clean EOF after the last frame.
        assert!(read_frame(&mut cur).unwrap().is_none());
    }

    #[test]
    fn frame_split_across_short_reads() {
        let mut wire = Vec::new();
        let req = RunnerRequest::Cancel { id: 42 };
        write_json(&mut wire, &req).unwrap();
        let pcm = vec![0.25f32; 128];
        write_pcm(&mut wire, &pcm).unwrap();

        // 1 byte per read splits the 5-byte header and payload across every byte.
        for chunk in [1usize, 2, 3, 7] {
            let mut reader = ShortReader {
                data: &wire,
                pos: 0,
                max_chunk: chunk,
            };
            let (k1, p1) = read_frame(&mut reader).unwrap().unwrap();
            assert_eq!(k1, FrameKind::Json);
            assert_eq!(serde_json::from_slice::<RunnerRequest>(&p1).unwrap(), req);

            let (k2, p2) = read_frame(&mut reader).unwrap().unwrap();
            assert_eq!(k2, FrameKind::Pcm);
            assert_eq!(bytes_to_pcm(&p2).unwrap(), pcm);

            assert!(read_frame(&mut reader).unwrap().is_none());
        }
    }

    #[test]
    fn oversize_length_rejected_without_allocation() {
        let mut header = [0u8; FRAME_HEADER_LEN];
        header[..4].copy_from_slice(&((MAX_FRAME_LEN as u32) + 1).to_le_bytes());
        header[4] = FrameKind::Json as u8;
        let err = read_frame(&mut Cursor::new(header)).unwrap_err();
        assert!(matches!(err, FrameError::Oversize { .. }), "{err}");

        // Also rejected on encode.
        assert!(matches!(
            encode_header(FrameKind::Pcm, MAX_FRAME_LEN + 1),
            Err(FrameError::Oversize { .. })
        ));
    }

    #[test]
    fn oversize_json_header_rejected_while_pcm_keeps_512_mib_limit() {
        let mut header = [0u8; FRAME_HEADER_LEN];
        header[..4].copy_from_slice(&((MAX_JSON_FRAME_LEN as u32) + 1).to_le_bytes());
        header[4] = FrameKind::Json as u8;
        let err = decode_header(header).unwrap_err();
        assert!(
            matches!(
                err,
                FrameError::Oversize { len, max }
                    if len == MAX_JSON_FRAME_LEN + 1 && max == MAX_JSON_FRAME_LEN
            ),
            "{err}"
        );
        assert!(matches!(
            encode_header(FrameKind::Json, MAX_JSON_FRAME_LEN + 1),
            Err(FrameError::Oversize { max, .. }) if max == MAX_JSON_FRAME_LEN
        ));

        let ok_json = encode_header(FrameKind::Json, MAX_JSON_FRAME_LEN).unwrap();
        assert_eq!(
            decode_header(ok_json).unwrap(),
            (FrameKind::Json, MAX_JSON_FRAME_LEN)
        );
        let ok_pcm = encode_header(FrameKind::Pcm, MAX_JSON_FRAME_LEN + 1).unwrap();
        assert_eq!(
            decode_header(ok_pcm).unwrap(),
            (FrameKind::Pcm, MAX_JSON_FRAME_LEN + 1)
        );
    }

    #[test]
    fn unknown_kind_rejected() {
        for bad_kind in [0u8, 3, 255] {
            let mut wire = vec![0u8; FRAME_HEADER_LEN + 2];
            wire[..4].copy_from_slice(&2u32.to_le_bytes());
            wire[4] = bad_kind;
            let err = read_frame(&mut Cursor::new(wire)).unwrap_err();
            assert!(
                matches!(err, FrameError::UnknownKind(k) if k == bad_kind),
                "{err}"
            );
        }
    }

    #[test]
    fn truncated_frames_and_bad_pcm_rejected() {
        // Truncated header.
        let err = read_frame(&mut Cursor::new([1u8, 0, 0])).unwrap_err();
        assert!(matches!(err, FrameError::UnexpectedEof));

        // Truncated payload.
        let mut wire = encode_header(FrameKind::Json, 10).unwrap().to_vec();
        wire.extend_from_slice(b"short");
        let err = read_frame(&mut Cursor::new(wire)).unwrap_err();
        assert!(matches!(err, FrameError::UnexpectedEof));

        // Non-multiple-of-4 PCM length.
        assert!(matches!(
            bytes_to_pcm(&[0u8; 6]),
            Err(FrameError::InvalidPcmLength(6))
        ));
    }

    #[test]
    fn wire_json_matches_spec_shape() {
        let req = serde_json::to_value(RunnerRequest::Transcribe {
            id: 7,
            language: None,
        })
        .unwrap();
        assert_eq!(req, serde_json::json!({"op": "transcribe", "id": 7}));

        let cancel = serde_json::to_value(RunnerRequest::Cancel { id: 7 }).unwrap();
        assert_eq!(cancel, serde_json::json!({"op": "cancel", "id": 7}));

        let err = serde_json::to_value(ReadyMessage::Err {
            error: "boom".into(),
        })
        .unwrap();
        assert_eq!(err, serde_json::json!({"ready": false, "error": "boom"}));

        // Future protocol version still parses cleanly so mirild can report the mismatch.
        let future: ReadyMessage =
            serde_json::from_str(r#"{"ready": true, "protocol": 99}"#).unwrap();
        assert!(matches!(future, ReadyMessage::Ok(ok) if ok.protocol == 99));
    }
}
