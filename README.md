# voice-agent-poc

A proof of concept for near-real-time, full-duplex local voice conversation on Apple Silicon using local speech recognition, local LLM streaming, local MLX speech synthesis, acoustic echo cancellation, deterministic turn-taking, and natural barge-in.

## What It Does

`voice-cli` runs a 1:1 spoken conversation completely locally on macOS (Apple Silicon) with no cloud speech or LLM calls:

1. **Full-duplex audio + AEC (`cpal` + `sonora-aec3`):** captures microphone audio and plays assistant audio simultaneously, canceling speaker echo and supporting instant atomic barge-in with soft ducking/fade and short backchannel tolerance.
2. **Streaming VAD (`Silero VAD v6.3` via `scriber-engine`):** detects speech onset, pause hysteresis, and end-of-turn framing deterministically through `voice-core`.
3. **Local ASR (on Metal via `scriber-engine`):** transcribes each user turn locally with optional custom vocabulary hinting. The language you speak (`--input-language`) picks the recognizer: `Parakeet TDT 0.6B v3` for English, German, French, Spanish, Italian, Portuguese and Russian, and `Qwen3-ASR 1.7B` (a 2.19 GB download) for Chinese, Japanese and Korean. If you speak two languages in one session (`--second-input-language`), any pair uses `Qwen3-ASR 1.7B`. Silero VAD is built into the program and written to `--model-dir`; `voice-cli` automatically downloads and SHA-256-verifies the recognizer it needs into the same folder on first use. An app calls `recognizer_download_size` and `download_recognizer` to do this with progress and cancellation; `start_live` never downloads Qwen3-ASR itself.
4. **Local LLM streaming & Talos harness (`Talos` over `Ollama`):** defaults to the embedded Talos harness (`--llm-backend talos`, with `--llm-backend ollama` preserved as a direct fallback) streaming from local Ollama (`qwen4:35b-a3b-dflash2-nvfp4`), with configurable `--think` depth, `--num-ctx` pinning and automatic Tier 1/2/3 compaction, SQLite session persistence, fail-open Streamable HTTP MCP tools, and incremental `ClauseSplitter` output so synthesis starts on the first spoken clause.
5. **Local MLX TTS.** The native Qwen3-TTS engine runs in process on Apple Silicon and streams 24 kHz mono PCM. It warms one synthesizer per session and checks for barge-in while streaming clauses. The default `qwen3` and `qwen3-1.7b` presets select the 1.7B 8-bit CustomVoice model. `qwen3-0.6b` selects the smaller 0.6B 8-bit CustomVoice model.
6. **Persistent session logging & offline replay:** records every live session's `events.jsonl`, post-AEC `mic.wav`, and (with the default Talos backend) `talos.db` under `~/.local/share/voice-agent-poc/sessions/`, and supports deterministic `--replay <WAV>` evaluation and latency benchmarking.

## Architecture

- **`crates/voice-core`:** pure, deterministic conversational state machine, turn-taking/endpointing logic, barge-in ducking and yield handling, incremental clause splitting, latency instrumentation, and synchronous port traits (`src/ports.rs`). Zero I/O, network, async runtime, OS, or ML dependencies; enforced at 100% line coverage and zero mutation survivors.
- **`crates/voice-engine`:** runtime adapters bridging `voice-core` to full-duplex `cpal` audio + `sonora-aec3`, `scriber-core` / `scriber-engine` streaming Silero VAD and Parakeet or Qwen3-ASR speech recognition, the embedded Talos LLM harness (`TalosLlmClient` with `SqliteRunStore` persistence, Tier 1/2/3 compaction, and Streamable HTTP MCP tools) alongside direct `OllamaLlmClient` fallback, native Qwen3-TTS speech, custom vocabulary/pronunciation lexicons, session logging, and offline WAV replay. An app shows captions by implementing `LiveObserver::on_phrase_heard`, which gives it each phrase's text as that phrase starts to be heard. Set `LiveConfig::aligner_model_dir` to a local Qwen3 forced-aligner model folder to receive `LiveObserver::on_word_heard` callbacks with byte ranges in the current phrase. Enable the `japanese` feature for Japanese word splitting.
- **`crates/voice-cli`:** thin binary shell (`src/main.rs` only) delegating to `voice-engine` and returning `std::process::ExitCode`.
- **Speech alone:** `voice-engine`'s `PhraseSpeaker` speaks exact text without the conversation parts (see [Adding Speech Alone to Another App](#adding-speech-alone-to-another-app)).
- **Two-way-door seams:** Streamable HTTP MCP tool execution in Talos and two-tier frontier escalation sit behind explicit port traits and backend boundaries so they can evolve independently of the core turn loop.

