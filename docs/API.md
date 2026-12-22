# mirild HTTP API

`mirild` is Miril's engine daemon. It speaks a subset of the OpenAI API (so
OpenAI SDKs and tools work by changing the base URL) and Ollama-style model
management. The machine-readable contract is served at `GET /openapi.json`
(OpenAPI 3.1).

```sh
mirild serve                 # desktop profile: 127.0.0.1:7341 + unix socket
mirild pull whisper:tiny     # 78 MB (Whisper .bin; miril-runner-transcribe subprocess)
mirild pull parakeet:0.6b-v3 # 740 MB (Parakeet TDT 0.6B v3 by NVIDIA, CC-BY-4.0; runner subprocess)
```

All examples use `U=http://127.0.0.1:7341`.

## Transports

| Transport | Address | Who can reach it |
|---|---|---|
| TCP | `127.0.0.1:<port>` (`[daemon] port`, default 7341) | Any local process, any local user |
| Unix socket | `$XDG_RUNTIME_DIR/miril/mirild.sock` | Only you: the directory is `0700`, the socket `0600` |

The socket is the safer channel for the desktop app and scripts: file
permissions keep other users on the machine out, which TCP on loopback cannot
do. Same API on both:

```sh
curl --unix-socket "$XDG_RUNTIME_DIR/miril/mirild.sock" http://localhost/healthz
```

`--profile server --bind 0.0.0.0:7341` listens on a network address. It has
**no authentication until the Phase 5 API key** and prints a warning; only run it behind
a trusted network boundary.

## Browser access (Host and Origin checks)

A web page in your browser can send requests to `127.0.0.1`. Two checks stop a
malicious page from driving the daemon:

- **Host allowlist.** DNS rebinding points an attacker's domain at 127.0.0.1;
  the request then carries `Host: attacker.example`. Only `localhost`,
  `127.0.0.1`, `[::1]` and `[daemon] allowed_hosts` are served, anything else
  gets `403`.
- **Origin allowlist.** Any request carrying an `Origin` header not listed in
  `[daemon] cors_origins` gets `403`, including multipart POSTs that browsers
  send without a CORS preflight. Refusing (instead of just omitting CORS
  headers) means a page cannot even make the daemon do work blind.
  curl and SDKs send no `Origin` and are unaffected.

```sh
curl -i -H 'Host: evil.example' $U/healthz            # 403
curl -i -H 'Origin: https://evil.example' $U/v1/models
# 403 {"error":{"message":"origin not allowed (add it to [daemon] cors_origins)","type":"forbidden"}}
```

To let a local web UI in, list its exact origin (no wildcards):

```toml
[daemon]
cors_origins = ["http://localhost:5173"]
```

Allowed origins get `Access-Control-Allow-Origin` and a `204` preflight for
`GET, POST, DELETE` with headers `content-type, authorization, x-miril-priority`.

## Errors

`/v1/*` uses the OpenAI shape, `/api/*` the Ollama shape:

```json
{"error":{"message":"model 'x' is not available — see GET /v1/models","type":"model_not_found"}}
{"error":"model 'whisper:large-v3' is not pulled"}
```

| Status | Meaning |
|---|---|
| 400 | Bad field (format, language, keep_alive, missing file) |
| 403 | Host/Origin refused, or model denied by the routing policy |
| 404 | Unknown or not-pulled model |
| 409 | A pull or delete of that model is already running (this or another process) |
| 413 | Upload over `max_upload_mb` (transcriptions) or 1 MiB (JSON endpoints) |
| 415 | Audio is not WAV |
| 500 | Server error, missing runner binary, or runner protocol mismatch (message includes fix) |
| 501 | Chat with a registry GGUF model (needs the Phase 4 llama.cpp runner) |
| 502 | Runner subprocess crashed (`type: "runner_crashed"`, includes stderr tail) |
| 503 | No model available under the policy, or not enough free RAM to load one |
| 504 | Runner subprocess exceeded deadline (`type: "runner_timeout"`) |

## Endpoints

### `GET /healthz`

```sh
curl -s $U/healthz
# {"fingerprint":"3326186431f2c056","profile":"desktop","status":"ok","tier":"T1","version":"0.1.0"}
```

`tier` is the hardware tier (T0–T4, see `docs/ROADMAP.md`). `fingerprint`
identifies the hardware (not its load) and keys future auto-tune results.

### `GET /openapi.json`

```sh
curl -s $U/openapi.json | jq '.paths | keys'
```

### `GET /v1/models`

Models you can call right now: pulled transcription models (the configured
default first), the cloud transcriber if routing allows it and a key is set,
and the chat model `miril-polish`.

```sh
curl -s $U/v1/models
# {"object":"list","data":[
#   {"id":"whisper:tiny","object":"model","created":0,"owned_by":"miril","capability":"transcribe","local":true},
#   {"id":"miril-polish","object":"model","created":0,"owned_by":"miril","capability":"chat","local":true}]}
```

### `POST /v1/audio/transcriptions`

