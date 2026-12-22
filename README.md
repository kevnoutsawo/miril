# Miril

[![Made with Slint](https://raw.githubusercontent.com/slint-ui/slint/master/logo/MadeWithSlint-logo-whitebg.png)](https://slint.dev)

**Local voice dictation for Linux, plus `mirild`, a local speech engine with an
OpenAI-compatible API.**

Hold a hotkey, speak, release: Miril transcribes on your machine, can clean the
text up with an LLM, and pastes it into the focused app.

The name derives from Turkish *mırıldanmak* (to murmur softly).

> **Status: Linux CPU developer preview.** Verified end to end on Linux (GNOME 46,
> Wayland). The X11, macOS and Windows code compiles but has not been tested.
> There are no prebuilt binaries yet; build from source.
>
> This README describes only what works today. What is planned, and what comes
> next, is in [docs/ROADMAP.md](docs/ROADMAP.md).

## Try local transcription on Linux

With current stable Rust, CMake, a C++ compiler, pkg-config and OpenSSL development
headers installed, run these commands from the repository root. The first pull
downloads Whisper Tiny. The default server listens on localhost without authentication.

```sh
cargo build --locked --release -p mirild -p miril-runner-transcribe
./target/release/mirild pull whisper:tiny
./target/release/mirild serve
```

In another terminal, substitute your own WAV file.

```sh
curl --fail-with-body http://127.0.0.1:7341/v1/audio/transcriptions \
  -F model=whisper:tiny -F file=@speech.wav
```

## What works today

### Dictation app (`miril`)

- **Push-to-talk.** Hold the hotkey (default `Super+Shift+Space`), speak, release.
- **Speech-to-text** with Whisper (tiny to large-v3), on your CPU through
  whisper.cpp, or with OpenAI's transcription API.
- **Polish** (removes filler words, fixes grammar) through Ollama, LM Studio or
  OpenAI, or off. If polish fails, the raw transcript is pasted instead.
- **Paste into the focused app.** On Wayland: clipboard plus a synthesized
  Ctrl+V, and your previous clipboard is put back. On X11: `xdotool`.
- **Overlay** with a live microphone level, and short sound cues when
  recording starts and when the text is delivered.
- **`miril setup`** detects your CPU, RAM and GPU, recommends models, downloads
  them and writes your config.
- **`miril doctor`** checks the environment, **`miril bench`** times each
  pipeline stage, **`miril settings`** edits the config.
- **API keys** live in the OS keychain, never in the config file.

### Engine (`mirild`)

- A local daemon with OpenAI-style endpoints: `POST /v1/audio/transcriptions`
  (WAV uploads; Whisper `.bin` and Parakeet-TDT-0.6B-v3 GGUF models via the
  crash-isolated `miril-runner-transcribe` subprocess),
  `POST /v1/chat/completions` (through your polish backend), `GET /v1/models`;
  and Ollama-style model management: `/api/pull`, `/api/ps`, `/api/delete`. Also
  `/healthz` and `/openapi.json`.
- Listens on `127.0.0.1:7341` and on a unix socket; refuses requests with an
  unknown `Host` or `Origin`.
- Model manager: downloads pinned to a Hugging Face commit, resumable,
  SHA-256 verified, locked per model so the daemon and the CLI never clash.
- Sorts your machine into a hardware tier (T0–T4) and marks models that are
  too heavy for it.
- CLI: `mirild serve | pull | ls | ps | rm | run | bench`.
- Reference: [docs/API.md](docs/API.md).

The desktop app doesn't use `mirild` yet; it runs its own pipeline.

## Quick start (Linux)

### Prerequisites

- [Rust](https://rustup.rs/) 1.89 or newer
- cmake (whisper.cpp builds with it)
- Debian/Ubuntu packages:

  ```sh
  sudo apt install cmake libasound2-dev libx11-dev libxdo-dev libxtst-dev libxkbcommon-dev libgtk-3-dev
  ```

- On GNOME 47 or older (Wayland): `xclip` or `xsel`, for the clipboard
  fallback described below
- On X11: `xdotool`

### Build and set up

```sh
cargo build --workspace --release
./target/release/miril setup
```

`miril setup`:

1. detects your CPU, RAM and GPU;
2. recommends a speech model and a polish model for that hardware;
3. downloads them, with progress bars;
4. writes `~/.config/miril/config.toml`;
5. on Linux, when run interactively, installs a udev rule for `/dev/uinput`
   and adds you to the `input` group. **Log out and back in** afterwards so the
   group membership applies.

Then run `./target/release/miril`, hold `Super+Shift+Space`, speak, and let go.

If setup picked a GGUF polish model (`backend = "llama-cpp"`), polish actually
runs through Ollama when it is reachable, and is skipped otherwise: llama-cpp
isn't compiled in yet. Point `[polish]` at Ollama, LM Studio or `none` to say
what you mean.

### Models

```sh
miril models list                 # all models, with hardware fit
miril models install whisper-small
miril models remove whisper-small
miril models status               # what's installed
```

### Engine

```sh
./target/release/mirild pull parakeet:0.6b-v3
./target/release/mirild serve
# in another terminal:
curl -s http://127.0.0.1:7341/v1/audio/transcriptions -F file=@speech.wav -F model=parakeet:0.6b-v3
```

`miril-runner-transcribe` must sit next to `mirild` (as `cargo build --workspace --release` produces) or in `[daemon] runner_dir`; it serves both Parakeet and Whisper models for `mirild`.

### Cloud transcription and polish

Set `[asr] backend = "cloud"` with `model = "whisper-1"` (the value of `model`
is sent to OpenAI as is), and/or `[polish] backend = "cloud"` with a
`[polish.cloud] model`. Only OpenAI's API is supported. Keys come from the OS
keychain (service `miril`, accounts `asr.cloud` and `polish.cloud`); the
environment variables `MIRIL_ASR_API_KEY` and `MIRIL_POLISH_API_KEY` override
it. A plaintext `api_key` left in `config.toml` is moved to the keychain on the
next start and removed from the file.

## Configuration

`~/.config/miril/config.toml` is written by `miril setup` and edited with
`miril settings`. Changes apply the next time Miril starts.

```toml
[general]
language = "en"
recording_mode = "push_to_talk"     # the only mode that works today
hotkey = "Super+Shift+Space"
polish_enabled = true

[asr]
backend = "whisper"                 # whisper | cloud (OpenAI)
model = "whisper-small"

[polish]
backend = "ollama"                  # ollama | lmstudio | cloud (OpenAI) | none

[ui]
overlay_position = "bottom_center"  # bottom_center | top_right | none
sound_on_start = true
sound_on_complete = true

[inject]                            # paste timing (ms); tune per compositor
focus_delay_ms = 180                # only when the overlay can take focus
clipboard_settle_ms = 150
restore_delay_ms = 300
```

`overlay_position` applies where the overlay is an X11 or XWayland window; on
native Wayland, macOS and Windows only `none` changes anything.

## Models

The registry (`crates/miril-models/manifest.toml`) lists 13 models. `miril`
uses the short id, `mirild` the `name:tag` reference.

| Id | Reference | Kind | Size | Min RAM | Min tier | Licence | Runs today |
|---|---|---|---|---|---|---|---|
| whisper-tiny | whisper:tiny | speech-to-text | 78 MB | 512 MB | T0 | MIT | yes |
| whisper-base | whisper:base | speech-to-text | 148 MB | 512 MB | T0 | MIT | yes |
| whisper-small | whisper:small | speech-to-text | 488 MB | 1 GB | T1 | MIT | yes (default) |
| whisper-medium | whisper:medium | speech-to-text | 1.5 GB | 2 GB | T2 | MIT | yes |
| whisper-turbo | whisper:large-v3-turbo | speech-to-text | 1.6 GB | 2 GB | T2 | MIT | yes |
| whisper-large-v3 | whisper:large-v3 | speech-to-text | 3.1 GB | 4 GB | T3 | MIT | yes |
| parakeet-tdt-0.6b-v3 | parakeet:0.6b-v3 | speech-to-text (GGUF) | 740 MB | 1.5 GB | T1 | CC-BY-4.0 | yes (`mirild` runner) |
| parakeet-tdt-0.6b-v3-q4 | parakeet:0.6b-v3-q4 | speech-to-text (GGUF) | 485 MB | 1 GB | T0 | CC-BY-4.0 | yes (`mirild` runner) |
| qwen2.5-0.5b-q4 | qwen2.5:0.5b | chat (GGUF) | 491 MB | 1 GB | T0 | Apache-2.0 | download only |
| llama-3.2-1b-q4 | llama3.2:1b | chat (GGUF) | 808 MB | 2 GB | T1 | Llama 3.2 Community | download only |
| gemma-2-2b-q4 | gemma2:2b | chat (GGUF) | 1.7 GB | 3 GB | T1 | Gemma Terms of Use | download only |
| llama-3.2-3b-q4 | llama3.2:3b | chat (GGUF) | 2.0 GB | 4 GB | T2 | Llama 3.2 Community | download only |
| phi-3-mini-q4 | phi3:mini | chat (GGUF) | 2.4 GB | 4 GB | T2 | MIT | download only |

In `mirild`, both Whisper (existing `.bin` weights) and Parakeet TDT 0.6B v3 (by
NVIDIA, CC-BY-4.0, 25 European languages) run on the CPU through the crash-isolated
`miril-runner-transcribe` subprocess. The desktop `miril` app still runs Whisper
in-process until Phase 6. The chat models download, but nothing runs them yet: polish
goes through Ollama, LM Studio or OpenAI, and `mirild` answers `501` for them.

## Platform support

| | Linux, Wayland | Linux, X11 | macOS | Windows |
|---|---|---|---|---|
| Status | Verified (GNOME 46) | Untested | Compiles, untested | Compiles, untested |
| Audio capture | cpal (ALSA, through PipeWire's ALSA plugin) | cpal (ALSA) | cpal (CoreAudio) | cpal (WASAPI) |
| Global hotkey | evdev | evdev, then `global-hotkey` | `global-hotkey` | `global-hotkey` |
| Paste | clipboard + uinput Ctrl+V | `xdotool type` | `pbcopy` + `osascript` | PowerShell |
| Clipboard restored | yes | n/a (types the text) | no | no |
| System tray | none | `tray-icon` | `tray-icon` | `tray-icon` |
| Overlay | Slint, through XWayland | Slint | Slint | Slint |

### Linux / Wayland notes

Wayland deliberately restricts global input and injection, so Miril uses
lower-level mechanisms that need a one-time permission setup (done by
`miril setup` when run interactively):

- **Global hotkey** uses `evdev`, reading `/dev/input/event*` directly. This
  needs your user in the `input` group, which also lets any program you run
  read your keystrokes. The `global-hotkey` crate is **never** used on
  Wayland: under XWayland its `XGrabKey` collides with the compositor and
  aborts the process.
- **Pasting** copies to the clipboard and synthesizes Ctrl+V through a
  `uinput` virtual keyboard (works on any compositor, including GNOME/Mutter,
  where `wtype` can't). This needs write access to `/dev/uinput`, which the
  udev rule grants to the `input` group.
- **Clipboard**: native Wayland data-control (`wl-clipboard`) is tried first
  (KDE, wlroots, GNOME 48+). GNOME 47 and older implement neither
  `wlr-data-control` nor `ext-data-control`, so Miril falls back to the X11
  `CLIPBOARD` selection through XWayland (install `xclip` or `xsel`), which
  Mutter bridges to native Wayland apps.
- **Overlay**: the dictation process draws through XWayland, with the overlay
  as an override-redirect window: it never takes keyboard focus (so
  `focus_delay_ms` is skipped), stays above other windows, and sits at
  `overlay_position` on the primary monitor. With fractional scaling it is
  upscaled and slightly soft unless Mutter's `xwayland-native-scaling` is on.
  `MIRIL_NATIVE_WAYLAND=1` keeps it native: crisp, but it takes focus and
  Mutter places it. `miril settings` always stays native. On native Wayland
  without a usable EGL, Slint's software renderer is used (an explicit
  `SLINT_BACKEND` wins).
- **Terminals** usually paste with Ctrl+Shift+V rather than Ctrl+V, so
  dictating into a terminal may not paste.

Run `miril doctor` to check all of the above at once.

## Architecture

```mermaid
graph LR
    HK[Global hotkey] --> AU[miril-audio]
    AU -->|audio| ASR[miril-asr]
    ASR -->|transcript| PL[miril-polish]
    PL -->|text| INJ[miril-inject]
    INJ -->|paste| APP[Focused app]

    CORE[miril-core] -.->|config & types| AU
    CORE -.-> ASR
    CORE -.-> PL
    CORE -.-> INJ

    MOD[miril-models] -.->|model registry| ASR
    UI[miril-ui] -.->|overlay & settings| CORE
```

| Crate | What it does today |
|---|---|
| `miril-core` | Config, pipeline states, hotkey backends, capability traits, routing policy, stage timing |
| `miril-audio` | Audio capture (cpal), resampling, WAV decoding |
| `miril-asr` | Whisper through whisper.cpp (local), OpenAI transcription API |
| `miril-polish` | Passthrough, Ollama, LM Studio, OpenAI |
| `miril-inject` | Paste: uinput + clipboard (Wayland), `xdotool` (X11), `osascript` (macOS), PowerShell (Windows) |
| `miril-models` | Hardware profiler and tiers, model registry, verified downloads |
| `miril-ui` | The `miril` binary: overlay, tray, settings window, CLI |
| `mirild` | The engine daemon and its CLI |
| `miril-runner-transcribe` | Subprocess transcription runner (`transcribe.cpp`) serving Parakeet GGUF and Whisper `.bin` models |

A dictation moves through `Idle → Listening → Transcribing → Polishing →
Injecting → Idle`; Polishing is skipped when polish is off. A dictation can't
be cancelled yet.

## Development

```sh
cargo test --workspace --exclude miril-ui   # miril-ui needs a display server
cargo clippy --workspace
cargo fmt --all
```

## Contributing

Contributions are welcome. See [CONTRIBUTING.md](CONTRIBUTING.md) for setup,
checks, and the DCO sign-off (`git commit -s`) every commit needs. Planned work
and known gaps are in [docs/ROADMAP.md](docs/ROADMAP.md).

## License

MIT License. See [LICENSE](LICENSE) for details. Third-party components and
their licenses are listed in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
The GUI is built with [Slint](https://slint.dev), used under the Slint
Royalty-free License 2.0.

## Author

**Kevin Noutsawo**: [GitHub](https://github.com/kevnoutsawo)
