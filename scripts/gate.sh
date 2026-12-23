#!/usr/bin/env bash
# The ONE definition of the quality gate (docs/quality-gates.md). lefthook
# calls `pre-commit` on every commit, branches and Vortac workflows call `merge`
# before landing, `pre-push` is a manual bar matching `full` with a docs-only
# short-circuit, `full` runs the full suite unconditionally, and `release` runs
# the macOS release gate plus mutation testing over `voice-core`.
#
#   scripts/gate.sh pre-commit   fast per-commit checks on the staged index (docs-only skips Rust steps)
#   scripts/gate.sh merge        branch/PR gate: static checks, plain tests, voice-core coverage, doctests, audits
#   scripts/gate.sh pre-push     manual pre-push check (same bar as full, with docs-only skip)
#   scripts/gate.sh full         comprehensive check with tz/locale & ambient-state reruns, never skipped
#   scripts/gate.sh release      macOS-only release gate: full plus cargo mutants over voice-core
#
# Any mode accepts `--plan` to print planned steps to stderr without running
# them or mutating disk. Every step CHECKS; none rewrites a tracked file.
# Steps run in order and the script fails closed on the first failure.
set -euo pipefail

# Resolve a relative GIT_INDEX_FILE before changing directories into repo root.
case "${GIT_INDEX_FILE:-}" in
  ""|/*) ;;
  *) export GIT_INDEX_FILE="$PWD/$GIT_INDEX_FILE" ;;
esac

cd "$(dirname "$0")/.."

# Ensure rustup/cargo and gate CLIs are reachable in non-login automation shells
# ($HOME/.cargo/bin highest priority, then $HOME/.local/bin, then Homebrew).
prepend_path() {
  local dir=$1
  [ -d "$dir" ] || return 0
  case ":${PATH:-}:" in
    *":$dir:"*) ;;
    *) PATH="$dir${PATH:+:$PATH}" ;;
  esac
}
prepend_path /usr/local/bin
prepend_path /opt/homebrew/opt/rustup/bin
prepend_path /opt/homebrew/bin
prepend_path "${HOME:-}/.local/bin"
prepend_path "${HOME:-}/.cargo/bin"
export PATH

usage="usage: gate.sh pre-commit|merge|pre-push|full|release [--plan]"
if [ "$#" -lt 1 ]; then
  echo "$usage" >&2
  exit 2
fi

mode=$1
case "$mode" in
  pre-commit|merge|pre-push|full|release) ;;
  *) echo "unknown mode: $mode ($usage)" >&2; exit 2 ;;
esac
shift

plan=false
while [ "$#" -gt 0 ]; do
  case "$1" in
    --plan)
      if $plan; then
        echo "duplicate --plan" >&2
        exit 2
      fi
      plan=true
      ;;
    *)
      echo "unknown argument: $1 ($usage)" >&2
      exit 2
      ;;
  esac
  shift
done

# Coverage floor for pure domain crate voice-core (ratchet up, never down).
RUST_COVERAGE_FLOOR="${RUST_COVERAGE_FLOOR:-100}"
COVERAGE_IGNORE_REGEX='(^|/)crates/(voice-engine|voice-cli)/'

# Gate runs are one-shot, so incremental state only bloats target/.
export CARGO_INCREMENTAL=0

# Release execution requires macOS (Darwin); release --plan works on any host.
if [ "$mode" = release ] && ! $plan && [ "$(uname -s)" != "Darwin" ]; then
  echo "gate: release mode requires macOS (Darwin), found $(uname -s)" >&2
  exit 1
fi

# Materialise the staged git index into a private temporary checkout for pre-commit
# so unstaged working-tree edits can never mask a broken staged commit.
if [ "$mode" = pre-commit ] && ! $plan && [ -z "${_GATE_STAGED_CHECKOUT:-}" ]; then
  outer_repo=$PWD
  snapshot=$(mktemp -d "${TMPDIR:-/tmp}/gate-staged.XXXXXX")
  trap 'rm -rf "$snapshot"' EXIT
  trap 'exit 129' HUP
  trap 'exit 130' INT
  trap 'exit 143' TERM
  snapshot=$(cd "$snapshot" && pwd -P)

  if ! (
    head=$(git rev-parse --verify --quiet HEAD 2>/dev/null) || head=
    object_format=$(git rev-parse --show-object-format) &&
    objects=$(git rev-parse --path-format=absolute --git-path objects) &&
    active_index=$(git rev-parse --path-format=absolute --git-path index) &&
    cp "$active_index" "$snapshot/index" &&
    mkdir "$snapshot/objects" &&
    main=$(git rev-parse --verify --quiet refs/remotes/origin/main 2>/dev/null) || main=
    tree=$(GIT_INDEX_FILE="$snapshot/index" GIT_OBJECT_DIRECTORY="$snapshot/objects" \
      GIT_ALTERNATE_OBJECT_DIRECTORIES="$objects${GIT_ALTERNATE_OBJECT_DIRECTORIES:+:$GIT_ALTERNATE_OBJECT_DIRECTORIES}" \
      git -c core.splitIndex=false write-tree) || exit 1
    for name in $(git rev-parse --local-env-vars); do unset "$name"; done
    git init -q --template= --object-format="$object_format" "$snapshot/staged" || exit 1
    cd "$snapshot/staged" || exit 1
    mkdir -p .git/info .git/objects/info &&
    printf '%s\n' "$objects" "$snapshot/objects" > .git/objects/info/alternates &&
    { [ -z "$head" ] || git update-ref --no-deref HEAD "$head"; } &&
    { [ -z "$main" ] || git update-ref refs/remotes/origin/main "$main"; } &&
    git read-tree "$tree" &&
    printf '%s\n' '* -text -crlf -filter -ident !eol !working-tree-encoding' > .git/info/attributes &&
    git -c core.symlinks=true checkout-index --all
  ); then
    echo "gate: could not materialise the staged tree" >&2
    exit 1
  fi

  for name in $(git rev-parse --local-env-vars); do unset "$name"; done
  if [ ! -f "$snapshot/staged/scripts/gate.sh" ]; then
    echo "gate: staged tree does not contain scripts/gate.sh" >&2
    exit 1
  fi

  # Reuse this checkout's own target/ so warm commits stay fast without sharing
  # build artifacts across separate checkouts.
  if [ -z "${CARGO_TARGET_DIR:-}" ]; then
    export CARGO_TARGET_DIR="$outer_repo/target"
  fi
  unset CARGO_BUILD_TARGET_DIR
  mkdir -p "$CARGO_TARGET_DIR/gate-tmp"
  export TMPDIR="$CARGO_TARGET_DIR/gate-tmp" TMP="$CARGO_TARGET_DIR/gate-tmp" TEMP="$CARGO_TARGET_DIR/gate-tmp"
  export _GATE_STAGED_CHECKOUT="$snapshot"
  cd "$snapshot/staged"
  bash scripts/gate.sh pre-commit
  exit $?
fi

if [ "$mode" = pre-commit ] && ! $plan; then
  if [ "$PWD" != "${_GATE_STAGED_CHECKOUT:-}/staged" ]; then
    echo "gate: staged checkout context is unavailable" >&2
    exit 1
  fi
  unset _GATE_STAGED_CHECKOUT
elif ! $plan; then
  mkdir -p "$PWD/target/gate-tmp"
  export TMPDIR="$PWD/target/gate-tmp" TMP="$PWD/target/gate-tmp" TEMP="$PWD/target/gate-tmp"
fi

step() {
  local name=$1
  shift
  if $plan; then
    echo "plan: $name" >&2
    return 0
  fi
  echo "gate: $name" >&2
  if ! "$@"; then
    echo "gate: FAILED at step '$name'" >&2
    exit 1
  fi
}

finish() {
  if $plan; then
    echo "gate: $mode plan listed" >&2
  else
    echo "gate: $mode passed" >&2
  fi
  exit 0
}

# Call each desktop frontend command as its own fail-closed `step` (never wrap
# this helper in `step`, because Bash disables `set -e` inside `if ! "$@"`).
run_desktop_frontend_steps() {
  step desktop-install pnpm --dir apps/desktop install --frozen-lockfile
  step desktop-check pnpm --dir apps/desktop run check
  step desktop-lint pnpm --dir apps/desktop run lint
  step desktop-build pnpm --dir apps/desktop run build
  step desktop-e2e env TMPDIR=/tmp TMP=/tmp TEMP=/tmp pnpm --dir apps/desktop run test:e2e
}

# voice-engine built for speech alone. Like the desktop helpers, call it directly.
run_speech_only_steps() {
  step speech-only-clippy cargo clippy -p voice-engine --no-default-features --all-targets --locked -- -D warnings
  step speech-only-test cargo nextest run -p voice-engine --no-default-features --locked
}

# voice-engine's Japanese words and readings, without the conversation parts.
run_japanese_steps() {
  step japanese-clippy cargo clippy -p voice-engine --no-default-features --features japanese --all-targets --locked -- -D warnings
  step japanese-test cargo nextest run -p voice-engine --no-default-features --features japanese --locked
}

run_desktop_rust_steps() {
  step desktop-rust-fmt cargo fmt --manifest-path apps/desktop/Cargo.toml --all -- --check
  step desktop-rust-clippy cargo clippy --manifest-path apps/desktop/Cargo.toml --workspace --all-targets --locked -- -D warnings
  step desktop-rust-test cargo test --manifest-path apps/desktop/Cargo.toml --workspace --locked
  step desktop-rust-deny cargo deny --manifest-path apps/desktop/Cargo.toml --config apps/desktop/deny.toml --locked check
}

docs_only=false
if ! $plan; then
  case "$mode" in
    pre-commit)
      if scripts/docs-only.sh staged 2>/dev/null; then
        docs_only=true
      fi
      ;;
    pre-push)
      if scripts/docs-only.sh push 2>/dev/null; then
        docs_only=true
      fi
      ;;
    merge|full|release) ;;
  esac
fi

if $docs_only; then
  step typos typos
  case "$mode" in
    pre-commit) step gitleaks gitleaks git --staged --redact --no-banner ;;
    pre-push) step gitleaks gitleaks dir . --redact --no-banner ;;
  esac
  echo "gate: docs-only change, Rust steps skipped" >&2
  finish
fi

# ---- cheap checks: always run on code changes and --plan --------------------
step fmt cargo fmt --all -- --check
step cargo-sort cargo sort --workspace --grouped --check
step typos typos
case "$mode" in
  pre-commit) step gitleaks gitleaks git --staged --redact --no-banner ;;
  merge|pre-push|full|release) step gitleaks gitleaks dir . --redact --no-banner ;;
esac

# ---- architecture guardrails & conditional/unconditional selftests ----------
step architecture scripts/check-architecture.sh
step mac-updates-test scripts/test-mac-updates.sh
step install-signing-test scripts/test-install-signing.sh

run_selftest=false
case "$mode" in
  pre-commit) ;;
  pre-push|full|release) run_selftest=true ;;
  merge)
    checker_inputs=(
      scripts/check-architecture.sh
      scripts/docs-only.sh
      scripts/selftest-checks.sh
      scripts/gate.sh
      Cargo.toml
      clippy.toml
      deny.toml
      _typos.toml
      .gitleaks.toml
      .cargo/mutants.toml
      .config/nextest.toml
      lefthook.yml
    )
    if $plan; then
      run_selftest=true
    elif ! base=$(git merge-base HEAD origin/main 2>/dev/null); then
      run_selftest=true
    elif ! git --literal-pathspecs diff --quiet --no-ext-diff --no-textconv --no-renames "$base" -- "${checker_inputs[@]}"; then
      run_selftest=true
    elif untracked=$(git ls-files --others --exclude-standard -- "${checker_inputs[@]}") && [ -n "$untracked" ]; then
      run_selftest=true
    fi
    ;;
esac
if $run_selftest; then
  step checks-selftest scripts/selftest-checks.sh
fi

step clippy cargo clippy --workspace --all-targets --locked -- -D warnings

if [ "$mode" = pre-commit ]; then
  finish
fi

# ---- merge gate: plain tests, clean voice-core coverage, doctests, audits ---
if [ "$mode" = merge ]; then
  step tests-plain cargo nextest run --workspace --locked
  run_speech_only_steps
  run_japanese_steps
  # Clean workspace instrumented binaries first so stale coverage maps from an
  # earlier commit on a reused checkout cannot double line counts.
  step coverage-clean cargo llvm-cov clean --workspace
  step coverage-run cargo llvm-cov nextest --workspace --locked --no-report
  step coverage-report cargo llvm-cov report \
    --ignore-filename-regex "$COVERAGE_IGNORE_REGEX" \
    --fail-under-lines "$RUST_COVERAGE_FLOOR" \
    --show-missing-lines
  # nextest does not run doctests; without this they silently never run.
  step doctests cargo test --doc --workspace --locked
  step machete cargo machete
  step deny cargo deny check
  run_desktop_frontend_steps
  run_desktop_rust_steps
  finish
fi

# ---- pre-push (manual), full, and release -----------------------------------
# Clean workspace instrumented binaries first, then share one instrumented
# build across standard, timezone/decimal-comma, and ambient-state test passes
# before checking the voice-core coverage floor once.
step coverage-clean cargo llvm-cov clean --workspace
step tests cargo llvm-cov nextest --workspace --locked --no-report
step tests-tz-locale env TZ=Pacific/Chatham LANG=de_DE.UTF-8 LC_ALL=de_DE.UTF-8 \
  cargo llvm-cov nextest --workspace --locked --no-report

ambient_cargo_home="${CARGO_HOME:-$HOME/.cargo}"
ambient_rustup_home="${RUSTUP_HOME:-$HOME/.rustup}"
step tests-ambient env \
  CARGO_HOME="$ambient_cargo_home" \
  RUSTUP_HOME="$ambient_rustup_home" \
  HOME=/nonexistent/gate-ambient/home \
  XDG_CONFIG_HOME=/nonexistent/gate-ambient/config \
  GIT_CONFIG_NOSYSTEM=1 \
  cargo llvm-cov nextest --workspace --locked --no-report

step coverage-report cargo llvm-cov report \
  --ignore-filename-regex "$COVERAGE_IGNORE_REGEX" \
  --fail-under-lines "$RUST_COVERAGE_FLOOR" \
  --show-missing-lines
step doctests cargo test --doc --workspace --locked
run_speech_only_steps
run_japanese_steps
step machete cargo machete
step deny cargo deny check
run_desktop_frontend_steps
run_desktop_rust_steps

# Mutation testing runs only at macOS release time. Disabling debuginfo avoids
# large .rcgu.o buildup on macOS during mutation runs.
if [ "$mode" = release ]; then
  if ! $plan; then
    rm -rf target/mutants-tmp
    mkdir -p target/mutants-tmp
  fi
  step mutants env \
    TMPDIR="$PWD/target/mutants-tmp" \
    CARGO_INCREMENTAL=0 \
    CARGO_PROFILE_DEV_DEBUG=0 \
    CARGO_PROFILE_TEST_DEBUG=0 \
    cargo mutants --no-shuffle
fi

finish
