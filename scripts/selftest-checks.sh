#!/usr/bin/env bash
# Prove the custom checks catch what they claim to. A check that relies on the
# ABSENCE of something proves nothing unless a violation is planted: each case
# copies the workspace to an isolated temp directory, verifies the clean baseline
# passes, plants one violation offline, and verifies the check catches it.
set -uo pipefail

prepend_path() {
  local dir=$1
  [ -d "$dir" ] || return 0
  case ":${PATH:-}:" in
    *":$dir:"*) ;;
    *) PATH="$dir${PATH:+:$PATH}" ;;
  esac
}
prepend_path /opt/homebrew/opt/rustup/bin
prepend_path /opt/homebrew/bin
prepend_path "${HOME:-}/.local/bin"
prepend_path "${HOME:-}/.cargo/bin"
export PATH

repo=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d "${TMPDIR:-/tmp}/selftest-checks.XXXXXX")
trap 'rm -rf "$work"' EXIT
fail=0

# Copy tracked and untracked non-ignored files without target/ build artifacts.
fresh() {
  rm -rf "$work/t" && mkdir -p "$work/t"
  (cd "$repo" && git ls-files -co --exclude-standard -z | tar --null -T - -cf -) | tar -C "$work/t" -xf -
}

# Verify clean baseline passes before planting violations.
fresh
if ! baseline_out=$(cd "$work/t" && bash scripts/check-architecture.sh 2>&1); then
  echo "selftest: clean baseline failed scripts/check-architecture.sh:" >&2
  echo "$baseline_out" >&2
  exit 1
fi
echo "selftest: ok: clean baseline passes" >&2

# expect_fail <name> <check command> <plant command> <expected regex>
expect_fail() {
  local name=$1 check=$2 plant=$3 want=$4 out
  fresh
  if ! out=$(cd "$work/t" && bash -c "$check" 2>&1); then
    echo "selftest: '$check' fails on clean tree (case: $name):" >&2
    echo "$out" >&2
    fail=1
    return
  fi
  if ! (cd "$work/t" && bash -c "$plant") >/dev/null 2>&1; then
    echo "selftest: could not plant: $name" >&2
    fail=1
    return
  fi
  if out=$(cd "$work/t" && bash -c "$check" 2>&1); then
    echo "selftest: '$check' MISSED a planted violation: $name" >&2
    fail=1
  elif ! grep -qE "$want" <<<"$out"; then
    echo "selftest: '$check' failed, but not for '$name':" >&2
    echo "$out" >&2
    fail=1
  else
    echo "selftest: ok: $name" >&2
  fi
}

arch="bash scripts/check-architecture.sh"
core="crates/voice-core"
engine="crates/voice-engine"
cli="crates/voice-cli"

# Plant a local path dummy crate so cargo tree --locked works completely offline.
plant_fake_dep() {
  local dep=$1
  local fake_dir="fake-$dep"
  local manifest="crates/voice-core/Cargo.toml"
  mkdir -p "$fake_dir/src" &&
    printf '[package]\nname = "%s"\nversion = "1.0.0"\nedition = "2024"\npublish = false\n' "$dep" > "$fake_dir/Cargo.toml" &&
    : > "$fake_dir/src/lib.rs" || return 1

  if grep -q '^\[dependencies\]' "$manifest"; then
    awk -v dep="$dep" -v fdir="../../$fake_dir" '
      { print }
      /^\[dependencies\]/ && !done {
        print dep " = { path = \"" fdir "\" }"
        done = 1
      }
    ' "$manifest" > "$manifest.tmp" && mv "$manifest.tmp" "$manifest" || return 1
  else
    printf '\n[dependencies]\n%s = { path = "../../%s" }\n' "$dep" "$fake_dir" >> "$manifest" || return 1
  fi
  cargo update --offline -p voice-core -q
}
export -f plant_fake_dep

expect_fail "voice-core depends on tokio" "$arch" \
  "plant_fake_dep tokio" \
  'voice-core depends on banned crate: tokio'

expect_fail "voice-core depends on cpal" "$arch" \
  "plant_fake_dep cpal" \
  'voice-core depends on banned crate: cpal'

expect_fail "speech-only voice-engine depends on cpal" "$arch" \
  "plant_fake_dep cpal" \
  'voice-engine without default features depends on: cpal'

expect_fail "speech-only voice-engine depends on lindera" "$arch" \
  "plant_fake_dep lindera" \
  'voice-engine without default features depends on: lindera'