Multipart form, OpenAI-compatible.

| Field | Default | Notes |
|---|---|---|
| `file` | required | WAV only in this build (PCM or float, any rate/channels; resampled to 16 kHz mono) |
| `model` | routing default | `parakeet:0.6b-v3` (Parakeet TDT 0.6B v3 by NVIDIA, CC-BY-4.0), `parakeet:0.6b-v3-q4`, `whisper:tiny`, a legacy id, or `""`/`whisper-1`/`default` for the default |
| `response_format` | `json` | `json`, `text`, `verbose_json` |
| `language` | `[general] language` | ISO 639-1 code supported by the chosen model (`400` with supported list otherwise), or `auto` to detect. Multilingual Whisper forces the requested code (or auto-detects on `auto`; 99 languages on `tiny`–`medium`, 100 including `yue` on `large-v3`/`large-v3-turbo`, enforced at runtime). Parakeet TDT 0.6B v3 supports 25 European languages automatically (`can_force_language: false`): a listed code is accepted as a hint, and `transcribe.cpp` 0.6.0 leaves response `language` empty because the model emits no language-ID token |
| `keep_alive` | `[daemon] keep_alive` | `5m`, `30s`, `1h30m`, `0` (unload after this request), `-1` (never unload) |
| `prompt`, `temperature`, `timestamp_granularities` | | Accepted and ignored |

Header `X-Miril-Priority: dictation` marks the desktop hotkey path: it jumps
the inference queue ahead of API requests and its model is never evicted to
make room for an API model.

```sh
curl -s $U/v1/audio/transcriptions -F file=@speech.wav -F model=whisper:tiny
# {"text":"Hello, this is a short benchmark of the Miril dictation pipeline ..."}

curl -s $U/v1/audio/transcriptions -F file=@speech.wav -F response_format=text

curl -s $U/v1/audio/transcriptions -F file=@speech.wav \
  -F response_format=verbose_json -F language=auto -F keep_alive=10m
# {"task":"transcribe","language":"en","duration":5.15,"model":"whisper:tiny",
#  "text":"...","segments":[{"id":0,"start":0.0,"end":4.6,"text":"..."}]}

curl -s $U/v1/audio/transcriptions -F file=@speech.wav -F language=fr \
  -H 'X-Miril-Priority: dictation'
```

Every response carries a `Server-Timing` header (milliseconds):

```
# miril-runner-transcribe (Parakeet or Whisper)
server-timing: load;dur=0.00, queue;dur=0.00, ipc;dur=0.65, prep;dur=0.23, mel;dur=16.17, encode;dur=247.24, decode;dur=163.41, asr;dur=429.31

# cloud provider (no subprocess runner stages)
server-timing: load;dur=0.0, queue;dur=0.0, asr;dur=657.4
```

`load` = model load + runner warm-up (`0` when resident or preloaded), `queue` = wait
for an inference slot (`[daemon] parallel`), `asr` = the full `transcribe()` call.
Runner models also report `ipc` (pipe transfer + framing), `prep` (per-run ggml graph
build/allocation inside `transcribe.cpp` outside its three stage timers), `mel`,
`encode`, and `decode`. Both Whisper (via `transcribe.cpp` 0.6.0's single-encoder-pass
language detection) and Parakeet run through `miril-runner-transcribe`.

With the OpenAI Python SDK:

```python
from openai import OpenAI
client = OpenAI(base_url="http://127.0.0.1:7341/v1", api_key="unused")
print(client.audio.transcriptions.create(model="whisper:tiny", file=open("speech.wav", "rb")).text)
```

### `POST /v1/chat/completions`

Chat runs through `miril-polish`: the polish backend from `config.toml`
(Ollama, LM Studio or OpenAI). Registry GGUF models (`llama3.2:1b`, ...)
return `501` until the Phase 4 ggml runner. Message `content` may be a string
or an array of `{"type":"text","text":...}` parts; roles `system`,
`developer`, `user`, `assistant`.

```sh
curl -s $U/v1/chat/completions -H 'Content-Type: application/json' -d '{
  "model": "miril-polish",
  "messages": [{"role": "user", "content": "um so basically fix this sentence"}]
}'
# {"id":"chatcmpl-...","object":"chat.completion","created":...,"model":"miril-polish",
#  "choices":[{"index":0,"message":{"role":"assistant","content":"..."},"finish_reason":"stop"}]}
```

Streaming (Server-Sent Events, OpenAI chunk format, ends with `data: [DONE]`):

```sh
curl -sN $U/v1/chat/completions -H 'Content-Type: application/json' -d '{
  "model": "miril-polish", "stream": true,
  "messages": [{"role": "user", "content": "hello"}]
}'
# data: {"object":"chat.completion.chunk","choices":[{"index":0,"delta":{"role":"assistant","content":"Hello"},"finish_reason":null}],...}
# data: {"object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],...}
# data: [DONE]
```

### `POST /api/pull`

