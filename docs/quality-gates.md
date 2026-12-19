# Quality Gates

Every check starts strict and relaxes only on recorded evidence. `scripts/gate.sh` is the single executable definition of the quality gate so local hooks, builder branches, and CI checks never drift.

## One Gate, Five Modes

`scripts/gate.sh <mode>` runs steps sequentially, fails closed on the first error, never mutates tracked files, exports `CARGO_INCREMENTAL=0`, prepends `$HOME/.cargo/bin`, `$HOME/.local/bin`, `/opt/homebrew/bin`, `/opt/homebrew/opt/rustup/bin`, and `/usr/local/bin` (when present) to `PATH` for non-login runner shells, and redirects `TMPDIR` to `target/gate-tmp`. Pass `--plan` to any mode to list its steps on stderr without executing them or touching disk.

- **`pre-commit`:** invoked by `lefthook.yml` on every commit. Materialises the staged git index (including unborn initial commits and `GIT_INDEX_FILE`) into a private temporary checkout while reusing the outer checkout's `target/`. Runs `scripts/docs-only.sh staged`; docs-only commits skip Rust steps and still run `typos` and `gitleaks git --staged --redact --no-banner`, while code commits run `fmt`, `cargo-sort`, `typos`, `gitleaks`, `scripts/check-architecture.sh`, `scripts/test-install-signing.sh`, and `cargo clippy --workspace --all-targets --locked -- -D warnings`.
- **`merge`:** branch and PR landing gate. Runs `fmt`, `cargo-sort`, `typos`, `gitleaks dir . --redact --no-banner`, `scripts/check-architecture.sh`, `scripts/test-install-signing.sh`, conditional `scripts/selftest-checks.sh` (triggered whenever checker scripts or policy configs changed relative to `origin/main`, failing safe to run if the diff cannot be computed), `clippy`, plain `cargo nextest run --workspace --locked`, `cargo llvm-cov clean --workspace` followed by `voice-core` 100% line coverage reporting (`--ignore-filename-regex` + `--show-missing-lines`), `cargo test --doc --workspace --locked`, `cargo machete`, `cargo deny check`, the five desktop frontend steps (`desktop-install`, `desktop-check`, `desktop-lint`, `desktop-build`, and `desktop-e2e` with `env TMPDIR=/tmp TMP=/tmp TEMP=/tmp`), and the four desktop Rust workspace steps (`desktop-rust-fmt`, `desktop-rust-clippy`, `desktop-rust-test`, and `desktop-rust-deny`).
- **`pre-push`:** manual mode only (no `pre-push` hook in `lefthook.yml` so pushing branches stays fast). Runs `scripts/docs-only.sh push` to short-circuit docs-only branch pushes (`typos` + `gitleaks`) and otherwise runs the `full` bar.
- **`full`:** comprehensive unconditional bar. Runs cheap checks, `scripts/check-architecture.sh`, `scripts/test-install-signing.sh`, unconditional `scripts/selftest-checks.sh`, `clippy`, `cargo llvm-cov clean --workspace`, and one shared instrumented build across three test passes — standard `nextest`, timezone/decimal-comma (`TZ=Pacific/Chatham LANG=de_DE.UTF-8 LC_ALL=de_DE.UTF-8`), and ambient-state isolation (nonexistent `HOME` and `XDG_CONFIG_HOME`, `GIT_CONFIG_NOSYSTEM=1`, preserving `CARGO_HOME` and `RUSTUP_HOME`) — before running `cargo llvm-cov report` once, followed by doctests, `cargo machete`, `cargo deny check`, the five desktop frontend steps (`desktop-install`, `desktop-check`, `desktop-lint`, `desktop-build`, and `desktop-e2e`, run outside `tests-ambient`), and the four desktop Rust workspace steps (`desktop-rust-fmt`, `desktop-rust-clippy`, `desktop-rust-test`, and `desktop-rust-deny`).
- **`release`:** supports `release --plan` on any host, requires `Darwin` (macOS) when executed, runs everything in `full`, cleans `target/mutants-tmp`, and runs `CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 cargo mutants --no-shuffle` over `voice-core` (`CARGO_PROFILE_*_DEBUG=0` prevents large `.rcgu.o` buildup on macOS).

## Gate Step Reference

