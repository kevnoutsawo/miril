# Contributing to Miril

Thanks for helping. This file covers what you need to get a change merged.

## Developer Certificate of Origin (DCO)

Every commit must be signed off:

```sh
git commit -s -m "fix(asr): handle empty buffers"
```

`-s` appends `Signed-off-by: Your Name <you@example.com>` to the message. By
adding it you certify the [Developer Certificate of Origin](https://developercertificate.org/):
you wrote the change, or otherwise have the right to submit it under the
project's license. There is no CLA; you keep your copyright.

Forgot it? `git commit --amend -s` fixes the last commit, and
`git rebase --signoff main` fixes every commit on your branch.

## Licensing of contributions

The core is MIT-licensed (see [LICENSE](LICENSE)). A future `ee/` directory
will hold source-available enterprise features under a separate license (see
[docs/ROADMAP.md](docs/ROADMAP.md)). Contributions outside `ee/` are accepted
under MIT.

If you add a dependency, check that its license is permissive and compatible
with MIT, and update [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

## Development setup

You need:

- **Rust stable** via [rustup](https://rustup.rs/), with `clippy` and `rustfmt`.
- **CMake** and a C/C++ compiler. `whisper-rs` and `llama-cpp-2` build
  whisper.cpp and llama.cpp from source.
- **Linux system libraries** (Debian/Ubuntu names, same set CI installs):

  ```sh
  sudo apt-get install -y cmake build-essential libasound2-dev libx11-dev \
    libxdo-dev libxtst-dev libxkbcommon-dev libgtk-3-dev libdbus-1-dev
  ```

## Checks

Run these before opening a pull request. CI runs the same set:

```sh
cargo fmt --all -- --check
cargo clippy --workspace -- -D warnings
cargo test --workspace --exclude miril-ui
```

`miril-ui` is excluded from tests because linking it needs a display server.
If you have one, run `cargo test -p miril-ui` too.

## Pull requests

1. Fork and create a branch from `main`.
2. Keep each PR focused on one change. Use
   [Conventional Commits](https://www.conventionalcommits.org/) messages
   (`feat(ui): ...`, `fix(asr): ...`).
3. Make sure every commit is signed off and the checks above pass.
