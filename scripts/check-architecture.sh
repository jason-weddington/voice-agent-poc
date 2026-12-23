#!/usr/bin/env bash
# Architecture guardrails for voice-agent-poc.
# Each rule prints what it found, and the script exits non-zero if any rule fails.
# scripts/selftest-checks.sh plants a violation of each rule and requires this
# script to catch it.
set -uo pipefail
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
prepend_path /opt/homebrew/opt/rustup/bin
prepend_path /opt/homebrew/bin
prepend_path "${HOME:-}/.local/bin"
prepend_path "${HOME:-}/.cargo/bin"
export PATH

fail=0
bad() {
  echo "check-architecture: $*" >&2
  fail=1
}

# Non-comment lines of the Rust files under a directory, as file:line:text.
rust_code() {
  grep -rnE --include='*.rs' "$1" "$2" | grep -vE '^[^:]+:[0-9]+:[[:space:]]*//'
}

# 1. Dependency direction: voice-core has zero async, network, UI, audio, or OS
#    runtime dependencies in its normal dependency tree.
if deps=$(cargo tree -p voice-core --locked -e normal --prefix none 2>/dev/null | awk '{print $1}' | sort -u); then
  banned_crates=(
    tokio async-std smol futures futures-executor embassy-executor
    reqwest hyper axum tonic ureq surf tungstenite tokio-tungstenite socket2 mio
    tauri tauri-build wry tao eframe egui iced gpui
    cpal rodio coreaudio-rs coreaudio-sys hound rubato webrtc-vad ort mlx-rs scriber-engine
    objc2 objc2-avf-audio objc2-foundation
    libc nix rustix windows-sys tempfile notify ctrlc signal-hook dirs directories
    voice-engine voice-cli
  )
  for banned in "${banned_crates[@]}"; do
    if grep -qx "$banned" <<<"$deps"; then
      bad "voice-core depends on banned crate: $banned"
    fi
  done
  if prefix_hits=$(grep -E '^(tauri-|objc2-|coreaudio-)' <<<"$deps"); then
    while IFS= read -r crate; do
      [ -n "$crate" ] && bad "voice-core depends on banned crate: $crate"
    done <<<"$prefix_hits"
  fi
else
  bad "cargo tree failed for voice-core"
fi

# 2. Speech alone: voice-engine without default features leaves out recognition,
#    the language model harness, audio devices and the Japanese dictionary.
if deps=$(cargo tree -p voice-engine --no-default-features --locked -e normal --prefix none 2>/dev/null | awk '{print $1}' | sort -u); then
  for banned in scriber-core scriber-engine harness cpal lindera; do
    if grep -qx "$banned" <<<"$deps"; then
      bad "voice-engine without default features depends on: $banned"
    fi
  done
else
  bad "cargo tree failed for voice-engine without default features"
fi

# 3. Purity: zero direct I/O, network, process, env, thread, async, or wall-clock
#    calls in crates/voice-core/src (every effect goes through a port in ports.rs).
io='std::(fs|net|process|env|thread)|std::io::(stdin|stdout|stderr)|std::time::(Instant|SystemTime)|(File|OpenOptions|TcpStream|TcpListener|UdpSocket|UnixStream|UnixListener|Command)::|(Instant|SystemTime)::now|async[[:space:]]+(fn|move|\{)|\.await([^[:alnum:]_]|$)|(^|[^[:alnum:]_])(tokio|async_std|smol|futures)::'
if hits=$(rust_code "$io" crates/voice-core/src); then
  bad "direct I/O, process, env, thread, async, or wall-clock call in crates/voice-core/src (use a port in ports.rs):"$'\n'"$hits"
fi

# 4. Thin shell: crates/voice-cli/src must contain only main.rs.
if [ ! -f crates/voice-cli/src/main.rs ]; then
  bad "crates/voice-cli/src/main.rs is missing"
fi
if [ -d crates/voice-cli/src ]; then
  extra=$(find crates/voice-cli/src -type f ! -path 'crates/voice-cli/src/main.rs' | sort)
  if [ -n "$extra" ]; then
    bad "crates/voice-cli/src must contain only main.rs (move logic to voice-core or voice-engine):"$'\n'"$extra"
  fi
else
  bad "crates/voice-cli/src directory is missing"
fi

# 5. No #[allow(...)] or #![allow(...)] anywhere across crates/:
#    exceptions must use #[expect(lint, reason = "...")].
if hits=$(rust_code '#!?\[[[:space:]]*allow[[:space:]]*\(' crates); then
  bad "use #[expect(lint, reason = \"...\")], not #[allow]:"$'\n'"$hits"
fi

exit "$fail"
