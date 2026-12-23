# Voice Agent POC

This is a proof of concept exploring what it takes to get near-real-time voice conversation with local models on Apple Silicon, including deterministic turn-taking and natural barge-in.

We leverage [Scriber](https://github.com/jason-weddington/scriber)'s reusable audio and speech crates (`scriber-core` and `scriber-engine`) as the foundation for VAD and local ASR.

## Where we are: a proof of concept

- **Who uses it:** its owner, testing on their own Macs. There are no customers and nobody pays. The code is public on GitHub, and signed builds go out on a Stable update channel.
- **What comes next:** captions with readings above kanji and each word lighting up as it is spoken, then a separate language tutor app for the owner's family built on `voice-core` and `voice-engine`. No launch date is set.
- **What can change freely:** the crates' public API, settings, defaults and screens. Apps that use the crates pin a version, so replace what is wrong instead of keeping an old way working beside it.
- **What must be right even now:** updates are signed, notarized and install over the previous version. Recordings, transcripts, tokens and API keys are never committed, uploaded or printed. The crates stay usable by another app without the desktop app. A change to listening, turn-taking or speech is checked against real audio, because lessons depend on it.

## Architecture and Phase 1 Direction

- **Library-first three-crate workspace (`Cargo.toml`):** keep pure domain logic reusable across future apps and harnesses instead of burying it inside a binary or UI shell. If a desktop UI is ever added later, isolate it in its own separate Cargo workspace (`apps/desktop/Cargo.toml` with its own `Cargo.lock` and `deny.toml`).
- **`crates/voice-core`:** pure, deterministic conversational state machine, turn-taking/endpointing logic, barge-in handling, utterance/audio-chunk framing, latency instrumentation, and synchronous port traits in `src/ports.rs` tested with in-memory fakes. Zero I/O, zero network, zero async runtime, zero OS or ML crates; enforced at 100% line coverage and zero mutation survivors.
- **`crates/voice-engine`:** runtime adapters bridging `voice-core` to real audio capture/playback (building on `scriber-core` and `scriber-engine`), VAD, STT, local LLM streaming, and local TTS. Isolate platform-specific Apple Silicon code (CoreAudio/VoiceProcessingIO AEC, MLX inference) behind macOS `cfg` targets and opt-in features (`mlx`) in thin leaf files. Conversation code sits behind the default `conversation` feature; `phrase` and `tts` must build without it. Japanese word splitting (`japanese`) sits behind the opt-in `japanese` feature and must build without `conversation`.
- **`crates/voice-cli`:** thin binary shell (`src/main.rs` only) delegating to `voice-engine` and returning `std::process::ExitCode` without calling `std::process::exit`.
- **Phase 1 local Apple Silicon stack:** streaming Silero VAD, Parakeet TDT 0.6B v3 for STT (Qwen3-ASR 1.7B for Chinese, Japanese and Korean, and for sessions with two input languages), Ollama `qwen4:35b-a3b-dflash2-nvfp4` for local LLM streaming, and MLX TTS behind a `TtsEngine` port so synthesis backends remain swappable.
- **Two-way-door seams:** keep MCP tool invocation and two-tier frontier escalation behind explicit traits/interfaces so both capabilities can evolve or swap independently without rewriting the core turn loop.

## Commands

```sh
bash scripts/gate.sh pre-commit         # fast per-commit check on the staged git index (run by lefthook)
bash scripts/gate.sh merge              # branch/landing gate: static checks, nextest, 100% voice-core coverage, doctests, audits
bash scripts/gate.sh pre-push           # manual pre-push bar (same as full, with docs-only short-circuit)
bash scripts/gate.sh full               # comprehensive check: selftests, tz/locale & ambient-state reruns, coverage, audits
bash scripts/gate.sh release            # macOS-only release gate: full plus cargo mutants over voice-core
bash scripts/gate.sh <mode> --plan      # print planned gate steps without executing or mutating disk
bash scripts/selftest-checks.sh         # verify architecture checkers and docs-only.sh fail closed on planted violations
cargo nextest run --workspace --locked  # fast test loop while iterating
```

## Working Rules

- **`scripts/gate.sh` is the definition of done.** Git hooks run `cog verify --file {1}` (`commit-msg`) and `bash scripts/gate.sh pre-commit` (`pre-commit`), with no `pre-push` hook so pushing branches stays fast. Run `bash scripts/gate.sh merge` before submitting a branch and `bash scripts/gate.sh full` for comprehensive verification.
- **Hooks check, never mutate.** If `fmt` or `cargo-sort` fails, run `cargo fmt --all` or `cargo sort --workspace --grouped` locally and commit again. Never pass `--no-verify`.
- **Builder branch, rebase, and squash workflow.** Do each task on its own feature branch using conventional commits (`cog verify`), fetch and rebase onto `origin/main` before submitting, run `bash scripts/gate.sh merge` on the rebased SHA, and land via squash merge so `main` stays linear.
- **Submit from a clean tree.** Write screenshots, captures and other scratch files under `/tmp` (or delete them) before submitting, and attach screenshots to the task instead of committing them. The exception is an owner-approved design: its mock and reference captures are committed under `docs/mockups/`, because builders can open only what is in the repo. Vortac commits and pushes any untracked file left in a build checkout when it tears the workspace down, and that commit makes the reviewed SHA unlandable.
- **Keep each checkout's `target/` private.** Never share `CARGO_TARGET_DIR` across concurrent worktrees or parallel builder sessions; Cargo build locks and `llvm-cov` coverage maps collide across checkouts.
- **`sun_path` Unix socket rule.** `scripts/gate.sh` redirects `TMPDIR` into `<repo>/target/gate-tmp`, and long dispatch checkout paths can exceed the Unix socket `sun_path` limit (104 bytes on macOS, 108 bytes on Linux). Any test or code that binds a Unix domain socket must place its temp directory under `/tmp` (`tempfile::tempdir_in("/tmp")`), never under `TMPDIR`.
- **No `#[allow(...)]` or `#![allow(...)]`.** `scripts/check-architecture.sh` bans all `allow` attributes across `crates/`; use `#[expect(lint, reason = "...")]`, which fails compilation once the suppression is no longer needed. `unsafe_code = "forbid"` applies workspace-wide.
- **Coverage and mutation floors only ratchet up.** `voice-core` requires 100% line coverage (`cargo llvm-cov`) and zero missed mutants (`cargo mutants --no-shuffle` in `release`). Never lower a floor or skip a check to push a change through.
- **Markdown formatting:** write one physical line per paragraph or bullet item; never hard-wrap prose across lines.
- **Documentation:** see `docs/quality-gates.md` for every gate mode, step, and lint rationale, and record any tooling or build friction in `docs/friction-log.md`.
