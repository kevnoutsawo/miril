//! Pipe-level tests of `miril-runner-transcribe --fake` (no model download).

use std::io::Write;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use miril_core::runner::{
    FRAME_HEADER_LEN, FrameKind, MAX_FRAME_LEN, PROTOCOL_VERSION, ReadyMessage, RunnerErrorKind,
    RunnerRequest, RunnerResponse, read_frame, write_json, write_pcm,
};

fn spawn_fake(extra_args: &[&str]) -> Child {
    Command::new(env!("CARGO_BIN_EXE_miril-runner-transcribe"))
        .arg("--fake")
        .args(extra_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn miril-runner-transcribe")
}

fn read_json_frame<T: serde::de::DeserializeOwned>(r: &mut impl std::io::Read) -> T {
    let (kind, payload) = read_frame(r)
        .expect("read frame")
        .expect("expected frame before EOF");
    assert_eq!(kind, FrameKind::Json);
    serde_json::from_slice(&payload).expect("parse JSON frame")
}

#[test]
fn fake_handshake_transcribe_and_clean_eof() {
    let mut child = spawn_fake(&["--threads", "4"]);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();

    let ready: ReadyMessage = read_json_frame(&mut stdout);
    match ready {
        ReadyMessage::Ok(ok) => {
            assert_eq!(ok.protocol, PROTOCOL_VERSION);
            assert_eq!(ok.variant, "fake");
            assert_eq!(ok.backend, "cpu");
            assert_eq!(ok.threads, 4);
        }
        other => panic!("expected ReadyMessage::Ok, got {other:?}"),
    }

    for (id, n_samples, lang) in [(1, 16_000usize, Some("fr")), (2, 8_000, None)] {
        write_json(
            &mut stdin,
            &RunnerRequest::Transcribe {
                id,
                language: lang.map(str::to_string),
            },
        )
        .unwrap();
        write_pcm(&mut stdin, &vec![0.1f32; n_samples]).unwrap();

        let resp: RunnerResponse = read_json_frame(&mut stdout);
        match resp {
            RunnerResponse::Ok { id: got_id, output } => {
                assert_eq!(got_id, id);
                assert_eq!(output.text, format!("fake: {n_samples} samples"));
                assert_eq!(output.language, lang.unwrap_or("en"));
                assert!((output.duration_s - (n_samples as f32 / 16_000.0)).abs() < 1e-4);
                assert_eq!(output.segments.len(), 1);
            }
            other => panic!("expected Ok response, got {other:?}"),
        }
    }

    // Closing stdin asks the runner to exit 0 cleanly.
    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success(), "expected exit 0, got {status}");
}

#[test]
fn fake_language_capability_flags_reflect_forced_vs_implicit_models() {
    // Implicit-language model (Parakeet-style): can_force_language = false, empty detected language.
    let mut child = spawn_fake(&["--fake-no-force-language", "--fake-detect-language", ""]);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();

    let ready: ReadyMessage = read_json_frame(&mut stdout);
    match ready {
        ReadyMessage::Ok(ok) => assert!(!ok.can_force_language),
        other => panic!("expected ReadyMessage::Ok, got {other:?}"),
    }
    write_json(
        &mut stdin,
        &RunnerRequest::Transcribe {
            id: 1,
            language: Some("fr".into()),
        },
    )
    .unwrap();
    write_pcm(&mut stdin, &vec![0.1f32; 1600]).unwrap();
    let resp: RunnerResponse = read_json_frame(&mut stdout);
    match resp {
        RunnerResponse::Ok { id: 1, output } => assert_eq!(output.language, ""),
        other => panic!("expected Ok response, got {other:?}"),
    }
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn fake_cancel_running_and_queued_requests() {
    let mut child = spawn_fake(&["--fake-delay-ms", "5000"]);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();

    let ready: ReadyMessage = read_json_frame(&mut stdout);
    assert!(matches!(ready, ReadyMessage::Ok(_)));

    // Enqueue 1 (starts running immediately with 5 s delay), 2 (queued), and 3 (queued).
    for id in [1u64, 2, 3] {
        write_json(
            &mut stdin,
            &RunnerRequest::Transcribe { id, language: None },
        )
        .unwrap();
        write_pcm(&mut stdin, &vec![0.0f32; 160]).unwrap();
    }

    // Give the compute thread a moment to pick up request 1.
    std::thread::sleep(Duration::from_millis(50));

    let started = Instant::now();
    // Cancel queued request 2, then cancel running request 1, then cancel queued 3.
    write_json(&mut stdin, &RunnerRequest::Cancel { id: 2 }).unwrap();
    write_json(&mut stdin, &RunnerRequest::Cancel { id: 1 }).unwrap();
    write_json(&mut stdin, &RunnerRequest::Cancel { id: 3 }).unwrap();

    let mut cancelled_ids = Vec::new();
    for _ in 0..3 {
        let resp: RunnerResponse = read_json_frame(&mut stdout);
        match resp {
            RunnerResponse::Err { id, error } => {
                assert_eq!(error.kind, RunnerErrorKind::Cancelled);
                cancelled_ids.push(id);
            }
            other => panic!("expected cancelled response, got {other:?}"),
        }
    }
    cancelled_ids.sort_unstable();
    assert_eq!(cancelled_ids, vec![1, 2, 3]);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "cancellation waited for full 5 s delay: {:?}",
        started.elapsed()
    );

    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn fake_crash_after_aborts_with_stderr() {
    let mut child = spawn_fake(&["--fake-crash-after", "1"]);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();

    let ready: ReadyMessage = read_json_frame(&mut stdout);
    assert!(matches!(ready, ReadyMessage::Ok(_)));

    write_json(
        &mut stdin,
        &RunnerRequest::Transcribe {
            id: 1,
            language: None,
        },
    )
    .unwrap();
    write_pcm(&mut stdin, &vec![0.0f32; 160]).unwrap();

    // Runner aborts before sending a response -> EOF on stdout.
    assert!(read_frame(&mut stdout).unwrap().is_none());
    let out = child.wait_with_output().unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("deliberate crash"), "stderr was: {stderr}");
}

#[test]
fn oversize_frame_terminates_runner() {
    let mut child = spawn_fake(&[]);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();

    let ready: ReadyMessage = read_json_frame(&mut stdout);
    assert!(matches!(ready, ReadyMessage::Ok(_)));

    let mut bad_header = [0u8; FRAME_HEADER_LEN];
    bad_header[..4].copy_from_slice(&((MAX_FRAME_LEN as u32) + 1).to_le_bytes());
    bad_header[4] = FrameKind::Json as u8;
    stdin.write_all(&bad_header).unwrap();
    stdin.flush().unwrap();

    let out = child.wait_with_output().unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("too large"), "stderr was: {stderr}");
}

#[test]
fn missing_model_writes_ready_error_and_exits_nonzero() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_miril-runner-transcribe"))
        .args(["--model", "/nonexistent/miril-missing-model.gguf"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn runner");
    let mut stdout = child.stdout.take().unwrap();
    let ready: ReadyMessage = read_json_frame(&mut stdout);
    assert!(matches!(ready, ReadyMessage::Err { .. }), "{ready:?}");
    let status = child.wait().unwrap();
    assert!(!status.success());
}