## Prerequisites

### Runtime (macOS Apple Silicon)

- **Rust `1.99.1`** via `rustup` with components `rustfmt`, `clippy`, and `llvm-tools-preview` (pinned in `rust-toolchain.toml`).
- **Native build tools:** `cmake`, a C++17 `c++` toolchain (Xcode Command Line Tools on macOS), and `pkg-config` (required to compile `scriber-engine` / `transcribe-cpp`; on Linux, also `libssl-dev` and `libasound2-dev`).
- **Native speech build.** Install CMake and the Xcode toolchain with the Metal compiler on Apple Silicon.
- **Ollama (default provider):** running locally (default `http://127.0.0.1:11434`) with your chosen model pulled (default `qwen4:35b-a3b-dflash2-nvfp4`, or override with `--ollama-model`).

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

Silero VAD v6.3 is built into the program, which writes it to the model folder as `ggml-silero-v6.3.bin`. On the first run, `voice-cli` automatically downloads and verifies the recognizer for `--input-language` (Parakeet TDT 0.6B v3, `parakeet-tdt-0.6b-v3-q8_0.gguf`, by default; Qwen3-ASR 1.7B, a 2.19 GB download, for Chinese, Japanese and Korean, and for any two languages with `--second-input-language`) into `~/.local/share/voice-agent-poc/models/` (override with `--model-dir` or `VOICE_MODEL_DIR`). Speech accepts a local CustomVoice checkpoint directory, a preset alias, or a Hugging Face repository ID via `--tts-model`. Repository models use the standard Hugging Face snapshot cache and fetch missing checkpoint files on first use. A complete cached snapshot works offline. Use `./` or an absolute path to explicitly select a local checkpoint.

### 4. Use a custom fine-tuned MLX Qwen3-TTS voice (or alternative preset)

`--tts-model` accepts a short preset alias (`qwen3`, `qwen3-1.7b`, or `qwen3-0.6b`), a Hugging Face MLX repo ID, or a local directory containing an exported MLX checkpoint (for example, an 8-bit checkpoint produced by `qwen3-tts-fine-tune`):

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
./target/release/voice-cli --tts-model qwen3-0.6b
```

`--tts-voice` selects the speaker and `--tts-instruct` supplies the optional style instruction. On base-fine-tuned single-speaker checkpoints trained on neutral audio, strong style instructions can shift pitch or room acoustics; omit `--tts-instruct` if you want the checkpoint's natural baseline voice.

### 5. Offline replay, smoke checks, and latency benchmarking

```sh
# Verify all runtime prerequisites (fail closed)
bash scripts/smoke.sh --check

# Deterministic offline replay of a recorded 16 kHz mono WAV through live ASR + Ollama + TTS
./target/release/voice-cli --replay path/to/utterance.wav --json

