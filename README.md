# voice-agent-poc

Proof of concept exploring near-real-time local voice conversation on Apple Silicon (`mbp16`) using local speech, LLM, and synthesis models with deterministic turn-taking and barge-in.

## Architecture

- **`crates/voice-core`:** pure, deterministic turn-taking state machine, framing logic, and synchronous port traits (`src/ports.rs`) with zero I/O, async, network, or OS dependencies.
- **`crates/voice-engine`:** runtime adapters bridging `voice-core` to audio I/O (reusing `scriber-core` and `scriber-engine` from `~/git/scriber`), VAD, STT, local LLM streaming, and TTS.
- **`crates/voice-cli`:** thin binary shell (`src/main.rs` only) delegating to `voice-engine`.

## Phase 1 Stack and Seams

- **Audio and VAD:** `scriber` audio capture/playback plus streaming Silero VAD and CoreAudio AEC on macOS.
- **Speech-to-text:** Parakeet TDT 0.6B v3.
- **Language model:** local Ollama streaming with `qwen4:35b-a3b-dflash2-nvfp4`.
- **Text-to-speech:** local MLX TTS behind a swappable `TtsEngine` port.
- **Two-way-door seams:** explicit interfaces for MCP tool execution and two-tier frontier model escalation.

## Prerequisites

- Rust `1.99.1` via `rustup` with components `rustfmt`, `clippy`, and `llvm-tools-preview` (`rust-toolchain.toml`).
- Native build tools declared in `.vortac/builder.toml`: `cmake`, a C++17 `c++` toolchain, and Linux OpenSSL development headers (`openssl` via `pkg-config`) for `scriber-engine` / `transcribe-cpp`.
- Gate CLIs declared in `.vortac/builder.toml`: `cargo-nextest`, `cargo-llvm-cov`, `cargo-sort`, `cargo-machete`, `cargo-deny`, `typos`, and `gitleaks`, plus `cargo-mutants` (macOS `release` gate) and `cog` / `lefthook` (local git hooks).

## Quality Gates

```sh
bash scripts/gate.sh pre-commit         # staged-index commit checks (run automatically by lefthook)
bash scripts/gate.sh merge              # branch landing gate: static checks, nextest, 100% voice-core coverage, doctests, audits
bash scripts/gate.sh pre-push           # manual pre-push bar (full gate with docs-only skip)
bash scripts/gate.sh full               # comprehensive check with tz/locale and ambient-state isolation reruns
bash scripts/gate.sh release            # macOS-only release gate: full plus cargo mutants over voice-core
bash scripts/gate.sh <mode> --plan      # list planned steps without executing or mutating disk
```

See `AGENTS.md` for operating rules and `docs/quality-gates.md` for full gate and lint documentation.