Downloads a registry model from its pinned Hugging Face commit and verifies
the SHA-256. Body: `{"model": "<name:tag>"}` (`name` also accepted), optional
`"stream": false`. Streams NDJSON progress by default:

```sh
curl -s $U/api/pull -d '{"model":"whisper:base"}'
# {"status":"pulling manifest"}
# {"status":"pulling 60ed5bc3dd14","digest":"sha256:60ed...","total":147951465,"completed":52428800}
# {"status":"verifying sha256 digest"}
# {"status":"success"}

curl -s $U/api/pull -d '{"model":"whisper:base","stream":false}'
# {"status":"success"}
```

- Already pulled: the file is re-verified, then `success`.
- Interrupted (Ctrl-C, network drop, client disconnect): the download stops
  and the `.partial` file is kept; the next pull resumes from it.
- Only one pull per model at a time, across processes: a second pull or a
  delete gets `409` while another `mirild` (daemon or CLI) holds the model's
  lock file.

### `GET /api/ps`

Loaded models.

```sh
curl -s $U/api/ps
# {"models":[{"name":"parakeet:0.6b-v3","model":"parakeet:0.6b-v3","size":1143996416,"size_vram":0,
#   "digest":"5859f779...","expires_at":"2026-12-16T03:11:17Z","in_use":false,
#   "backend":"cpu","device":"12th Gen Intel(R) Core(TM) i7-1255U","threads":10,"pid":2416320,
#   "details":{"capability":"transcribe","license":"CC-BY-4.0"}}]}
```

`size` is the larger of the manifest RAM estimate and the runner's measured `rss + vram`
(`size_vram` is populated from the runner's VRAM usage, `0` on CPU); `expires_at` is
`null` for `keep_alive=-1`. Subprocess runner models also include `backend`, `device`,
`threads`, and `pid`.

### `DELETE /api/delete`

Unloads the model and removes its file (and any partial download).

```sh
curl -s -X DELETE $U/api/delete -d '{"model":"whisper:base"}'   # 200, empty body
```

## CLI

The CLI talks to the daemon when one is running, otherwise works on the model
directory directly (the per-model lock keeps the two from clashing).

```sh
mirild ls                         # registry: size, licence, tier, installed
mirild pull whisper:small
mirild ps
mirild rm whisper:small
mirild run whisper:tiny speech.wav             # via miril-runner-transcribe, no daemon
mirild bench --wav speech.wav -n 20 --model whisper:tiny
```

`bench` prints the first (cold) request, then p50/p90/p95 per `Server-Timing`
stage (including `ipc`, `prep`, `mel`, `encode`, and `decode` for runner models)
plus an `engine overhead` summary line checked against the 5 ms p50 budget (and
1 ms p50 IPC budget).

## Configuration (`~/.config/miril/config.toml`)

```toml
[daemon]
port = 7341
allowed_hosts = []        # extra Host names (server profile: its DNS name)
cors_origins = []         # browser origins allowed in; empty = none
keep_alive = "5m"         # idle time before a model unloads
parallel = 1              # concurrent local inferences (they share the cores)
max_upload_mb = 25
memory_reserve_mb = 1024  # RAM kept free for the rest of the system
runner_threads = 0        # 0 = auto (physical core count)
runner_backend = "auto"   # auto | cpu | vulkan
runner_dir = ""           # empty = next to the mirild executable (never PATH)
# preload = true          # omitted = true in desktop profile, false in server profile

[daemon.routing]          # per capability: local_only | prefer_local | cloud
transcribe = "local_only"
chat = "local_only"
```

When `preload` is enabled (desktop profile default) and `[asr] model` resolves to a
pulled runner model, `mirild` loads and warms it up in the background at startup with
dictation priority so the first request pays `load = 0 ms`.

`local_only` refuses cloud providers outright (403), `prefer_local` uses cloud
only when nothing local is available, `cloud` uses cloud providers only. There is never a
silent fallback from local to cloud.

Environment: `TRANSCRIBE_*` variables are forwarded to `miril-runner-transcribe`.
`RUST_LOG=mirild=debug` for verbose logs.

## Real-model and IPC tests (`#[ignore]`)

Normal `cargo test --workspace` runs all runner lifecycle tests with the debug `--fake`
runner and needs no model downloads. Additional real-model and IPC tests are `#[ignore]`
and run on demand:

```sh
# Pulls parakeet:0.6b-v3 (~740 MB) if absent and transcribes English + French samples.
# Optional overrides: MIRIL_TEST_EN_WAV=/path/en.wav MIRIL_TEST_FR_WAV=/path/fr.wav
# Uses already-installed whisper:tiny weights (no download) through the HTTP API.
# Optional override: MIRIL_TEST_WHISPER_WAV=/path/speech.wav
cargo build --release -p mirild -p miril-runner-transcribe
cargo test --release -p mirild --test runner_real -- --ignored --nocapture

# IPC micro-benchmark: 200 round trips of 10 s PCM (640 KB) through the debug --fake runner.
cargo test -p mirild --test runner_lifecycle ipc_microbenchmark -- --ignored --nocapture
```