expect_fail "voice-core depends on reqwest" "$arch" \
  "plant_fake_dep reqwest" \
  'voice-core depends on banned crate: reqwest'

expect_fail "voice-core direct fs I/O" "$arch" \
  "printf 'fn bad() { let _ = std::fs::read(\"x\"); }\n' >> $core/src/lib.rs" \
  'direct I/O'

expect_fail "voice-core direct net I/O" "$arch" \
  "printf 'fn bad() { let _ = std::net::TcpStream::connect(\"127.0.0.1:1\"); }\n' >> $core/src/lib.rs" \
  'direct I/O'

expect_fail "voice-core direct process" "$arch" \
  "printf 'fn bad() { let _ = std::process::Command::new(\"ls\"); }\n' >> $core/src/lib.rs" \
  'direct I/O'

expect_fail "voice-core direct env" "$arch" \
  "printf 'fn bad() { let _ = std::env::var(\"HOME\"); }\n' >> $core/src/lib.rs" \
  'direct I/O'

expect_fail "voice-core direct thread" "$arch" \
  "printf 'fn bad() { let _ = std::thread::spawn(|| {}); }\n' >> $core/src/lib.rs" \
  'direct I/O'

expect_fail "voice-core direct async" "$arch" \
  "printf 'async fn bad() {}\n' >> $core/src/lib.rs" \
  'direct I/O'

expect_fail "voice-core direct wall-clock" "$arch" \
  "printf 'fn bad() { let _ = std::time::Instant::now(); }\n' >> $core/src/lib.rs" \
  'direct I/O'

expect_fail "extra file in voice-cli/src" "$arch" \
  "printf '//! extra\n' > $cli/src/extra.rs" \
  'must contain only main\.rs'

expect_fail "item-level #[allow] in voice-core" "$arch" \
  "printf '#[allow(dead_code)]\nfn g() {}\n' >> $core/src/lib.rs" \
  'not #\[allow\]'

expect_fail "crate-level #![allow] in voice-cli" "$arch" \
  "{ printf '#![allow(missing_docs)]\n'; cat $cli/src/main.rs; } > $cli/src/main.rs.tmp && mv $cli/src/main.rs.tmp $cli/src/main.rs" \
  'not #\[allow\]'

expect_fail "item-level #[allow] in voice-engine" "$arch" \
  "printf '#[allow(unused)]\nfn g() {}\n' >> $engine/src/lib.rs" \
  'not #\[allow\]'

