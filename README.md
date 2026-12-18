# voice-agent-poc

A proof of concept for near-real-time, full-duplex local voice conversation on Apple Silicon using local speech recognition, local LLM streaming, local MLX speech synthesis, acoustic echo cancellation, deterministic turn-taking, and natural barge-in.

## What It Does

`voice-cli` runs a 1:1 spoken conversation completely locally on macOS (Apple Silicon) with no cloud speech or LLM calls:

1. **Full-duplex audio + AEC (`cpal` + `sonora-aec3`):** captures microphone audio and plays assistant audio simultaneously, canceling speaker echo and supporting instant atomic barge-in with soft ducking/fade and short backchannel tolerance.
2. **Streaming VAD (`Silero VAD v6.2.0` via `scriber-engine`):** detects speech onset, pause hysteresis, and end-of-turn framing deterministically through `voice-core`.
3. **Local ASR (`Parakeet TDT 0.6B v3` on Metal via `scriber-engine`):** transcribes each user turn locally with optional custom vocabulary hinting; `voice-cli` automatically downloads and SHA-256-verifies both Silero VAD and Parakeet into `--model-dir` on first run.
4. **Local LLM streaming (`Ollama`):** streams tokens from a local Ollama model (default `qwen4:35b-a3b-dflash2-nvfp4`) and splits output incrementally into speakable clauses (`ClauseSplitter`) so synthesis starts on the first clause instead of waiting for the full reply.
5. **Local MLX TTS (`scripts/tts-worker.py` via `mlx-audio`):** streams 24 kHz PCM over a framed binary stdout protocol (`[tag: u8][len: u32 LE][payload]`) with per-turn cancellation so barge-in cuts off synthesis cleanly. Defaults to `mlx-community/Qwen3-TTS-12Hz-1.7B-CustomVoice-8bit` (preset `qwen3`), supports custom fine-tuned local MLX Qwen3-TTS checkpoints (such as exports from `qwen3-tts-fine-tune`), and supports lightweight alternatives (`qwen3-0.6b`, `chatterbox`, `soprano`, `kokoro`).
6. **Persistent session logging & offline replay:** records every live session's `events.jsonl` and post-AEC `mic.wav` under `~/.local/share/voice-agent-poc/sessions/`, and supports deterministic `--replay <WAV>` evaluation and latency benchmarking.

## Architecture

- **`crates/voice-core`:** pure, deterministic conversational state machine, turn-taking/endpointing logic, barge-in ducking and yield handling, incremental clause splitting, latency instrumentation, and synchronous port traits (`src/ports.rs`). Zero I/O, network, async runtime, OS, or ML dependencies; enforced at 100% line coverage and zero mutation survivors.
- **`crates/voice-engine`:** runtime adapters bridging `voice-core` to full-duplex `cpal` audio + `sonora-aec3`, `scriber-core` / `scriber-engine` streaming Silero VAD and Parakeet ASR, Ollama HTTP streaming, the managed `scripts/tts-worker.py` subprocess, custom vocabulary/pronunciation lexicons, session logging, and offline WAV replay.
- **`crates/voice-cli`:** thin binary shell (`src/main.rs` only) delegating to `voice-engine` and returning `std::process::ExitCode`.
- **Two-way-door seams:** MCP tool execution and two-tier frontier escalation sit behind explicit port traits in `voice-core` so they can evolve independently of the core turn loop.

## Prerequisites

### Runtime (macOS Apple Silicon)