| Step | What It Catches | Modes |
| --- | --- | --- |
| `cargo fmt --all -- --check` and `cargo sort --workspace --grouped --check` | Style and manifest ordering drift that pollutes diffs | all code modes (`--plan` on all) |
| `typos` | Misspelled public identifiers and documentation | all (including docs-only) |
| `gitleaks` (`git --staged` in `pre-commit`, `dir .` otherwise) | Secrets committed to git history | all (including docs-only) |
| `scripts/check-architecture.sh` | Banned runtime dependencies or direct I/O/network/process/env/thread/async/wall-clock calls in `voice-core`, extra files in `crates/voice-cli/src`, or `#[allow(...)]` / `#![allow(...)]` attributes | all non-docs modes |
| `scripts/test-mac-updates.sh` | Regressions in `scripts/publish-mac-update.sh` (single `stable` Sparkle 2 channel): signed feed and archive verification, build/tag refusals, candidate and promote exact bytes, compare-and-swap, interrupted or corrupted uploads, bundle checks (Team ID, architecture, minimum macOS, `SUFeedURL`), literal config parsing, stale-lock recovery; runs fully offline on loopback with stubbed Apple tools and runtime-generated keys | all non-docs modes |
| `scripts/test-install-signing.sh` | Regressions in the Mac packaging scripts (`scripts/install.sh`, `scripts/sign-mac.sh`, `scripts/sparkle.sh`): signing config parsing, pinned Sparkle verification, inside-out hardened-runtime signing order, notarize/staple, and archive round trips, offline with PATH stubs and a locally built fixture Sparkle archive (needs `xz`) | all non-docs modes |
| `scripts/selftest-checks.sh` | Architecture checkers or `docs-only.sh` silently failing open; copies the workspace offline, plants deliberate violations for every rule, and exercises `docs-only.sh` edge cases | `merge` (when checker/policy inputs changed), `pre-push`, `full`, `release` |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | Compiler and strict workspace lints (plus `clippy.toml` disallowed methods) | all non-docs modes |
| `cargo nextest run --workspace --locked` | Functional regressions with 120s slow-timeout termination and macOS `spawn-heavy` throttling | `merge` |
| `cargo llvm-cov clean --workspace` + instrumented `nextest` + `report` | Stale instrumented test binaries inflating/corrupting line maps on reused checkouts; enforces `RUST_COVERAGE_FLOOR=100` on `voice-core` (`--ignore-filename-regex '(^|/)crates/(voice-engine|voice-cli)/'`) | `merge`, `pre-push`, `full`, `release` |
| Timezone/decimal-comma and ambient-state reruns | Hidden assumptions on host timezone, decimal separator, user dotfiles, or global git/tool config | `pre-push`, `full`, `release` |
| `cargo test --doc --workspace --locked` | Broken doc examples (`nextest` skips doctests) | `merge`, `pre-push`, `full`, `release` |
| `cargo machete` and `cargo deny check` | Unused dependencies, CVEs, unapproved licenses, duplicate versions, wildcard deps, and unknown registries/git sources across Linux and macOS target graphs | `merge`, `pre-push`, `full`, `release` |
| `desktop-install` (`pnpm --dir apps/desktop install --frozen-lockfile`) | Drift between `apps/desktop/package.json` and the committed `apps/desktop/pnpm-lock.yaml` | `merge`, `pre-push`, `full`, `release` |
| `desktop-check` (`pnpm --dir apps/desktop run check`) | Svelte 5 diagnostics (`svelte-check`) and strict TypeScript (`tsc --noEmit`) errors in `apps/desktop` | `merge`, `pre-push`, `full`, `release` |
| `desktop-lint` (`pnpm --dir apps/desktop run lint`) | ESLint errors including `@tauri-apps/*` imports outside `apps/desktop/src/lib/bridge.ts` | `merge`, `pre-push`, `full`, `release` |
| `desktop-build` (`pnpm --dir apps/desktop run build`) | Broken Vite 8 production bundles for `apps/desktop` | `merge`, `pre-push`, `full`, `release` |
| `desktop-e2e` (`env TMPDIR=/tmp TMP=/tmp TEMP=/tmp pnpm --dir apps/desktop run test:e2e`) | Playwright E2E, SwiftShader WebGL2, accessibility, or bridge contract regressions; overrides `TMPDIR`/`TMP`/`TEMP` to `/tmp` so Chromium Unix domain sockets stay within `sun_path` limits | `merge`, `pre-push`, `full`, `release` |
| `desktop-rust-fmt` (`cargo fmt --manifest-path apps/desktop/Cargo.toml --all -- --check`) | Formatting drift in the isolated `apps/desktop` Rust workspace | `merge`, `pre-push`, `full`, `release` |
| `desktop-rust-clippy` (`cargo clippy --manifest-path apps/desktop/Cargo.toml --workspace --all-targets --locked -- -D warnings`) | Compiler and strict desktop workspace lints (plus `apps/desktop/clippy.toml` disallowed methods) | `merge`, `pre-push`, `full`, `release` |
| `desktop-rust-test` (`cargo test --manifest-path apps/desktop/Cargo.toml --workspace --locked`) | Unit test regressions in the Tauri 2 desktop shell (`settings`, `session`, `lib`, `main`, and config checks) | `merge`, `pre-push`, `full`, `release` |
| `desktop-rust-deny` (`cargo deny --manifest-path apps/desktop/Cargo.toml --config apps/desktop/deny.toml --locked check`) | CVEs, unapproved licenses, duplicate versions, wildcard deps, and unknown registries/git sources in the desktop workspace graph | `merge`, `pre-push`, `full`, `release` |
| `cargo mutants --no-shuffle` | Weak assertions where `voice-core` lines execute without verifying behavior | `release` (macOS only) |