# Multi-run mouth-to-ear latency benchmark against an 800 ms median budget
bash scripts/bench-latency.sh --wav path/to/utterance.wav --runs 3 --budget-ms 800
```

To verify native speech with the stock 1.7B 8-bit checkpoint on Apple Silicon, point the test at the resolved checkpoint directory.

```sh
QWEN3_TTS_MODEL_DIR=/path/to/checkpoint cargo test --locked -p voice-engine --lib stock_checkpoint_streams_pcm_and_cancels -- --ignored
```

## CLI Reference

Run `./target/release/voice-cli --help` for the authoritative flag list:

| Flag | Default / Env | Purpose |
| --- | --- | --- |
| `--replay <WAV>` | Live mic/speaker if omitted | Run deterministic offline replay against a WAV file |
| `--llm-backend <BACKEND>` | `talos` | Select LLM backend (`talos` harness or direct `ollama` fallback) |
| `--ollama-url <URL>` | `http://127.0.0.1:11434` | Local Ollama HTTP base URL |
| `--llm-provider <NAME>` | `ollama` | Talos conversation provider, `ollama` or `anthropic` |
| `--ollama-model <TAG>` | `qwen4:35b-a3b-dflash2-nvfp4` for Ollama | Model name. Required explicitly for Anthropic |
| `--effort <LEVEL>` | `low` | Anthropic reasoning effort, `low`, `medium`, `high`, or `max` |
| `--think <LEVEL>` | `off` | Talos reasoning level (`off`, `low`, `medium`, `high`, `max`, `on`; never spoken) |
| `--num-ctx <N>` | Model cap up to `32768` | Explicit Ollama context window size (`>= 1`, Talos only) |
| `--session-db <PATH>` | `<session_log_dir>/talos.db` in live logged mode; in-memory otherwise | SQLite database path for Talos session continuity (Talos only) |
| `--session-id <ID>` | `voice-session` | Talos `SqliteRunStore` session identifier (Talos only) |
| `--mcp <NAME=URL>` | None | Repeatable Streamable HTTP (`http://` or `https://`) MCP server (Talos only) |
| `--mcp-config <PATH>` | None | Streamable HTTP MCP JSON config file (Talos only) |
| `--workspace <DIR>` | Current working directory | Workspace root enabling sandboxed read-only tools (`read_file`, `list_files`, `search_files`; Talos only, rejected under `--llm-backend ollama`) |
| `--no-workspace` | Disabled (cwd workspace tools active) | Opt out of default cwd read-only workspace tools (`read_file`, `list_files`, `search_files`; Talos only, rejected under `--llm-backend ollama`) |
| `--context-file <PATH>` | `AGENTS.md` in the `--workspace` directory, else in the current directory (if present) | Project context file appended to the system prompt (capped at 32 KiB; supported by `talos` and `ollama`) |
| `--system-prompt <TEXT>` | Built-in voice prompt | Custom base system prompt replacing the default voice prompt (supported by `talos` and `ollama`) |
| `--tts-model <MODEL>` | `qwen3` (`mlx-community/Qwen3-TTS-12Hz-1.7B-CustomVoice-8bit`) | MLX TTS preset alias, Hugging Face repo ID, or local checkpoint directory |
| `--tts-voice <VOICE>` | Per-model default (`ryan` for Qwen3 presets) | TTS speaker/voice preset |
| `--input-language <NAME>` | `English` | Language you speak: English, Chinese, Japanese, Korean, German, French, Spanish, Italian, Portuguese or Russian; picks the speech recognizer |
| `--second-input-language <NAME>` | None | A second language you speak in the same session, from the same ten; must differ from `--input-language` and cannot be used with `--translate`; any pair uses Qwen3-ASR (a 2.19 GB download) |
| `--language <NAME>` | `English` | Language the agent speaks (the same ten) |
| `--translate` | Off | Speak each utterance in the `--language` language instead of answering it; needs `--language` to differ from `--input-language` |
| `--tts-instruct <PROMPT>` | None | Optional tone/style instruction prompt for models that support it |
| `--model-dir <DIR>` | `VOICE_MODEL_DIR` or `~/.local/share/voice-agent-poc/models` | Speech model cache directory |
| `--log-dir <DIR>` | `VOICE_LOG_DIR` or `~/.local/share/voice-agent-poc/sessions` | Directory for live session logs (`events.jsonl` + `mic.wav`) |
| `--no-log` | Logging enabled | Disable persistent live session logging |
| `--vocab <PATH>` | `VOICE_VOCAB_FILE` or optional `~/.local/share/voice-agent-poc/vocab.json` | Custom ASR/LLM vocabulary and TTS pronunciation JSON |
| `--end-of-turn-pause-ms <MS>` | `288` | How long a pause must last before it ends your turn; a longer pause also makes each reply start later |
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

## Reply Language and Translation

`--input-language <NAME>` sets the language you speak and `--language <NAME>` the language the agent speaks. Both take English (default), Chinese, Japanese, Korean, German, French, Spanish, Italian, Portuguese or Russian. Ask "Where is the station?" in English and the answer is spoken in Japanese:

```bash
./target/release/voice-cli --language Japanese
```

Add `--translate` to hear what you said in that language instead of an answer, so the same question is spoken as "駅はどこですか？". Translation sends the model only your latest utterance, and it works between any two different languages. It ignores `--llm-backend`, `--think`, `--num-ctx`, `--session-db`, `--session-id`, `--mcp`, `--mcp-config`, `--workspace`, `--no-workspace`, `--context-file` and `--system-prompt`; `--ollama-url` and `--ollama-model` still apply.

```bash
./target/release/voice-cli --language Japanese --translate
```

To speak Japanese and hear it in English (the first run downloads Qwen3-ASR, 2.19 GB):

```bash
./target/release/voice-cli --input-language Japanese --language English --translate
```