- **Rust `1.99.1`** via `rustup` with components `rustfmt`, `clippy`, and `llvm-tools-preview` (pinned in `rust-toolchain.toml`).
- **Native build tools:** `cmake`, a C++17 `c++` toolchain (Xcode Command Line Tools on macOS), and `pkg-config` (required to compile `scriber-engine` / `transcribe-cpp`; on Linux, also `libssl-dev` and `libasound2-dev`).
- **`uv` and `python3`:** `voice-cli` launches `scripts/tts-worker.py` via `uv run --script`, which resolves its PEP 723 dependencies (`mlx-audio[tts]`, `misaki[en]`, `numpy`) automatically into an isolated cache.
- **Ollama:** running locally (default `http://127.0.0.1:11434`) with your chosen model pulled (default `qwen4:35b-a3b-dflash2-nvfp4`, or override with `--ollama-model`).

### Quality Gate CLIs (Development)

- `cargo-nextest`, `cargo-llvm-cov`, `cargo-sort`, `cargo-machete`, `cargo-deny`, `typos`, and `gitleaks`, plus `cargo-mutants` (macOS `release` gate) and `cog` / `lefthook` (optional local git hooks).

## Quickstart

### 1. Start Ollama and pull a local LLM

```sh
ollama serve &
ollama pull qwen4:35b-a3b-dflash2-nvfp4
```

You can also use any faster or smaller Ollama chat model by passing `--ollama-model <tag>`.

### 2. Build `voice-cli` in release mode

```sh
cargo build --release --locked -p voice-cli
```

### 3. Run a live 1:1 voice conversation

```sh
./target/release/voice-cli
```

On the first run, `voice-cli` automatically downloads and verifies Silero VAD (`ggml-silero-v6.2.0.bin`) and Parakeet TDT 0.6B v3 (`parakeet-tdt-0.6b-v3-q8_0.gguf`) into `~/.local/share/voice-agent-poc/models/` (override with `--model-dir` or `VOICE_MODEL_DIR`), and `uv` warms up `scripts/tts-worker.py` and fetches the default MLX TTS model from Hugging Face.

### 4. Use a custom fine-tuned MLX Qwen3-TTS voice (or alternative preset)

`--tts-model` accepts a short preset alias (`qwen3`, `qwen3-1.7b`, `qwen3-0.6b`, `chatterbox`, `soprano`, or `kokoro`), a Hugging Face MLX repo ID, or a local directory containing an exported MLX checkpoint (for example, an 8-bit checkpoint produced by `qwen3-tts-fine-tune`):

```sh
# Speak with a local fine-tuned MLX Qwen3-TTS checkpoint
./target/release/voice-cli \
  --tts-model /path/to/my-voice-qwen3-tts-8bit \
  --tts-voice my_speaker

# Optionally steer delivery/style on Qwen3-TTS models that support instruct prompts
./target/release/voice-cli \
  --tts-model qwen3 \
  --tts-voice ryan \
  --tts-instruct "Speak in a warm, natural, conversational tone."

# Lightweight fallback for lower-memory Macs
./target/release/voice-cli --tts-model kokoro
```

Note: `--tts-instruct` is forwarded to `scripts/tts-worker.py --instruct` when the loaded model's `generate(...)` accepts an `instruct` parameter. On base-fine-tuned single-speaker checkpoints trained on neutral audio, strong style instructions can shift pitch or room acoustics; omit `--tts-instruct` if you want the checkpoint's natural baseline voice.

### 5. Offline replay, smoke checks, and latency benchmarking

```sh
# Verify all runtime prerequisites (fail closed)
bash scripts/smoke.sh --check

# Deterministic offline replay of a recorded 16 kHz mono WAV through live ASR + Ollama + TTS
./target/release/voice-cli --replay path/to/utterance.wav --json

# Multi-run mouth-to-ear latency benchmark against an 800 ms median budget
bash scripts/bench-latency.sh --wav path/to/utterance.wav --runs 3 --budget-ms 800
```

## CLI Reference

Run `./target/release/voice-cli --help` for the authoritative flag list:

| Flag | Default / Env | Purpose |
| --- | --- | --- |
| `--replay <WAV>` | Live mic/speaker if omitted | Run deterministic offline replay against a WAV file |
| `--ollama-url <URL>` | `http://127.0.0.1:11434` | Local Ollama HTTP base URL |
| `--ollama-model <TAG>` | `qwen4:35b-a3b-dflash2-nvfp4` | Ollama model tag |
| `--tts-model <MODEL>` | `qwen3` (`mlx-community/Qwen3-TTS-12Hz-1.7B-CustomVoice-8bit`) | MLX TTS preset alias, Hugging Face repo ID, or local checkpoint directory |
| `--tts-voice <VOICE>` | Per-model default (`ryan` for Qwen3, `af_heart` for Kokoro) | TTS speaker/voice preset |
| `--tts-instruct <PROMPT>` | None | Optional tone/style instruction prompt for models that support it |
| `--tts-script <PATH>` | `scripts/tts-worker.py` | Path to the Python MLX TTS worker |
| `--model-dir <DIR>` | `VOICE_MODEL_DIR` or `~/.local/share/voice-agent-poc/models` | Speech model cache directory |
| `--log-dir <DIR>` | `VOICE_LOG_DIR` or `~/.local/share/voice-agent-poc/sessions` | Directory for live session logs (`events.jsonl` + `mic.wav`) |
| `--no-log` | Logging enabled | Disable persistent live session logging |
| `--vocab <PATH>` | `VOICE_VOCAB_FILE` or optional `~/.local/share/voice-agent-poc/vocab.json` | Custom ASR/LLM vocabulary and TTS pronunciation JSON |
| `--max-turns <N>` | Unlimited | Exit cleanly after `N` concluded turns |
| `--json` | Human-readable summary | Emit one JSON telemetry object per concluded turn |
| `--credits` | — | Print third-party speech model attributions and exit |

## Custom Vocabulary & Pronunciation Lexicon

Create `~/.local/share/voice-agent-poc/vocab.json` (auto-loaded when present) or pass `--vocab path/to/vocab.json` to bias ASR/LLM spelling for domain terms and rewrite tricky words phonetically before TTS:

```json
{
  "vocabulary": ["Scriber", "Parakeet", "MLX"],
  "pronunciations": {
    "MLX": "M L X",
    "CPAL": "see pal"
  }
}
```

Unknown JSON fields are rejected (`#[serde(deny_unknown_fields)]`), and missing default files are ignored while malformed files fail closed.

## Session Logs

Unless `--no-log` is passed, each live session creates a timestamped directory under `~/.local/share/voice-agent-poc/sessions/` containing:

- `events.jsonl` — schema-versioned `session_start`, state transitions (`idle`, `user_speaking`, `thinking`, `speaking`, `waiting_on_background`), and per-turn telemetry reports.
- `mic.wav` — 16-bit mono PCM recording of post-AEC microphone audio, directly replayable via `--replay`.

## Quality Gates

`scripts/gate.sh` is the definition of done for every change:

```sh
bash scripts/gate.sh pre-commit         # fast staged-index checks (run automatically by lefthook)
bash scripts/gate.sh merge              # branch landing gate: fmt, clippy, architecture checks, nextest, 100% voice-core coverage, doctests, cargo-deny, typos, gitleaks
bash scripts/gate.sh pre-push           # manual pre-push bar (full gate with docs-only skip)
bash scripts/gate.sh full               # comprehensive check with selftests, tz/locale and ambient-state isolation reruns
bash scripts/gate.sh release            # macOS-only release gate: full plus cargo-mutants over voice-core
bash scripts/gate.sh <mode> --plan      # list planned steps without executing or mutating disk
```

See `AGENTS.md` for coding/architecture rules and `docs/quality-gates.md` for detailed gate and lint rationale.

## License

Dual-licensed under either of:

- Apache License, Version 2.0 (`LICENSE-APACHE`)
- MIT License (`LICENSE-MIT`)

at your option. Third-party speech models downloaded at runtime carry their own licenses; run `voice-cli --credits` to inspect attributions.