## Key Design Decisions

- **Hooks check and never auto-fix:** auto-fixing inside a pre-commit hook mutates tracked files mid-commit and breaks single-shot agent commits. Failing closed keeps commits deterministic.
- **Staged-index snapshot in `pre-commit`:** materializing the staged index into a temp checkout ensures unstaged edits on disk can never hide a broken staged commit, while reusing the outer checkout's `target/` keeps warm commits fast.
- **Fail-safe `docs-only.sh`:** only exits `0` when a non-empty changed-file list contains exclusively `docs/**` or top-level `*.md`. Empty diffs, git errors, unknown modes, or a single non-doc path exit `1` so Rust checks run.
- **`--ignore-filename-regex` instead of `--exclude-from-report`:** `cargo llvm-cov report` uses `--ignore-filename-regex '(^|/)crates/(voice-engine|voice-cli)/'` so coverage floors measure `voice-core` accurately without excluding the wrong crates.
- **Coverage floors only ratchet up:** `RUST_COVERAGE_FLOOR` defaults to `100` for `voice-core` and must never be lowered to force a commit through.
- **Private `target/` and `/tmp` for Unix sockets:** each checkout uses its own `target/` (and `target/gate-tmp` for `TMPDIR`) so parallel builders never collide, while any Unix socket tests must use `tempfile::tempdir_in("/tmp")` to stay under the `sun_path` limit (104 bytes on macOS, 108 bytes on Linux).

## Lint and Audit Rationale

- **`unsafe_code = "forbid"`:** keeps workspace crates memory-safe; any future FFI must live in vetted upstream crates or an isolated leaf crate.
- **`missing_docs`, `unreachable_pub`, `unused_results`, `unused_must_use` (`deny`):** forces documented public APIs, minimal visibility, and explicit handling of return values and `Result`s.
- **`clippy::all`, `pedantic`, panic/slice bans, numeric safety, and `disallowed-methods`:** denies `unwrap_used`, `expect_used`, `panic`, `todo`, `unimplemented`, `unreachable`, `indexing_slicing`, `string_slice`, `get_unwrap`, `wildcard_enum_match_arm`, `dbg_macro`, `print_stdout`, `print_stderr`, `arithmetic_side_effects`, `as_conversions`, lossy casts, `std::process::exit`, `std::env::set_var`, and `std::env::remove_var` (relaxing `unwrap`/`expect`/`panic`/`indexing`/`print`/`dbg` in tests only via `clippy.toml`).
- **`#[expect(lint, reason = "...")]` policy:** `allow_attributes`, `allow_attributes_without_reason`, and `check-architecture.sh` ban `#[allow(...)]` so every suppression explains why and auto-errors once obsolete.
- **`deny.toml`:** checks `aarch64-apple-darwin` and `x86_64-unknown-linux-gnu` with `all-features = true`, permissive license allowlist only, `multiple-versions = "deny"`, `wildcards = "deny"`, and explicit git allowlisting for `scriber`.

## Relaxing a Gate

Relax a check only with measured evidence (false positives on generated code or disproportionate failure rate), narrow the exception to the smallest possible item (`#[expect(lint, reason = "...")]` or a single `deny.toml` entry with an inline reason), and document the reason next to the exception.