If you speak two languages in one session, add `--second-input-language <NAME>`. Each turn is transcribed in the language you spoke it in, and `--language` still sets the language of the reply. For example, to ask in English, practice speaking Japanese and hear English replies:

```bash
./target/release/voice-cli --input-language English --second-input-language Japanese --language English
```

Any pair of different languages uses Qwen3-ASR, including English with Spanish, so the first run downloads it (2.19 GB). The model detects the language of each turn. If it returns nothing, or a letter neither language is written with, the same audio is transcribed once more as the second language. When one of the two languages is written in Latin letters and the other isn't, a turn heard as only the Latin one is also transcribed once more as the other language, and that version is used if it starts with the same words (at least two) and goes on with at least two letters of the other language's script; otherwise the first version is kept. This adds a short wait to those turns, and it was measured with English and Japanese. `--second-input-language` cannot be combined with `--translate`, which needs one input language. Still not supported: a single word of the other language after English, and mixing two languages that share an alphabet.

With `--second-input-language`, speech follows the text of the reply: a sentence that `--language` is not written with is spoken in the input language it is written in. In the example above, an English reply can quote 駅はどこですか。 and have that sentence spoken as Japanese. The voice stays the same. A sentence that mixes both languages is spoken whole in one of them, and two languages that share a script, such as English and Spanish, cannot be told apart, so those sentences are spoken in the reply language.

## Sending Text to a Live Session

An app with a running `LiveSession` can call `say(text)` to replay supplied text through the same pronunciation, captions and playback as an ordinary reply. It bypasses the model and leaves conversation history untouched. Call `submit_text(text)` to send text as the person's turn, skip speech recognition, and record the exchange in history and the session log.

Both calls acknowledge acceptance from the coordinator. They interrupt an active reply, return `Ok(false)` while the person is speaking, and let the microphone interrupt the new turn. Blank text returns `PortError::Failed` and a stopped session returns `PortError::Unavailable`. Calls from the same session’s live observer callbacks return `PortError::Failed` immediately.

## Adding Speech Alone to Another App

A Mac app that only needs exact text spoken, with no microphone, speech recognition or language model, depends on `voice-engine` with default features off. That leaves out the `conversation` feature, so Scriber and the Talos harness are not compiled. `voice-core` supplies `Language`.

```toml
[dependencies]
voice-core = { git = "<URL of this repository>" }
voice-engine = { git = "<URL of this repository>", default-features = false }
```

```rust
use voice_core::Language;
use voice_engine::{MlxTtsConfig, PhraseSpeaker, PhraseSpeakerState};

// Returns at once. Keep one speaker for the life of the app.
let speaker = PhraseSpeaker::start(MlxTtsConfig::default());
if let PhraseSpeakerState::Failed(message) = speaker.state() {
    eprintln!("speech is unavailable: {message}");
}
// Blocks until the whole clip is ready, so call it off the UI thread.
let audio = speaker.speak("駅はどこですか？", Language::Japanese)?.wait()?;
// `audio.pcm` is mono `f32` at `audio.sample_rate_hz` (24 000). The app plays it.
```

`state()` is `Preparing` while the model is found or downloaded, loaded and warmed up; requests made in that time wait for it. The first use downloads the checkpoint (a few gigabytes) into the Hugging Face cache, with no progress report. The text is spoken as given. A clip that does not end by itself within a length limit based on the text is thrown away and generated again, up to three attempts, after which the request fails so the app can fall back. That guards against run-on sounds after short phrases, not against mispronunciation. A clip that ends too loud, while a sound is still going, is also tried again within the same three attempts. If no attempt is good, the request returns the clip with the quietest ending among those that ended by themselves, so the returned clip can still end abruptly. Quiet sound after the last word, such as a breath, is trimmed from the clip.