# Exercise scripts/docs-only.sh across unborn HEAD, normal HEAD, GIT_INDEX_FILE,
# push mode, and fail-safe paths.
docs_case() {
  fresh
  (
    for name in $(git rev-parse --local-env-vars); do
      unset "$name"
    done
    cd "$work/t" || exit 1
    git init -q || exit 1
    git config user.name selftest || exit 1
    git config user.email selftest@example.com || exit 1
    git config commit.gpgsign false || exit 1

    # 1. Unborn HEAD + docs-only staged -> exits 0
    git add README.md docs/quality-gates.md || exit 1
    if ! bash scripts/docs-only.sh staged 2>/dev/null; then
      echo "selftest: docs-only.sh failed on unborn HEAD docs-only staged" >&2
      exit 1
    fi
    echo "selftest: ok: docs-only.sh unborn HEAD docs-only" >&2

    # 2. Unborn HEAD + code staged -> exits non-zero
    git add "$core/src/lib.rs" || exit 1
    if bash scripts/docs-only.sh staged 2>/dev/null; then
      echo "selftest: docs-only.sh MISSED code file on unborn HEAD" >&2
      exit 1
    fi
    echo "selftest: ok: docs-only.sh unborn HEAD rejects code" >&2

    # 3. Initial commit + empty diff -> exits non-zero (fail-safe)
    git add -A || exit 1
    git commit -q -m "chore: initial" || exit 1
    if bash scripts/docs-only.sh staged 2>/dev/null; then
      echo "selftest: docs-only.sh MISSED empty staged diff" >&2
      exit 1
    fi
    echo "selftest: ok: docs-only.sh empty staged diff fails safe" >&2

    # 4. Normal HEAD + docs-only staged edit -> exits 0
    printf '\n- selftest note\n' >> docs/friction-log.md
    git add docs/friction-log.md || exit 1
    if ! bash scripts/docs-only.sh staged 2>/dev/null; then
      echo "selftest: docs-only.sh failed on normal HEAD docs-only staged" >&2
      exit 1
    fi
    echo "selftest: ok: docs-only.sh normal HEAD docs-only" >&2

    # 5. Normal HEAD + code staged edit -> exits non-zero
    printf '\n# selftest comment\n' >> Cargo.toml
    git add Cargo.toml || exit 1
    if bash scripts/docs-only.sh staged 2>/dev/null; then
      echo "selftest: docs-only.sh MISSED staged Cargo.toml" >&2
      exit 1
    fi
    echo "selftest: ok: docs-only.sh normal HEAD rejects code" >&2

    # 6a. GIT_INDEX_FILE isolation: default index has code staged, custom index has docs-only
    printf '\n<!-- selftest -->\n' >> README.md || exit 1
    GIT_INDEX_FILE="$work/idx-docs" git read-tree HEAD || exit 1
    GIT_INDEX_FILE="$work/idx-docs" git add README.md || exit 1
    if ! GIT_INDEX_FILE="$work/idx-docs" bash scripts/docs-only.sh staged 2>/dev/null; then
      echo "selftest: docs-only.sh ignored GIT_INDEX_FILE for docs-only index" >&2
      exit 1
    fi
    echo "selftest: ok: docs-only.sh respects GIT_INDEX_FILE (docs-only)" >&2

    # 6b. GIT_INDEX_FILE isolation: default index has docs-only, custom index has code
    git reset -q HEAD -- Cargo.toml || exit 1
    git checkout -q -- Cargo.toml || exit 1
    git add README.md || exit 1
    GIT_INDEX_FILE="$work/idx-code" git read-tree HEAD || exit 1
    printf '\n# selftest comment\n' >> Cargo.toml || exit 1
    GIT_INDEX_FILE="$work/idx-code" git add Cargo.toml || exit 1
    if GIT_INDEX_FILE="$work/idx-code" bash scripts/docs-only.sh staged 2>/dev/null; then
      echo "selftest: docs-only.sh ignored GIT_INDEX_FILE for code index" >&2
      exit 1
    fi
    echo "selftest: ok: docs-only.sh respects GIT_INDEX_FILE (code)" >&2

    # Reset working tree and default index cleanly before push mode tests.
    git reset -q --hard HEAD || exit 1
    base_sha=$(git rev-parse HEAD) || exit 1
    git update-ref refs/remotes/origin/main "$base_sha" || exit 1

    # 7a. push mode with docs-only commit -> exits 0
    printf '\n- push docs note\n' >> docs/friction-log.md
    git add docs/friction-log.md || exit 1
    git commit -q -m "docs: update friction log" || exit 1
    if ! bash scripts/docs-only.sh push 2>/dev/null; then
      echo "selftest: docs-only.sh push failed on docs-only branch" >&2
      exit 1
    fi
    echo "selftest: ok: docs-only.sh push mode docs-only" >&2

    # 7b. push mode with code commit -> exits non-zero
    printf '\n# selftest comment\n' >> Cargo.toml
    git add Cargo.toml || exit 1
    git commit -q -m "chore: touch Cargo.toml" || exit 1
    if bash scripts/docs-only.sh push 2>/dev/null; then
      echo "selftest: docs-only.sh push MISSED code commit" >&2
      exit 1
    fi
    echo "selftest: ok: docs-only.sh push mode rejects code" >&2

    # 7c. push mode without origin/main -> exits non-zero (fail-safe)
    git update-ref -d refs/remotes/origin/main || exit 1
    if bash scripts/docs-only.sh push 2>/dev/null; then
      echo "selftest: docs-only.sh push MISSED missing origin/main" >&2
      exit 1
    fi
    echo "selftest: ok: docs-only.sh push mode fails safe without origin/main" >&2

    # 8. Unknown mode, missing mode, and non-git dir -> all exit non-zero
    if bash scripts/docs-only.sh bogus 2>/dev/null; then
      echo "selftest: docs-only.sh accepted unknown mode" >&2
      exit 1
    fi
    if bash scripts/docs-only.sh 2>/dev/null; then
      echo "selftest: docs-only.sh accepted missing mode" >&2
      exit 1
    fi
    mkdir -p "$work/not-a-repo"
    if (cd "$work/not-a-repo" && bash "$work/t/scripts/docs-only.sh" staged 2>/dev/null); then
      echo "selftest: docs-only.sh succeeded outside a git repository" >&2
      exit 1
    fi
    echo "selftest: ok: docs-only.sh invalid args and git error fail safe" >&2
  ) || fail=1
}
docs_case

exit "$fail"