**The app bundle must carry `mlx.metallib`**, or speech starts only on the Mac that built the app; see [Bundling `voice-engine` in a Mac App](#bundling-voice-engine-in-a-mac-app). Building needs CMake and the Xcode Metal compiler.

To check real speech on Apple Silicon, point this ignored test at a CustomVoice checkpoint directory. It speaks a Japanese sentence through `PhraseSpeaker`.

```sh
QWEN3_TTS_MODEL_DIR=/path/to/checkpoint cargo test --locked -p voice-engine --no-default-features --lib stock_checkpoint_speaks_a_japanese_sentence -- --ignored
```

## Japanese Words and Readings

The opt-in `japanese` feature adds `split_japanese`, which returns the words of a Japanese text in order, with the hiragana reading of each part written in kanji. It works with or without the `conversation` feature.

```toml
[dependencies]
voice-engine = { git = "<URL of this repository>", default-features = false, features = ["japanese"] }
```

```rust
use voice_engine::split_japanese;

for word in split_japanese("駅で本を覚えます。")? {
    // `word.text` is 覚えます, `word.pieces` is ["覚え", "ます"], and `word.parts` is
    // 覚 read おぼ, then えます with no reading.
}
```

The words join back into the input exactly. A verb or adjective keeps its endings and particles stand alone. Readings come from the IPADIC dictionary plus a correction list in this repository; a word whose reading depends on meaning (人気, 市場, 一日) keeps its most common one. The dictionary is embedded and adds about 50 MB to the app. The first build downloads it (10.5 MB), so that build needs the network. An app that ships the feature must include the IPADIC notice, `NOTICE.txt` in the `lindera-ipadic` crate.

## Bundling `voice-engine` in a Mac App

A bundled Mac app that uses `voice-engine` must carry the `mlx.metallib` its own binary was built with. The binary otherwise looks only for the path on the machine that built it, so speech works there and fails to start everywhere else.

- Put the real file at `Contents/Resources/mlx.metallib`, and a symlink `Contents/MacOS/mlx.metallib` whose target is `../Resources/mlx.metallib`. MLX looks beside the binary, where the symlink is, before the build machine's path.
- The real file cannot sit in `Contents/MacOS` because `codesign` treats everything there as code, so signing the app fails with `code object is not signed at all`. In `Resources` the app's signature seals it as a resource.
- `bash scripts/mlx-metallib.sh stage <binary> <stage-dir>` reads the library path out of the built binary and writes `<stage-dir>/Resources/mlx.metallib` and the `<stage-dir>/MacOS/mlx.metallib` symlink. `bash scripts/mlx-metallib.sh check <app>` fails unless the finished bundle has both; run it before signing.

The desktop app is the worked example, in `apps/desktop/src-tauri/tauri.conf.json`: `build.beforeBundleCommand` is `bash ../../scripts/mlx-metallib.sh stage target/release/voice-agent-desktop target/mlx-metallib` (the hook runs in `apps/desktop`), and `bundle.macOS.files` maps `Resources/mlx.metallib` to `../target/mlx-metallib/Resources/mlx.metallib` and `MacOS` to `../target/mlx-metallib/MacOS` (relative to `src-tauri`). Map `MacOS` as a directory: a single file entry would copy the whole library instead of keeping the symlink.

## Talos Harness, Session Persistence & MCP Tools

`voice-cli` defaults to `--llm-backend talos`, running the embedded Talos harness over local Ollama streaming (`--llm-backend ollama` remains available as a direct fallback, and rejects Talos-only flags `--think` other than `off`, `--num-ctx`, `--session-db`, `--session-id`, `--mcp`, `--mcp-config`, `--workspace`, and `--no-workspace`). At live startup, `voice-cli` writes concise non-secret `key=value` diagnostics to `stderr` reporting the active backend, thinking level, resolved `num_ctx`, session DB mode or path, and per-server MCP status without printing diagnostics to `stdout`.

To hold the conversation with Claude, set `ANTHROPIC_API_KEY` in the CLI environment and pass `--llm-provider anthropic --ollama-model <model-name>`. Talos validates access at startup and uses Anthropic for each reply and for history summarization. Ollama can stay stopped. The session still uses the same MCP tools and SQLite history. Translation continues to use Ollama.

- **Read-only workspace tools (`--workspace`, `--no-workspace`):** under `--llm-backend talos`, `voice-cli` enables three sandboxed read-only workspace inspection tools — `read_file` (line-numbered), `list_files`, and `search_files` (literal UTF-8 substring search skipping `.git`, `target`, `node_modules`, symlinks, files over 1 MiB, and binary files) — rooted at the current working directory by default without exposing write or shell tools (`bash`, `edit_file`, `run_checks`, `finish`). Pass `--workspace <DIR>` to target another existing directory (missing or non-directory paths fail closed before session log creation or speech model loading), pass `--no-workspace` to disable local workspace tools entirely (cannot be combined with `--workspace`), and note that both flags are rejected under `--llm-backend ollama`. Local workspace tools are registered before MCP servers, so any MCP server advertising `read_file`, `list_files`, or `search_files` fails closed with `name_collision` while keeping local workspace tools intact.
- **Project context & system prompt (`--context-file`, `--system-prompt`):** supported by both `--llm-backend talos` and `--llm-backend ollama`. When `--context-file` is omitted, `voice-cli` reads `AGENTS.md` strictly from the `--workspace` directory when set (relative paths resolve against `cwd`), otherwise from the current working directory (without walking parent directories or the git root; `--no-workspace` keeps the current directory) and treats a missing file as a silent no-op. Pass `--context-file <PATH>` (relative paths resolve against `cwd`) to override default `AGENTS.md` loading. Non-empty context is capped at 32 KiB (`32768` bytes) on a valid UTF-8 character boundary with `\n[context truncated at 32768 bytes]` appended when truncated, and is appended to `--system-prompt <TEXT>` (or the built-in default voice prompt) as `Project context (<label>):`, while empty or whitespace-only context files append nothing and `--vocab` domain-term hinting continues to apply. Missing explicit `--context-file`, directories, unreadable files, invalid UTF-8 in `--context-file` or the default `AGENTS.md`, and blank flag values fail closed before session log creation or model loading.
- **Thinking level (`--think`):** accepts `off`, `low`, `medium`, `high`, `max`, or `on` (default `off` for minimal time-to-first-token latency). Reasoning tokens are kept internal for multi-turn tool context and are never spoken by TTS.
- **Context window & compaction (`--num-ctx`):** when omitted, `TalosLlmClient` probes Ollama `/api/show` and clamps the model's advertised context length to `32768`; passing `--num-ctx <N>` pins an explicit window (`>= 1`). When prompt occupancy grows, Talos applies automatic Tier 1/2/3 compaction so long conversations stay within budget.
- **Session persistence & resume (`--session-db`, `--session-id`):** in live mode with logging enabled, `--session-db` defaults to `<session_log_dir>/talos.db` (`--no-log` and `--replay` default to an in-memory SQLite store unless `--session-db` is explicitly provided). Reuse `--session-db` and `--session-id` across runs to resume an existing conversation:

```sh
# Start or resume a persistent conversation across restarts
./target/release/voice-cli \
  --session-db ~/.local/share/voice-agent-poc/my-assistant.db \
  --session-id home-assistant \
  --think low \
  --num-ctx 16384

# Fall back to the direct streaming Ollama client (without Talos-only flags)
./target/release/voice-cli --llm-backend ollama
```

- **Streamable HTTP MCP servers (`--mcp`, `--mcp-config`):** pass repeatable `--mcp NAME=URL` flags for unauthenticated local endpoints, or `--mcp-config <PATH>` for authenticated servers and custom headers. Only Streamable HTTP (`http://` and `https://`) endpoints are supported (`stdio://` is rejected). MCP connects fail-open so one unreachable server is reported on `stderr` without blocking voice startup, while malformed `--mcp-config` files, duplicate server names, or unset `bearer_token_env` variables fail closed before session logs or speech models are initialized.

```sh
# Connect two local Streamable HTTP MCP servers directly from the CLI
./target/release/voice-cli \
  --mcp home=http://127.0.0.1:9001/mcp \
  --mcp notes=http://127.0.0.1:9002/mcp

# Or load servers (with env-backed bearer auth and extra headers) from JSON
export HOME_MCP_TOKEN="replace-with-your-token"
./target/release/voice-cli --mcp-config path/to/mcp-servers.json
```

`--mcp-config` accepts either a `{"servers": [...]}` object or a top-level JSON array (`[...]`) and rejects unknown fields; each server entry supports `name`, `url`, mutually exclusive `bearer_token` or `bearer_token_env`, and optional `headers` (rejecting `Authorization` headers in favor of `bearer_token` / `bearer_token_env`):

```json
{
  "servers": [
    {
      "name": "home",
      "url": "https://mcp.example.local/http",
      "bearer_token_env": "HOME_MCP_TOKEN",
      "headers": {
        "X-Client-Zone": "living-room"
      }
    }
  ]
}
```

## Session Logs

Unless `--no-log` is passed, each live session creates a timestamped directory under `~/.local/share/voice-agent-poc/sessions/` containing:

- `events.jsonl` — schema-versioned `session_start`, state transitions (`idle`, `user_speaking`, `thinking`, `speaking`, `waiting_on_background`), and per-turn telemetry reports.
- `mic.wav` — 16-bit mono PCM recording of post-AEC microphone audio, directly replayable via `--replay`.
- `talos.db` — SQLite conversation and tool-run store written when `--llm-backend talos` is active and `--session-db` is not overridden elsewhere.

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
