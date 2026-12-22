#!/usr/bin/env bash
# Portable Bash CLI regression suite for scripts/install.sh, scripts/sign-mac.sh,
# scripts/sparkle.sh, and scripts/mlx-metallib.sh.
# Uses a disposable fixture tree, isolated HOME/TMPDIR, real Node for JSON/plist
# checks, and PATH stubs for build, process guard, Sparkle acquisition/plist, and
# Apple commands. Never uses real Apple credentials, Apple tools, network access,
# a GUI, or real /Applications.
set -euo pipefail
unset CDPATH

repo_root=$(cd "$(dirname "$0")/.." && pwd)

REAL_NODE=$(command -v node)
REAL_MV=$(command -v mv)
REAL_RM=/bin/rm
[ -x "$REAL_RM" ] || REAL_RM=$(command -v rm)
REAL_TAR=$(command -v tar)
REAL_XZ=$(command -v xz)
REAL_CP=$(command -v cp)
REAL_MKDIR=$(command -v mkdir)
REAL_CHMOD=$(command -v chmod)
REAL_DIRNAME=$(command -v dirname)
REAL_BASENAME=$(command -v basename)
REAL_MKTEMP=$(command -v mktemp)
REAL_CAT=$(command -v cat)
REAL_BASH=$(command -v bash)
REAL_READLINK=$(command -v readlink)
REAL_TR=$(command -v tr)
REAL_LN=$(command -v ln)
REAL_STRINGS=$(command -v strings)
REAL_GREP=$(command -v grep)
REAL_SORT=$(command -v sort)
REAL_SHASUM=$(command -v shasum || true)
REAL_SHA256SUM=$(command -v sha256sum || true)
if [ -z "$REAL_SHASUM" ] && [ -z "$REAL_SHA256SUM" ]; then
  echo "test-install-signing: need shasum or sha256sum on PATH" >&2
  exit 1
fi

tmp_base=${TMPDIR:-/tmp}
tmp_base=${tmp_base%/}
work_root=$(mktemp -d "${tmp_base}/voice-agent-install-test.XXXXXX")
trap 'rm -rf "$work_root" || true' EXIT

pass_count=0
fail_count=0

fail_case() {
  echo "test-install-signing: FAIL: $1" >&2
  if [ $# -ge 2 ]; then
    echo "  detail: $2" >&2
  fi
  fail_count=$((fail_count + 1))
}

pass_case() {
  echo "test-install-signing: ok: $1" >&2
  pass_count=$((pass_count + 1))
}

# Build a clean disposable fixture repository and stub bin directory for one case.
setup_case() {
  local case_id=$1
  CASE_DIR="$work_root/$case_id"
  "$REAL_RM" -rf "$CASE_DIR"
  "$REAL_MKDIR" -p \
    "$CASE_DIR/repo/scripts" \
    "$CASE_DIR/repo/apps/desktop/src-tauri" \
    "$CASE_DIR/home" \
    "$CASE_DIR/tmp" \
    "$CASE_DIR/bin" \
    "$CASE_DIR/fake-apps" \
    "$CASE_DIR/out"

  "$REAL_CP" "$repo_root/scripts/install.sh" "$CASE_DIR/repo/scripts/install.sh"
  "$REAL_CP" "$repo_root/scripts/sign-mac.sh" "$CASE_DIR/repo/scripts/sign-mac.sh"
  "$REAL_CP" "$repo_root/scripts/sparkle.sh" "$CASE_DIR/repo/scripts/sparkle.sh"
  "$REAL_CP" "$repo_root/scripts/mlx-metallib.sh" "$CASE_DIR/repo/scripts/mlx-metallib.sh"
  "$REAL_CP" "$repo_root/apps/desktop/src-tauri/Entitlements.plist" \
    "$CASE_DIR/repo/apps/desktop/src-tauri/Entitlements.plist"
  "$REAL_CHMOD" +x \
    "$CASE_DIR/repo/scripts/install.sh" \
    "$CASE_DIR/repo/scripts/sign-mac.sh" \
    "$CASE_DIR/repo/scripts/sparkle.sh"

  "$REAL_CAT" > "$CASE_DIR/repo/apps/desktop/src-tauri/tauri.conf.json" <<'JSON'
{
  "productName": "Voice Agent"
}
JSON

  STUB_LOG="$CASE_DIR/calls.log"
  : > "$STUB_LOG"

  # Link minimal real utilities into isolated bin so PATH needs nothing else.
  ln -s "$REAL_NODE" "$CASE_DIR/bin/node"
  ln -s "$REAL_XZ" "$CASE_DIR/bin/xz"
  ln -s "$REAL_CP" "$CASE_DIR/bin/cp"
  ln -s "$REAL_MKDIR" "$CASE_DIR/bin/mkdir"
  ln -s "$REAL_CHMOD" "$CASE_DIR/bin/chmod"
  ln -s "$REAL_DIRNAME" "$CASE_DIR/bin/dirname"
  ln -s "$REAL_BASENAME" "$CASE_DIR/bin/basename"
  ln -s "$REAL_MKTEMP" "$CASE_DIR/bin/mktemp"
  ln -s "$REAL_BASH" "$CASE_DIR/bin/bash"
  ln -s "$REAL_READLINK" "$CASE_DIR/bin/readlink"
  ln -s "$REAL_TR" "$CASE_DIR/bin/tr"
  ln -s "$REAL_LN" "$CASE_DIR/bin/ln"
  ln -s "$REAL_STRINGS" "$CASE_DIR/bin/strings"
  ln -s "$REAL_GREP" "$CASE_DIR/bin/grep"
  ln -s "$REAL_SORT" "$CASE_DIR/bin/sort"

  # Helper sourced by stubs to log exact argv vectors and reject leaked password env.
  "$REAL_CAT" > "$CASE_DIR/stub-lib.sh" <<'EOF'
#!/usr/bin/env bash
stub_check_no_pw_env() {
  if [ -n "${VOICE_AGENT_SIGN_KEYCHAIN_PASSWORD+x}" ]; then
    echo "STUB_ERROR: VOICE_AGENT_SIGN_KEYCHAIN_PASSWORD leaked into child environment ($1)" >&2
    exit 99
  fi
}
stub_log() {
  local out=""
  local first=1
  local arg=""
  for arg in "$@"; do
    if [ "$first" -eq 0 ]; then
      out="${out}<SEP>"
    fi
    out="${out}${arg}"
    first=0
  done
  printf '%s\n' "$out" >> "$STUB_LOG"
}
EOF

  # Stub: pgrep
  "$REAL_CAT" > "$CASE_DIR/bin/pgrep" <<EOF
#!$REAL_BASH
set -euo pipefail
. "$CASE_DIR/stub-lib.sh"
stub_check_no_pw_env pgrep
stub_log pgrep "\$@"
if [ "\${STUB_PGREP_RUNNING:-0}" = "1" ]; then
  echo "12345"
  exit 0
fi
exit 1
EOF

  # Stub: pnpm
  "$REAL_CAT" > "$CASE_DIR/bin/pnpm" <<EOF
#!$REAL_BASH
set -euo pipefail
. "$CASE_DIR/stub-lib.sh"
stub_check_no_pw_env pnpm
stub_log pnpm "\$@"
if [ "\${1:-}" = "tauri" ] && [ "\${2:-}" = "build" ]; then
  if [ "\${STUB_PNPM_SKIP_BUNDLE:-0}" != "1" ]; then
    "$REAL_MKDIR" -p "target/release/bundle/macos/Voice Agent.app/Contents/MacOS"
    printf 'fake-binary\n' > "target/release/bundle/macos/Voice Agent.app/Contents/MacOS/voice-agent-app"
    if [ "\${STUB_PNPM_SKIP_METALLIB:-0}" != "1" ]; then
      "$REAL_MKDIR" -p "target/release/bundle/macos/Voice Agent.app/Contents/Resources"
      printf 'fake-metallib\n' > "target/release/bundle/macos/Voice Agent.app/Contents/Resources/mlx.metallib"
      "$REAL_LN" -sfn ../Resources/mlx.metallib "target/release/bundle/macos/Voice Agent.app/Contents/MacOS/mlx.metallib"
    fi
    if [ "\${STUB_PNPM_SKIP_INFO_PLIST:-0}" != "1" ]; then
      "$REAL_CAT" > "target/release/bundle/macos/Voice Agent.app/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleIdentifier</key>
	<string>com.jasonweddington.voice-agent</string>
	<key>CFBundleShortVersionString</key>
	<string>0.20.0</string>
	<key>CFBundleVersion</key>
	<string>0.20.0</string>
</dict>
</plist>
PLIST
    fi
  fi
fi
exit "\${STUB_PNPM_EXIT:-0}"
EOF

  # Stub: curl (offline Sparkle archive fetch stub)
  "$REAL_CAT" > "$CASE_DIR/bin/curl" <<EOF
#!$REAL_BASH
set -euo pipefail
. "$CASE_DIR/stub-lib.sh"
stub_check_no_pw_env curl
stub_log curl "\$@"
if [ "\${STUB_CURL_EXIT:-0}" != "0" ]; then
  echo "curl: simulated failure" >&2
  exit "\$STUB_CURL_EXIT"
fi
out_path=""
prev=""
for a in "\$@"; do
  if [ "\$prev" = "--output" ] || [ "\$prev" = "-o" ]; then
    out_path=\$a
    prev=""
    continue
  fi
  prev=\$a
done
if [ -z "\$out_path" ]; then
  echo "unexpected curl invocation without --output: \$*" >&2
  exit 98
fi
if [ -n "\${STUB_CURL_SOURCE_FILE:-}" ]; then
  "$REAL_CP" "\$STUB_CURL_SOURCE_FILE" "\$out_path"
else
  printf 'synthetic-unexpected-download\n' > "\$out_path"
fi
exit 0
EOF

  # Stub: shasum (computes real SHA-256 while logging exact argv)
  "$REAL_CAT" > "$CASE_DIR/bin/shasum" <<EOF
#!$REAL_BASH
set -euo pipefail
. "$CASE_DIR/stub-lib.sh"
stub_check_no_pw_env shasum
stub_log shasum "\$@"
if [ "\${STUB_SHASUM_EXIT:-0}" != "0" ]; then
  exit "\$STUB_SHASUM_EXIT"
fi
if [ "\${1:-}" != "-a" ] || [ "\${2:-}" != "256" ] || [ \$# -ne 3 ]; then
  echo "unexpected shasum invocation: \$*" >&2
  exit 98
fi
if [ -n "$REAL_SHASUM" ]; then
  exec "$REAL_SHASUM" -a 256 "\$3"
else
  exec "$REAL_SHA256SUM" "\$3"
fi
EOF

  # Stub: tar (delegates to real tar while logging exact argv and allowing failure injection)
  "$REAL_CAT" > "$CASE_DIR/bin/tar" <<EOF
#!$REAL_BASH
set -euo pipefail
. "$CASE_DIR/stub-lib.sh"
stub_check_no_pw_env tar
stub_log tar "\$@"
if [ "\${STUB_TAR_EXIT:-0}" != "0" ]; then
  echo "tar: simulated extraction failure" >&2
  exit "\$STUB_TAR_EXIT"
fi
exec "$REAL_TAR" "\$@"
EOF

  # Helper JS for plutil stub (written with quoted heredoc to avoid shell escaping issues).
  "$REAL_CAT" > "$CASE_DIR/plutil-helper.js" <<'JS'
const fs = require("fs");
const [key, kind, val, file] = process.argv.slice(2);
const escapeXml = (s) =>
  s.replace(/&/g, "&amp;")
   .replace(/</g, "&lt;")
   .replace(/>/g, "&gt;")
   .replace(/"/g, "&quot;")
   .replace(/'/g, "&apos;");
let xml = fs.readFileSync(file, "utf8");
const escKey = key.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
let valueNode = "";
if (kind === "string") {
  valueNode = "<string>" + escapeXml(val) + "</string>";
} else if (kind === "bool") {
  if (val === "true" || val === "YES") {
    valueNode = "<true/>";
  } else if (val === "false" || val === "NO") {
    valueNode = "<false/>";
  } else {
    process.exit(1);
  }
} else {
  process.exit(1);
}
const re = new RegExp("(<key>" + escKey + "</key>\\s*)(?:<string>[\\s\\S]*?</string>|<true\\s*/>|<false\\s*/>)");
if (re.test(xml)) {
  xml = xml.replace(re, (_, prefix) => prefix + valueNode);
} else {
  const idx = xml.lastIndexOf("</dict>");
  if (idx === -1) process.exit(1);
  xml = xml.slice(0, idx) + "\t<key>" + escapeXml(key) + "</key>\n\t" + valueNode + "\n" + xml.slice(idx);
}
fs.writeFileSync(file, xml, "utf8");
JS

  # Stub: plutil (supports -replace <key> -string <val>|--bool <val> -- <file> and -lint -- <file>)
  "$REAL_CAT" > "$CASE_DIR/bin/plutil" <<EOF
#!$REAL_BASH
set -euo pipefail
. "$CASE_DIR/stub-lib.sh"
stub_check_no_pw_env plutil
stub_log plutil "\$@"
case "\${1:-}" in
  -replace)
    if [ \$# -ne 6 ] || [ "\${5:-}" != "--" ]; then
      echo "unexpected plutil -replace invocation: \$*" >&2
      exit 98
    fi
    case "\${3:-}" in
      -string) kind="string" ;;
      -bool) kind="bool" ;;
      *)
        echo "unexpected plutil -replace type: \$*" >&2
        exit 98
        ;;
    esac
    if [ "\${STUB_PLUTIL_REPLACE_EXIT:-0}" != "0" ]; then
      exit "\$STUB_PLUTIL_REPLACE_EXIT"
    fi
    if [ -n "\${STUB_PLUTIL_FAIL_KEY:-}" ] && [ "\$2" = "\$STUB_PLUTIL_FAIL_KEY" ]; then
      exit 1
    fi
    "$REAL_NODE" "$CASE_DIR/plutil-helper.js" "\$2" "\$kind" "\$4" "\$6"
    exit 0
    ;;
  -lint)
    if [ \$# -ne 3 ] || [ "\${2:-}" != "--" ]; then
      echo "unexpected plutil -lint invocation: \$*" >&2
      exit 98
    fi
    if [ "\${STUB_PLUTIL_LINT_EXIT:-0}" != "0" ]; then
      exit "\$STUB_PLUTIL_LINT_EXIT"
    fi
    if [ ! -f "\$3" ]; then
      exit 1
    fi
    printf '%s: OK\n' "\$3"
    exit 0
    ;;
  *)
    echo "unexpected plutil invocation: \$*" >&2
    exit 98
    ;;
esac
EOF

  # Stub: security
  "$REAL_CAT" > "$CASE_DIR/bin/security" <<EOF
#!$REAL_BASH
set -euo pipefail
. "$CASE_DIR/stub-lib.sh"
stub_check_no_pw_env security
stub_log security "\$@"
sub=\${1:-}
case "\$sub" in
  unlock-keychain)
    if [ "\${STUB_SECURITY_UNLOCK_FAIL:-0}" = "1" ]; then
      if [ "\${STUB_SECURITY_UNLOCK_ECHO_PW:-0}" = "1" ] && [ "\${2:-}" = "-p" ]; then
        echo "stdout leaked password: \${3:-}"
        echo "stderr leaked password: \${3:-}" >&2
      fi
      exit 1
    fi
    exit 0
    ;;
  find-identity)
    if [ "\${STUB_SECURITY_FIND_FAIL:-0}" = "1" ]; then
      echo "security: find-identity failed" >&2
      exit 1
    fi
    if [ -n "\${STUB_SECURITY_FIND_OUT_FILE:-}" ]; then
      "$REAL_CAT" "\$STUB_SECURITY_FIND_OUT_FILE"
    else
      printf '  1) 0123456789ABCDEF0123456789ABCDEF01234567 "%s"\n     1 valid identities found\n' \
        "\${STUB_IDENTITY_NAME:-Developer ID Application: Example Corp (ABCDE12345)}"
    fi
    exit 0
    ;;
  *)
    echo "unexpected security subcommand: \$sub" >&2
    exit 98
    ;;
esac
EOF

  # Stub: codesign
  "$REAL_CAT" > "$CASE_DIR/bin/codesign" <<EOF
#!$REAL_BASH
set -euo pipefail
. "$CASE_DIR/stub-lib.sh"
stub_check_no_pw_env codesign
stub_log codesign "\$@"
case "\${1:-}" in
  --sign)
    last_arg=""
    for a in "\$@"; do last_arg=\$a; done
    if [ -n "\${STUB_CODESIGN_SIGN_FAIL_MATCH:-}" ]; then
      case "\$last_arg" in
        *"\$STUB_CODESIGN_SIGN_FAIL_MATCH"*) exit 1 ;;
      esac
    fi
    exit "\${STUB_CODESIGN_SIGN_EXIT:-0}"
    ;;
  --verify)
    last_arg=""
    for a in "\$@"; do last_arg=\$a; done
    if [ -n "\${STUB_CODESIGN_VERIFY_FAIL_MATCH:-}" ]; then
      case "\$last_arg" in
        *"\$STUB_CODESIGN_VERIFY_FAIL_MATCH"*) exit 1 ;;
      esac
    fi
    case "\$last_arg" in
      *"/voice-agent-extract."*)
        exit "\${STUB_CODESIGN_VERIFY_EXTRACTED_EXIT:-0}"
        ;;
      *)
        exit "\${STUB_CODESIGN_VERIFY_EXIT:-0}"
        ;;
    esac
    ;;
  --display)
    if [ "\${STUB_CODESIGN_DISPLAY_EXIT:-0}" != "0" ]; then
      exit "\$STUB_CODESIGN_DISPLAY_EXIT"
    fi
    if [ -n "\${STUB_CODESIGN_DISPLAY_FILE:-}" ]; then
      "$REAL_CAT" "\$STUB_CODESIGN_DISPLAY_FILE" >&2
    else
      {
        echo "Executable=apps/desktop/target/release/bundle/macos/Voice Agent.app/Contents/MacOS/voice-agent-app"
        echo "Identifier=com.example.voice-agent"
        echo "Format=app bundle with Mach-O thin (arm64)"
        echo "CodeDirectory v=20500 size=1000 flags=\${STUB_CODESIGN_FLAGS:-0x10000(runtime)} hashes=10+2 location=embedded"
        echo "Authority=\${STUB_CODESIGN_AUTHORITY:-Developer ID Application: Example Corp (ABCDE12345)}"
        echo "Authority=Developer ID Certification Authority"
        echo "Authority=Apple Root CA"
        echo "Timestamp=\${STUB_CODESIGN_TIMESTAMP:-Dec 13, 2026 at 12:00:00 PM}"
        echo "TeamIdentifier=\${STUB_CODESIGN_TEAM_ID:-ABCDE12345}"
      } >&2
    fi
    exit 0
    ;;
  *)
    echo "unexpected codesign invocation: \$*" >&2
    exit 98
    ;;
esac
EOF

  # Stub: xcrun
  "$REAL_CAT" > "$CASE_DIR/bin/xcrun" <<EOF
#!$REAL_BASH
set -euo pipefail
. "$CASE_DIR/stub-lib.sh"
stub_check_no_pw_env xcrun
stub_log xcrun "\$@"
case "\${1:-}" in
  notarytool)
    if [ -n "\${STUB_NOTARY_JSON_FILE:-}" ]; then
      "$REAL_CAT" "\$STUB_NOTARY_JSON_FILE"
    else
      printf '{"id":"sub-001","message":"Successfully received submission info","status":"Accepted"}\n'
    fi
    exit "\${STUB_NOTARY_EXIT:-0}"
    ;;
  stapler)
    case "\${2:-}" in
      staple)
        exit "\${STUB_STAPLER_STAPLE_EXIT:-0}"
        ;;
      validate)
        target_arg=\${3:-}
        case "\$target_arg" in
          *"/voice-agent-extract."*)
            exit "\${STUB_STAPLER_VALIDATE_EXTRACTED_EXIT:-0}"
            ;;
          *)
            exit "\${STUB_STAPLER_VALIDATE_EXIT:-0}"
            ;;
        esac
        ;;
      *)
        echo "unexpected stapler action: \${2:-}" >&2
        exit 98
        ;;
    esac
    ;;
  *)
    echo "unexpected xcrun tool: \${1:-}" >&2
    exit 98
    ;;
esac
EOF

  # Stub: spctl
  "$REAL_CAT" > "$CASE_DIR/bin/spctl" <<EOF
#!$REAL_BASH
set -euo pipefail
. "$CASE_DIR/stub-lib.sh"
stub_check_no_pw_env spctl
stub_log spctl "\$@"
exit "\${STUB_SPCTL_EXIT:-0}"
EOF

  # Stub: ditto (archives via tar; intercepts /Applications copies into fake-apps)
  "$REAL_CAT" > "$CASE_DIR/bin/ditto" <<EOF
#!$REAL_BASH
set -euo pipefail
. "$CASE_DIR/stub-lib.sh"
stub_check_no_pw_env ditto
stub_log ditto "\$@"
if [ "\${1:-}" = "-c" ] && [ "\${2:-}" = "-k" ] && [ "\${3:-}" = "--keepParent" ]; then
  src=\$4
  dst=\$5
  "$REAL_TAR" -C "\$("$REAL_DIRNAME" "\$src")" -cf "\$dst" "\$("$REAL_BASENAME" "\$src")"
  exit 0
elif [ "\${1:-}" = "-x" ] && [ "\${2:-}" = "-k" ]; then
  src=\$3
  dst=\$4
  if [ "\${STUB_DITTO_EXTRACT_EMPTY:-0}" = "1" ]; then
    exit 0
  fi
  "$REAL_TAR" -C "\$dst" -xf "\$src"
  exit 0
elif [ \$# -eq 2 ]; then
  src=\$1
  dst=\$2
  if [ "\${STUB_DITTO_COPY_EXIT:-0}" != "0" ]; then
    echo "ditto: simulated copy failure" >&2
    exit "\$STUB_DITTO_COPY_EXIT"
  fi
  case "\$dst" in
    /Applications/*)
      mapped="$CASE_DIR/fake-apps/\${dst#/Applications/}"
      "$REAL_MKDIR" -p "\$("$REAL_DIRNAME" "\$mapped")"
      "$REAL_CP" -RpP "\$src" "\$mapped"
      exit 0
      ;;
    *)
      if [ "\${STUB_DITTO_DEREF_SYMLINKS:-0}" = "1" ]; then
        "$REAL_CP" -RL "\$src" "\$dst"
      else
        "$REAL_CP" -RpP "\$src" "\$dst"
      fi
      exit 0
      ;;
  esac
fi
echo "unexpected ditto args: \$*" >&2
exit 98
EOF

  # Stub: mv (intercepts /Applications/* to fake-apps; delegates all other paths)
  "$REAL_CAT" > "$CASE_DIR/bin/mv" <<EOF
#!$REAL_BASH
set -euo pipefail
. "$CASE_DIR/stub-lib.sh"
stub_check_no_pw_env mv
has_apps=0
for a in "\$@"; do
  case "\$a" in
    /Applications/*) has_apps=1 ;;
  esac
done
if [ "\$has_apps" -eq 0 ]; then
  exec "$REAL_MV" "\$@"
fi
stub_log mv "\$@"
mapped_args=()
for a in "\$@"; do
  case "\$a" in
    /Applications/*)
      mapped_args[\${#mapped_args[@]}]="$CASE_DIR/fake-apps/\${a#/Applications/}"
      ;;
    *)
      mapped_args[\${#mapped_args[@]}]=\$a
      ;;
  esac
done
# On a real Mac host where /Applications/Voice Agent.app exists, install.sh runs
# mv /Applications/Voice Agent.app /Applications/Voice Agent.app.old even if fake-apps
# did not have a pre-existing copy; treat that swap cleanly.
if [ "\${#mapped_args[@]}" -eq 2 ] && [ ! -e "\${mapped_args[0]}" ]; then
  case "\${mapped_args[1]}" in
    *.old) exit 0 ;;
  esac
fi
exec "$REAL_MV" "\${mapped_args[@]}"
EOF

  # Stub: rm (intercepts /Applications/* to fake-apps; delegates all other paths)
  "$REAL_CAT" > "$CASE_DIR/bin/rm" <<EOF
#!$REAL_BASH
set -euo pipefail
. "$CASE_DIR/stub-lib.sh"
stub_check_no_pw_env rm
has_apps=0
for a in "\$@"; do
  case "\$a" in
    /Applications/*) has_apps=1 ;;
  esac
done
if [ "\$has_apps" -eq 0 ]; then
  exec "$REAL_RM" "\$@"
fi
stub_log rm "\$@"
mapped_args=()
for a in "\$@"; do
  case "\$a" in
    /Applications/*)
      mapped_args[\${#mapped_args[@]}]="$CASE_DIR/fake-apps/\${a#/Applications/}"
      ;;
    *)
      mapped_args[\${#mapped_args[@]}]=\$a
      ;;
  esac
done
exec "$REAL_RM" "\${mapped_args[@]}"
EOF

  "$REAL_CHMOD" +x \
    "$CASE_DIR/stub-lib.sh" \
    "$CASE_DIR/bin/pgrep" \
    "$CASE_DIR/bin/pnpm" \
    "$CASE_DIR/bin/curl" \
    "$CASE_DIR/bin/shasum" \
    "$CASE_DIR/bin/tar" \
    "$CASE_DIR/bin/plutil" \
    "$CASE_DIR/bin/security" \
    "$CASE_DIR/bin/codesign" \
    "$CASE_DIR/bin/xcrun" \
    "$CASE_DIR/bin/spctl" \
    "$CASE_DIR/bin/ditto" \
    "$CASE_DIR/bin/mv" \
    "$CASE_DIR/bin/rm"
}

# Run scripts/install.sh inside a clean environment for the current case.
# Usage: run_installer [--xtrace] [--env K=V ...] -- [installer args...]
run_installer() {
  local use_xtrace=0
  local env_pairs=()
  while [ $# -gt 0 ]; do
    case "$1" in
      --xtrace)
        use_xtrace=1
        shift
        ;;
      --env)
        env_pairs[${#env_pairs[@]}]=$2
        shift 2
        ;;
      --)
        shift
        break
        ;;
      *)
        echo "internal test bug: unexpected arg to run_installer: $1" >&2
        exit 99
        ;;
    esac
  done

  LAST_OUT="$CASE_DIR/stdout.txt"
  LAST_ERR="$CASE_DIR/stderr.txt"
  : > "$LAST_OUT"
  : > "$LAST_ERR"

  local bash_cmd=("$REAL_BASH")
  if [ "$use_xtrace" -eq 1 ]; then
    bash_cmd=("$REAL_BASH" "-x")
  fi

  local rc=0
  (
    cd "$CASE_DIR/repo"
    env -i \
      HOME="$CASE_DIR/home" \
      TMPDIR="$CASE_DIR/tmp" \
      PATH="$CASE_DIR/bin" \
      STUB_LOG="$STUB_LOG" \
      ${env_pairs[@]+"${env_pairs[@]}"} \
      "${bash_cmd[@]}" scripts/install.sh "$@"
  ) >"$LAST_OUT" 2>"$LAST_ERR" || rc=$?
  LAST_RC=$rc
}

assert_log_empty() {
  local name=$1
  if [ -s "$STUB_LOG" ]; then
    fail_case "$name" "expected no stub invocations, got: $("$REAL_CAT" "$STUB_LOG")"
    return 1
  fi
  return 0
}

assert_log_contains() {
  local name=$1
  local needle=$2
  if ! grep -Fqx -- "$needle" "$STUB_LOG"; then
    fail_case "$name" "missing exact call '$needle' in log: $("$REAL_CAT" "$STUB_LOG")"
    return 1
  fi
  return 0
}

assert_log_not_contains_prefix() {
  local name=$1
  local prefix=$2
  if grep -Fq -- "$prefix" "$STUB_LOG"; then
    fail_case "$name" "unexpected call matching '$prefix' in log: $("$REAL_CAT" "$STUB_LOG")"
    return 1
  fi
  return 0
}

assert_no_scratch_left() {
  local name=$1
  local extra_dir=${2:-}
  local leftover=""
  leftover=$(find "$CASE_DIR/tmp" -mindepth 1 -maxdepth 1 2>/dev/null || true)
  if [ -n "$leftover" ]; then
    fail_case "$name" "leftover temp entries in TMPDIR: $leftover"
    return 1
  fi
  if [ -n "$extra_dir" ]; then
    leftover=$(find "$extra_dir" -mindepth 1 -maxdepth 1 -name '.voice-agent-archive.*' 2>/dev/null || true)
    if [ -n "$leftover" ]; then
      fail_case "$name" "leftover staging entries in $extra_dir: $leftover"
      return 1
    fi
  fi
  return 0
}

# Canonical base64 encoding of 32 synthetic zero bytes (low-entropy test fixture).
SYNTH_ED_KEY="AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
SYNTH_FEED_URL="https://updates.example.test/stable/appcast.xml"
SYNTH_DEV_ID="Developer ID Application: Example Corp (ABCDE12345)"
SPARKLE_FIXTURE_SHA256=""

# Build a synthetic Sparkle-2.10.1.tar.xz archive for offline testing and record
# its real SHA-256 digest in SPARKLE_FIXTURE_SHA256.
build_sparkle_fixture() {
  local dest=$1
  local variant=${2:-valid}
  local stage="$CASE_DIR/sparkle-fixture-src-$variant"
  "$REAL_RM" -rf "$stage"
  "$REAL_MKDIR" -p "$stage"

  if [ "$variant" != "missing-framework" ]; then
    local fw="$stage/Sparkle.framework"
    "$REAL_MKDIR" -p \
      "$fw/Versions/B/Resources" \
      "$fw/Versions/B/XPCServices/Installer.xpc/Contents/MacOS" \
      "$fw/Versions/B/XPCServices/Downloader.xpc/Contents/MacOS" \
      "$fw/Versions/B/Updater.app/Contents/MacOS"

    printf '#!/bin/sh\n' > "$fw/Versions/B/Sparkle"
    printf '#!/bin/sh\n' > "$fw/Versions/B/Autoupdate"
    printf '#!/bin/sh\n' > "$fw/Versions/B/Updater.app/Contents/MacOS/Updater"
    printf '<plist/>\n' > "$fw/Versions/B/Updater.app/Contents/Info.plist"
    printf '#!/bin/sh\n' > "$fw/Versions/B/XPCServices/Installer.xpc/Contents/MacOS/Installer"
    printf '<plist/>\n' > "$fw/Versions/B/XPCServices/Installer.xpc/Contents/Info.plist"
    printf '#!/bin/sh\n' > "$fw/Versions/B/XPCServices/Downloader.xpc/Contents/MacOS/Downloader"
    printf '<plist/>\n' > "$fw/Versions/B/XPCServices/Downloader.xpc/Contents/Info.plist"
    printf '<plist/>\n' > "$fw/Versions/B/Resources/Info.plist"

    "$REAL_CHMOD" 755 \
      "$fw/Versions/B/Sparkle" \
      "$fw/Versions/B/Autoupdate" \
      "$fw/Versions/B/Updater.app/Contents/MacOS/Updater" \
      "$fw/Versions/B/XPCServices/Installer.xpc/Contents/MacOS/Installer" \
      "$fw/Versions/B/XPCServices/Downloader.xpc/Contents/MacOS/Downloader"

    if [ "$variant" = "broken-current-link" ]; then
      "$REAL_MKDIR" -p "$fw/Versions/Current"
    else
      ln -s "B" "$fw/Versions/Current"
    fi
    ln -s "Versions/Current/Sparkle" "$fw/Sparkle"
    ln -s "Versions/Current/Resources" "$fw/Resources"
    ln -s "Versions/Current/XPCServices" "$fw/XPCServices"
    ln -s "Versions/Current/Autoupdate" "$fw/Autoupdate"
    ln -s "Versions/Current/Updater.app" "$fw/Updater.app"

    if [ "$variant" = "missing-updater-app" ]; then
      "$REAL_RM" -rf "$fw/Versions/B/Updater.app"
    fi
    if [ "$variant" = "missing-downloader-xpc" ]; then
      "$REAL_RM" -rf "$fw/Versions/B/XPCServices/Downloader.xpc"
    fi
  fi

  if [ "$variant" != "missing-license" ]; then
    printf 'Sparkle synthetic MIT license (fixture)\n' > "$stage/LICENSE"
  fi

  # Include upstream CLI helpers that must NOT be embedded into Voice Agent.app.
  "$REAL_MKDIR" -p "$stage/bin"
  printf '#!/bin/sh\n' > "$stage/bin/generate_appcast"
  printf '#!/bin/sh\n' > "$stage/bin/sign_update"
  "$REAL_CHMOD" 755 "$stage/bin/generate_appcast" "$stage/bin/sign_update"

  local entries=()
  if [ -e "$stage/Sparkle.framework" ]; then
    entries[${#entries[@]}]="Sparkle.framework"
  fi
  if [ -e "$stage/LICENSE" ]; then
    entries[${#entries[@]}]="LICENSE"
  fi
  entries[${#entries[@]}]="bin"

  "$REAL_TAR" -C "$stage" -cJf "$dest" "${entries[@]}"
  "$REAL_RM" -rf "$stage"

  local raw_out=""
  if [ -n "$REAL_SHASUM" ]; then
    raw_out=$("$REAL_SHASUM" -a 256 "$dest")
  else
    raw_out=$("$REAL_SHA256SUM" "$dest")
  fi
  SPARKLE_FIXTURE_SHA256=${raw_out%%[ 	]*}
}

# Substitute the expected SHA-256 ONLY inside this case's disposable copy of scripts/sparkle.sh.
pin_fixture_sha_in_case() {
  local new_sha=$1
  "$REAL_NODE" -e '
    const fs = require("fs");
    const [file, sha] = process.argv.slice(1);
    const src = fs.readFileSync(file, "utf8");
    const updated = src.replace(
      /_VOICE_AGENT_SPARKLE_SHA256="[0-9a-f]{64}"/,
      `_VOICE_AGENT_SPARKLE_SHA256="${sha}"`
    );
    if (updated === src) {
      console.error("failed to substitute pinned SHA-256 in disposable sparkle.sh");
      process.exit(1);
    }
    fs.writeFileSync(file, updated, "utf8");
  ' "$CASE_DIR/repo/scripts/sparkle.sh" "$new_sha"
}

# Assert XML plist key values (KEY=VALUE for string, KEY=bool:true|false for boolean) and absent keys (!KEY).
assert_plist_entries() {
  local name=$1
  local plist_file=$2
  shift 2
  if ! "$REAL_NODE" -e '
    const fs = require("fs");
    const [file, ...checks] = process.argv.slice(1);
    const xml = fs.readFileSync(file, "utf8");
    const unescapeXml = (s) =>
      s.replace(/&apos;/g, "\x27")
       .replace(/&quot;/g, "\"")
       .replace(/&gt;/g, ">")
       .replace(/&lt;/g, "<")
       .replace(/&amp;/g, "&");
    const map = new Map();
    const re = /<key>([^<]+)<\/key>\s*(?:<string>([\s\S]*?)<\/string>|<(true|false)\s*\/>)/g;
    let m;
    while ((m = re.exec(xml)) !== null) {
      const k = unescapeXml(m[1]);
      if (m[3] !== undefined) {
        map.set(k, { type: "bool", value: m[3] === "true" });
      } else {
        map.set(k, { type: "string", value: unescapeXml(m[2]) });
      }
    }
    for (const check of checks) {
      if (check.startsWith("!")) {
        const k = check.slice(1);
        if (map.has(k)) {
          console.error(`expected key ${k} to be absent, found ${JSON.stringify(map.get(k))}`);
          process.exit(1);
        }
      } else {
        const eq = check.indexOf("=");
        const k = check.slice(0, eq);
        const v = check.slice(eq + 1);
        if (!map.has(k)) {
          console.error(`missing plist key ${k}`);
          process.exit(1);
        }
        const entry = map.get(k);
        if (v === "bool:true" || v === "bool:false") {
          const want = v === "bool:true";
          if (entry.type !== "bool" || entry.value !== want) {
            console.error(`plist key ${k}: expected bool ${want}, got ${JSON.stringify(entry)}`);
            process.exit(1);
          }
        } else if (entry.type !== "string" || entry.value !== v) {
          console.error(`plist key ${k}: expected string ${JSON.stringify(v)}, got ${JSON.stringify(entry)}`);
          process.exit(1);
        }
      }
    }
  ' "$plist_file" "$@"; then
    fail_case "$name" "Info.plist assertion failed for $plist_file"
    return 1
  fi
  return 0
}

# =============================================================================
# 1. CLI usage errors: exit 2 before building or side effects
# =============================================================================
check_usage_exit2() {
  local id=$1
  shift
  setup_case "usage-$id"
  run_installer -- "$@"
  if [ "$LAST_RC" -ne 2 ]; then
    fail_case "usage $id" "expected exit 2, got $LAST_RC (stderr: $("$REAL_CAT" "$LAST_ERR"))"
  elif assert_log_empty "usage $id"; then
    pass_case "usage $id exits 2 before building"
  fi
}

check_usage_exit2 "unknown-flag" --unknown
check_usage_exit2 "positional" extra-arg
check_usage_exit2 "archive-missing" --archive
check_usage_exit2 "archive-empty" --archive ""
check_usage_exit2 "archive-option-like-long" --archive --notarize
check_usage_exit2 "archive-option-like-short" --archive -x
check_usage_exit2 "archive-eq-empty" --archive=
check_usage_exit2 "archive-eq-option-like" --archive=--build-only

# =============================================================================
# 2. Archive destination rejects directories and symlinks before building
# =============================================================================
setup_case "archive-dir-dest"
"$REAL_MKDIR" -p "$CASE_DIR/out/existing-dir"
run_installer -- --build-only --archive "$CASE_DIR/out/existing-dir"
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "archive rejects directory destination" "expected non-zero exit"
elif assert_log_empty "archive rejects directory destination"; then
  pass_case "archive rejects directory destination before building"
fi

setup_case "archive-symlink-dest"
printf 'real\n' > "$CASE_DIR/out/real.zip"
ln -s "$CASE_DIR/out/real.zip" "$CASE_DIR/out/link.zip"
run_installer -- --build-only --archive "$CASE_DIR/out/link.zip"
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "archive rejects symlink destination" "expected non-zero exit"
elif assert_log_empty "archive rejects symlink destination"; then
  pass_case "archive rejects symlink destination before building"
fi

setup_case "archive-dangling-symlink-dest"
ln -s "$CASE_DIR/out/does-not-exist.zip" "$CASE_DIR/out/dangling.zip"
run_installer -- --build-only --archive "$CASE_DIR/out/dangling.zip"
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "archive rejects dangling symlink destination" "expected non-zero exit"
elif assert_log_empty "archive rejects dangling symlink destination"; then
  pass_case "archive rejects dangling symlink destination before building"
fi

# =============================================================================
# 3. Default install: running-app guard rejects before building
# =============================================================================
setup_case "running-app-guard"
run_installer --env STUB_PGREP_RUNNING=1 --
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "running-app guard" "expected non-zero exit when app is running"
elif assert_log_contains "running-app guard" "pgrep<SEP>-f<SEP>/Applications/Voice Agent.app/Contents/MacOS/" && \
     assert_log_not_contains_prefix "running-app guard" "pnpm<SEP>" && \
     assert_log_not_contains_prefix "running-app guard" "ditto<SEP>"; then
  pass_case "default install rejects running app before building"
fi

# =============================================================================
# 4. Zero-config default install: ad-hoc verify + staged /Applications install
# =============================================================================
setup_case "default-adhoc-install"
run_installer --
if [ "$LAST_RC" -ne 0 ]; then
  fail_case "default ad-hoc install" "exit $LAST_RC: $("$REAL_CAT" "$LAST_ERR")"
elif assert_log_contains "default ad-hoc install" "pgrep<SEP>-f<SEP>/Applications/Voice Agent.app/Contents/MacOS/" && \
     assert_log_contains "default ad-hoc install" "pnpm<SEP>install<SEP>--frozen-lockfile<SEP>--prefer-offline" && \
     assert_log_contains "default ad-hoc install" "pnpm<SEP>tauri<SEP>build<SEP>--bundles<SEP>app" && \
     assert_log_contains "default ad-hoc install" "codesign<SEP>--verify<SEP>--deep<SEP>--strict<SEP>apps/desktop/target/release/bundle/macos/Voice Agent.app" && \
     assert_log_contains "default ad-hoc install" "ditto<SEP>apps/desktop/target/release/bundle/macos/Voice Agent.app<SEP>/Applications/Voice Agent.app.new" && \
     assert_log_contains "default ad-hoc install" "mv<SEP>/Applications/Voice Agent.app.new<SEP>/Applications/Voice Agent.app" && \
     assert_log_not_contains_prefix "default ad-hoc install" "security<SEP>" && \
     assert_log_not_contains_prefix "default ad-hoc install" "codesign<SEP>--sign" && \
     assert_log_not_contains_prefix "default ad-hoc install" "xcrun<SEP>" && \
     assert_log_not_contains_prefix "default ad-hoc install" "spctl<SEP>" && \
     assert_log_not_contains_prefix "default ad-hoc install" "curl<SEP>" && \
     assert_log_not_contains_prefix "default ad-hoc install" "shasum<SEP>" && \
     assert_log_not_contains_prefix "default ad-hoc install" "tar<SEP>" && \
     assert_log_not_contains_prefix "default ad-hoc install" "plutil<SEP>" && \
     [ -d "$CASE_DIR/fake-apps/Voice Agent.app" ] && \
     [ ! -e "$CASE_DIR/fake-apps/Voice Agent.app/Contents/Frameworks/Sparkle.framework" ] && \
     [ ! -e "$CASE_DIR/fake-apps/Voice Agent.app/Contents/Resources/Sparkle-LICENSE.txt" ] && \
     assert_plist_entries "default ad-hoc install" "$CASE_DIR/fake-apps/Voice Agent.app/Contents/Info.plist" \
       "CFBundleIdentifier=com.jasonweddington.voice-agent" \
       "CFBundleShortVersionString=0.20.0" \
       "CFBundleVersion=0.20.0" \
       "!SUFeedURL" \
       "!SUPublicEDKey" \
       "!SUVerifyUpdateBeforeExtraction" \
       "!SURequireSignedFeed"; then
  pass_case "zero-config default install uses ad-hoc verify, leaves Info.plist unchanged, and skips Sparkle"
fi

# =============================================================================
# 5. --build-only: skips running-app guard and /Applications copy
# =============================================================================
setup_case "build-only-adhoc"
run_installer --env STUB_PGREP_RUNNING=1 -- --build-only
if [ "$LAST_RC" -ne 0 ]; then
  fail_case "build-only ad-hoc" "exit $LAST_RC: $("$REAL_CAT" "$LAST_ERR")"
elif assert_log_contains "build-only ad-hoc" "codesign<SEP>--verify<SEP>--deep<SEP>--strict<SEP>apps/desktop/target/release/bundle/macos/Voice Agent.app" && \
     assert_log_not_contains_prefix "build-only ad-hoc" "pgrep<SEP>" && \
     assert_log_not_contains_prefix "build-only ad-hoc" "/Applications/" && \
     assert_log_not_contains_prefix "build-only ad-hoc" "security<SEP>" && \
     assert_log_not_contains_prefix "build-only ad-hoc" "xcrun<SEP>"; then
  pass_case "--build-only skips pgrep and /Applications install"
fi

# =============================================================================
# 6. Local ad-hoc archive mode
# =============================================================================
setup_case "adhoc-archive"
run_installer -- --build-only --archive "$CASE_DIR/out/Voice Agent-adhoc.zip"
if [ "$LAST_RC" -ne 0 ]; then
  fail_case "ad-hoc archive" "exit $LAST_RC: $("$REAL_CAT" "$LAST_ERR")"
elif [ ! -f "$CASE_DIR/out/Voice Agent-adhoc.zip" ]; then
  fail_case "ad-hoc archive" "expected archive at $CASE_DIR/out/Voice Agent-adhoc.zip"
elif assert_log_not_contains_prefix "adhoc-archive" "security<SEP>" && \
     assert_log_not_contains_prefix "adhoc-archive" "xcrun<SEP>" && \
     assert_log_not_contains_prefix "adhoc-archive" "spctl<SEP>" && \
     assert_log_not_contains_prefix "adhoc-archive" "pgrep<SEP>" && \
     assert_no_scratch_left "adhoc-archive" "$CASE_DIR/out"; then
  # Verify two codesign --verify calls: built bundle and extracted archive bundle.
  verify_count=$(grep -Fc "codesign<SEP>--verify<SEP>--deep<SEP>--strict<SEP>" "$STUB_LOG" || true)
  if [ "$verify_count" -ne 2 ]; then
    fail_case "ad-hoc archive" "expected 2 codesign --verify calls, got $verify_count"
  else
    pass_case "local ad-hoc archive builds, verifies round-trip, publishes, and cleans up"
  fi
fi

# =============================================================================
# 7. Mode triggers and config preflight rejections (all before building)
# =============================================================================
check_preflight_reject() {
  local id=$1
  shift
  setup_case "preflight-$id"
  run_installer "$@"
  if [ "$LAST_RC" -eq 0 ]; then
    fail_case "preflight $id" "expected failure, got exit 0"
  elif assert_log_empty "preflight $id"; then
    pass_case "preflight rejects $id before building"
  fi
}

check_preflight_reject "notarize-without-identity" -- --build-only --notarize
check_preflight_reject "distribution-without-identity" --env VOICE_AGENT_SIGN_MODE=distribution -- --build-only
check_preflight_reject "empty-explicit-identity" --env VOICE_AGENT_SIGN_IDENTITY= -- --build-only
check_preflight_reject "empty-explicit-sign-env" --env VOICE_AGENT_SIGN_ENV= -- --build-only
check_preflight_reject "missing-explicit-sign-env" --env "VOICE_AGENT_SIGN_ENV=$CASE_DIR/missing.env" -- --build-only
check_preflight_reject "unsupported-mode" --env VOICE_AGENT_SIGN_MODE=custom -- --build-only
check_preflight_reject "adhoc-conflicts-notarize" --env VOICE_AGENT_SIGN_MODE=adhoc -- --build-only --notarize
check_preflight_reject "bad-team-id-short" \
  --env "VOICE_AGENT_SIGN_IDENTITY=Developer ID Application: Example Corp (ABCDE12345)" \
  --env VOICE_AGENT_SIGN_TEAM_ID=SHORT -- --build-only
check_preflight_reject "bad-team-id-punct" \
  --env "VOICE_AGENT_SIGN_IDENTITY=Developer ID Application: Example Corp (ABCDE12345)" \
  --env VOICE_AGENT_SIGN_TEAM_ID=ABCDE-1234 -- --build-only
check_preflight_reject "password-without-keychain" \
  --env "VOICE_AGENT_SIGN_IDENTITY=Developer ID Application: Example Corp (ABCDE12345)" \
  --env VOICE_AGENT_SIGN_KEYCHAIN_PASSWORD=synthetic-pass -- --build-only
check_preflight_reject "non-dev-id-identity" \
  --env "VOICE_AGENT_SIGN_IDENTITY=Developer ID Installer: Example Corp (ABCDE12345)" -- --build-only
check_preflight_reject "notarize-missing-profile" \
  --env "VOICE_AGENT_SIGN_IDENTITY=Developer ID Application: Example Corp (ABCDE12345)" -- --build-only --notarize

# Default ~/.config/voice-agent/signing.env present with missing identity fails closed.
setup_case "preflight-default-file-empty"
"$REAL_MKDIR" -p "$CASE_DIR/home/.config/voice-agent"
printf '# empty config file triggers distribution mode\n' > "$CASE_DIR/home/.config/voice-agent/signing.env"
run_installer -- --build-only
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "default signing.env present without identity" "expected failure"
elif assert_log_empty "default signing.env present without identity"; then
  pass_case "default signing.env present requires Developer ID signing"
fi

# Default ~/.config/voice-agent/signing.env present with VOICE_AGENT_SIGN_MODE=adhoc conflicts and fails closed.
setup_case "preflight-default-file-conflicts-adhoc"
"$REAL_MKDIR" -p "$CASE_DIR/home/.config/voice-agent"
printf 'VOICE_AGENT_SIGN_IDENTITY=Developer ID Application: Example Corp (ABCDE12345)\n' \
  > "$CASE_DIR/home/.config/voice-agent/signing.env"
run_installer --env VOICE_AGENT_SIGN_MODE=adhoc -- --build-only
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "adhoc conflicts with default signing.env" "expected failure"
elif assert_log_empty "adhoc conflicts with default signing.env"; then
  pass_case "VOICE_AGENT_SIGN_MODE=adhoc conflicts with default signing.env"
fi

# Non-leading tilde and ~user paths must remain literal (only leading ~/ expands).
setup_case "tilde-only-leading-expanded"
run_installer \
  --env "VOICE_AGENT_SIGN_IDENTITY=Developer ID Application: Example Corp (ABCDE12345)" \
  --env "VOICE_AGENT_SIGN_KEYCHAIN=/tmp/~/literal.keychain-db" \
  --env "VOICE_AGENT_NOTARY_KEYCHAIN=~other/notary.keychain-db" \
  --env "VOICE_AGENT_NOTARY_KEYCHAIN_PROFILE=test-profile" \
  -- --build-only --notarize
if [ "$LAST_RC" -ne 0 ]; then
  fail_case "non-leading tilde literal" "exit $LAST_RC: $("$REAL_CAT" "$LAST_ERR")"
elif assert_log_contains "non-leading tilde literal" "security<SEP>find-identity<SEP>-v<SEP>-p<SEP>codesigning<SEP>/tmp/~/literal.keychain-db" && \
     grep -Fq -- "--keychain<SEP>~other/notary.keychain-db<SEP>" "$STUB_LOG"; then
  pass_case "only leading ~/ expands on keychain paths"
fi

# Unreadable explicit signing env file (directory and chmod 000 file).
setup_case "preflight-unreadable-dir"
"$REAL_MKDIR" -p "$CASE_DIR/not-a-file"
run_installer --env "VOICE_AGENT_SIGN_ENV=$CASE_DIR/not-a-file" -- --build-only
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "unreadable directory VOICE_AGENT_SIGN_ENV" "expected failure"
elif assert_log_empty "unreadable directory VOICE_AGENT_SIGN_ENV"; then
  pass_case "explicit directory VOICE_AGENT_SIGN_ENV rejected before building"
fi

if [ "$(id -u)" -ne 0 ]; then
  setup_case "preflight-unreadable-chmod000"
  printf 'VOICE_AGENT_SIGN_MODE=distribution\n' > "$CASE_DIR/secret.env"
  "$REAL_CHMOD" 000 "$CASE_DIR/secret.env"
  run_installer --env "VOICE_AGENT_SIGN_ENV=$CASE_DIR/secret.env" -- --build-only
  "$REAL_CHMOD" 600 "$CASE_DIR/secret.env"
  if [ "$LAST_RC" -eq 0 ]; then
    fail_case "unreadable chmod 000 VOICE_AGENT_SIGN_ENV" "expected failure"
  elif assert_log_empty "unreadable chmod 000 VOICE_AGENT_SIGN_ENV"; then
    pass_case "explicit unreadable VOICE_AGENT_SIGN_ENV rejected before building"
  fi
fi

# Malformed assignments in default signing.env must fail without executing text.
setup_case "preflight-malformed-no-exec"
"$REAL_MKDIR" -p "$CASE_DIR/home/.config/voice-agent"
pwn_marker="$CASE_DIR/pwned-marker"
"$REAL_CAT" > "$CASE_DIR/home/.config/voice-agent/signing.env" <<EOF
# comment
\$(touch "$pwn_marker")
EOF
run_installer -- --build-only
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "malformed assignment without =" "expected failure"
elif [ -e "$pwn_marker" ]; then
  fail_case "malformed assignment without =" "configuration text was executed!"
elif assert_log_empty "malformed assignment without ="; then
  pass_case "malformed line rejected without executing configuration text"
fi

setup_case "preflight-malformed-key"
"$REAL_MKDIR" -p "$CASE_DIR/home/.config/voice-agent"
"$REAL_CAT" > "$CASE_DIR/home/.config/voice-agent/signing.env" <<EOF
export VOICE_AGENT_SIGN_IDENTITY=Developer ID Application: Example Corp (ABCDE12345)
EOF
run_installer -- --build-only
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "malformed export assignment" "expected failure"
elif assert_log_empty "malformed export assignment"; then
  pass_case "malformed export key rejected before building"
fi

# =============================================================================
# 8. Literal KEY=VALUE parsing, ~/ expansion, unknown keys, and env precedence
# =============================================================================
setup_case "literal-parsing-and-full-notarize-archive"
"$REAL_MKDIR" -p "$CASE_DIR/home/.config/voice-agent"
pwn_val="$CASE_DIR/pwned-value"
literal_id="Developer ID Application: Acme (R&D) = Labs (ABCDE12345)"
literal_pw="synth-pw=with=eq (1) \$(touch $pwn_val)"
literal_profile="notary=profile (1)"
"$REAL_CAT" > "$CASE_DIR/home/.config/voice-agent/signing.env" <<EOF
# Comment line with leading/trailing space
   # Indented comment

UNKNOWN_WELL_FORMED_KEY=ignored=value (x)
VOICE_AGENT_SIGN_ENV=/should/be/ignored/by/file
VOICE_AGENT_SIGN_MODE=distribution
VOICE_AGENT_SIGN_IDENTITY=$literal_id
VOICE_AGENT_SIGN_TEAM_ID=ABCDE12345
VOICE_AGENT_SIGN_KEYCHAIN=~/Library/Keychains/sign.keychain-db
VOICE_AGENT_SIGN_KEYCHAIN_PASSWORD=$literal_pw
VOICE_AGENT_NOTARY_KEYCHAIN=~/Library/Keychains/notary.keychain-db
VOICE_AGENT_NOTARY_KEYCHAIN_PROFILE=$literal_profile
EOF

archive_out="$CASE_DIR/out/Voice Agent-dist.zip"
run_installer \
  --env "STUB_IDENTITY_NAME=$literal_id" \
  --env "STUB_CODESIGN_AUTHORITY=$literal_id" \
  --env "STUB_CODESIGN_TEAM_ID=ABCDE12345" \
  -- --build-only --notarize --archive "$archive_out"

if [ "$LAST_RC" -ne 0 ]; then
  fail_case "full literal notarize-to-archive" "exit $LAST_RC: $("$REAL_CAT" "$LAST_ERR")"
elif [ -e "$pwn_val" ]; then
  fail_case "full literal notarize-to-archive" "value text was executed!"
elif [ ! -f "$archive_out" ]; then
  fail_case "full literal notarize-to-archive" "expected published archive at $archive_out"
else
  # Verify exact sequence and argument vectors using Node.
  if ! "$REAL_NODE" -e '
    const fs = require("fs");
    const lines = fs.readFileSync(process.argv[1], "utf8").trim().split("\n");
    const home = process.argv[2];
    const id = process.argv[3];
    const pw = process.argv[4];
    const profile = process.argv[5];
    const signKc = `${home}/Library/Keychains/sign.keychain-db`;
    const notaryKc = `${home}/Library/Keychains/notary.keychain-db`;
    const app = "apps/desktop/target/release/bundle/macos/Voice Agent.app";
    const ent = "apps/desktop/src-tauri/Entitlements.plist";
    const fp = "0123456789ABCDEF0123456789ABCDEF01234567";

    const expected = [
      ["pnpm", "install", "--frozen-lockfile", "--prefer-offline"],
      ["pnpm", "tauri", "build", "--bundles", "app"],
      ["security", "unlock-keychain", "-p", pw, signKc],
      ["security", "find-identity", "-v", "-p", "codesigning", signKc],
      ["codesign", "--sign", fp, "--force", "--options", "runtime", "--timestamp", "--entitlements", ent, "--keychain", signKc, app],
      ["codesign", "--verify", "--deep", "--strict", "--verbose=4", app],
      ["codesign", "--display", "--verbose=4", app],
      ["ditto", "-c", "-k", "--keepParent", app, /^.*\/voice-agent-notary\.[^/]+\/Voice Agent\.zip$/],
      ["xcrun", "notarytool", "submit", /^.*\/voice-agent-notary\.[^/]+\/Voice Agent\.zip$/, "--keychain-profile", profile, "--keychain", notaryKc, "--wait", "--output-format", "json"],
      ["xcrun", "stapler", "staple", app],
      ["xcrun", "stapler", "validate", app],
      ["spctl", "--assess", "-vvv", "--type", "execute", app],
      ["ditto", "-c", "-k", "--keepParent", app, /^.*\/\.voice-agent-archive\.[^/]+\/Voice Agent-dist\.zip$/],
      ["ditto", "-x", "-k", /^.*\/\.voice-agent-archive\.[^/]+\/Voice Agent-dist\.zip$/, /^.*\/voice-agent-extract\.[^/]+$/],
      ["codesign", "--verify", "--deep", "--strict", /^.*\/voice-agent-extract\.[^/]+\/Voice Agent\.app$/],
      ["xcrun", "stapler", "validate", /^.*\/voice-agent-extract\.[^/]+\/Voice Agent\.app$/],
    ];

    if (lines.length !== expected.length) {
      console.error(`expected ${expected.length} calls, got ${lines.length}:\n${lines.join("\n")}`);
      process.exit(1);
    }
    for (let i = 0; i < expected.length; i++) {
      const actual = lines[i].split("<SEP>");
      const exp = expected[i];
      if (actual.length !== exp.length) {
        console.error(`call ${i}: expected ${exp.length} args, got ${actual.length}: ${JSON.stringify(actual)}`);
        process.exit(1);
      }
      for (let j = 0; j < exp.length; j++) {
        if (exp[j] instanceof RegExp) {
          if (!exp[j].test(actual[j])) {
            console.error(`call ${i} arg ${j}: ${JSON.stringify(actual[j])} did not match ${exp[j]}`);
            process.exit(1);
          }
        } else if (actual[j] !== exp[j]) {
          console.error(`call ${i} arg ${j}: expected ${JSON.stringify(exp[j])}, got ${JSON.stringify(actual[j])}`);
          process.exit(1);
        }
      }
    }
    // Confirm the notary submission zip and final archive zip were distinct paths.
    const notaryZip = lines[7].split("<SEP>")[5];
    const archiveZip = lines[12].split("<SEP>")[5];
    if (notaryZip === archiveZip) {
      console.error("expected independent notarization and archive zip paths");
      process.exit(1);
    }
  ' "$STUB_LOG" "$CASE_DIR/home" "$literal_id" "$literal_pw" "$literal_profile"; then
    fail_case "full literal notarize-to-archive" "argument vector or ordering mismatch"
  elif assert_no_scratch_left "full literal notarize-to-archive" "$CASE_DIR/out"; then
    pass_case "literal parsing, ~/ expansion, exact argv ordering, and full notarize-to-archive flow"
  fi
fi

# Process env takes precedence even when explicitly empty.
setup_case "env-precedence-empty-identity"
"$REAL_CAT" > "$CASE_DIR/custom.env" <<'EOF'
VOICE_AGENT_SIGN_IDENTITY=Developer ID Application: Example Corp (ABCDE12345)
VOICE_AGENT_SIGN_TEAM_ID=ABCDE12345
EOF
run_installer \
  --env "VOICE_AGENT_SIGN_ENV=$CASE_DIR/custom.env" \
  --env "VOICE_AGENT_SIGN_IDENTITY=" \
  -- --build-only
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "empty process env overrides file identity" "expected failure"
elif assert_log_empty "empty process env overrides file identity"; then
  pass_case "explicitly empty process env VOICE_AGENT_SIGN_IDENTITY overrides signing file"
fi

setup_case "env-precedence-empty-optional-overrides"
"$REAL_CAT" > "$CASE_DIR/custom.env" <<'EOF'
VOICE_AGENT_SIGN_IDENTITY=Developer ID Application: Example Corp (ABCDE12345)
VOICE_AGENT_SIGN_TEAM_ID=ABCDE12345
VOICE_AGENT_SIGN_KEYCHAIN=~/Library/Keychains/sign.keychain-db
VOICE_AGENT_SIGN_KEYCHAIN_PASSWORD=file-pass
VOICE_AGENT_NOTARY_KEYCHAIN=~/Library/Keychains/notary.keychain-db
VOICE_AGENT_NOTARY_KEYCHAIN_PROFILE=file-profile
EOF
run_installer \
  --env "VOICE_AGENT_SIGN_ENV=$CASE_DIR/custom.env" \
  --env "VOICE_AGENT_SIGN_KEYCHAIN=" \
  --env "VOICE_AGENT_SIGN_KEYCHAIN_PASSWORD=" \
  --env "VOICE_AGENT_NOTARY_KEYCHAIN=" \
  --env "VOICE_AGENT_SIGN_TEAM_ID=" \
  --env "STUB_CODESIGN_TEAM_ID=ZZZZZ99999" \
  -- --build-only --notarize
if [ "$LAST_RC" -ne 0 ]; then
  fail_case "empty optional env overrides" "exit $LAST_RC: $("$REAL_CAT" "$LAST_ERR")"
elif assert_log_not_contains_prefix "empty optional env overrides" "security<SEP>unlock-keychain" && \
     assert_log_contains "empty optional env overrides" "security<SEP>find-identity<SEP>-v<SEP>-p<SEP>codesigning" && \
     assert_log_not_contains_prefix "empty optional env overrides" "--keychain<SEP>" && \
     assert_no_scratch_left "empty optional env overrides"; then
  pass_case "explicitly empty process env overrides optional keychains, password, and Team ID"
fi

# =============================================================================
# 9. Unlock failure with password echoed by stub and Bash xtrace enabled
# =============================================================================
setup_case "unlock-fail-xtrace-no-leak"
secret_pw="synthetic-unlock-pass=99 (must-not-appear)"
run_installer \
  --xtrace \
  --env "VOICE_AGENT_SIGN_IDENTITY=Developer ID Application: Example Corp (ABCDE12345)" \
  --env "VOICE_AGENT_SIGN_KEYCHAIN=$CASE_DIR/fake.keychain-db" \
  --env "VOICE_AGENT_SIGN_KEYCHAIN_PASSWORD=$secret_pw" \
  --env "STUB_SECURITY_UNLOCK_FAIL=1" \
  --env "STUB_SECURITY_UNLOCK_ECHO_PW=1" \
  -- --build-only
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "unlock failure xtrace no-leak" "expected non-zero exit"
elif grep -Fq -- "$secret_pw" "$LAST_OUT" "$LAST_ERR"; then
  fail_case "unlock failure xtrace no-leak" "password was disclosed in stdout or stderr!"
elif assert_log_not_contains_prefix "unlock failure xtrace no-leak" "codesign<SEP>--sign"; then
  pass_case "unlock failure under bash -x never discloses password"
fi

setup_case "unlock-fail-xtrace-file-no-leak"
secret_file_pw="synthetic-file-pw=77 (keep-private)"
"$REAL_CAT" > "$CASE_DIR/unlock-fail.env" <<EOF
VOICE_AGENT_SIGN_IDENTITY=Developer ID Application: Example Corp (ABCDE12345)
VOICE_AGENT_SIGN_KEYCHAIN=$CASE_DIR/fake.keychain-db
VOICE_AGENT_SIGN_KEYCHAIN_PASSWORD=$secret_file_pw
EOF
run_installer \
  --xtrace \
  --env "VOICE_AGENT_SIGN_ENV=$CASE_DIR/unlock-fail.env" \
  --env "STUB_SECURITY_UNLOCK_FAIL=1" \
  --env "STUB_SECURITY_UNLOCK_ECHO_PW=1" \
  -- --build-only
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "unlock failure from file under xtrace" "expected non-zero exit"
elif grep -Fq -- "$secret_file_pw" "$LAST_OUT" "$LAST_ERR"; then
  fail_case "unlock failure from file under xtrace" "file password was disclosed in stdout or stderr!"
elif assert_log_not_contains_prefix "unlock failure from file under xtrace" "codesign<SEP>--sign"; then
  pass_case "unlock failure from signing file under bash -x never discloses password"
fi

# =============================================================================
# 10. Exact identity resolution rejections
# =============================================================================
check_identity_reject() {
  local id=$1
  local find_text=$2
  local want_id=${3:-Developer ID Application: Example Corp (ABCDE12345)}
  setup_case "identity-$id"
  printf '%s\n' "$find_text" > "$CASE_DIR/find.out"
  run_installer \
    --env "VOICE_AGENT_SIGN_IDENTITY=$want_id" \
    --env "STUB_SECURITY_FIND_OUT_FILE=$CASE_DIR/find.out" \
    -- --build-only
  if [ "$LAST_RC" -eq 0 ]; then
    fail_case "identity $id" "expected failure"
  elif assert_log_not_contains_prefix "identity $id" "codesign<SEP>--sign"; then
    pass_case "identity check rejects $id"
  fi
}

check_identity_reject "missing" "     0 valid identities found"
check_identity_reject "substring-only" \
  '  1) 0123456789ABCDEF0123456789ABCDEF01234567 "Developer ID Application: Example Corp (ABCDE12345) Extra"'
check_identity_reject "regex-dot-literal" \
  '  1) 0123456789ABCDEF0123456789ABCDEF01234567 "Developer ID Application: Example IncX (ABCDE12345)"' \
  "Developer ID Application: Example Inc. (ABCDE12345)"
check_identity_reject "ambiguous-duplicate" \
  '  1) 0123456789ABCDEF0123456789ABCDEF01234567 "Developer ID Application: Example Corp (ABCDE12345)"
  2) FEDCBA9876543210FEDCBA9876543210FEDCBA98 "Developer ID Application: Example Corp (ABCDE12345)"'
check_identity_reject "expired-status-suffix" \
  '  1) 0123456789ABCDEF0123456789ABCDEF01234567 "Developer ID Application: Example Corp (ABCDE12345)" (CSSMERR_TP_CERT_EXPIRED)'

# =============================================================================
# 11. Wrong signature verification and display metadata rejections
# =============================================================================
setup_case "codesign-verify-fail"
run_installer \
  --env "VOICE_AGENT_SIGN_IDENTITY=Developer ID Application: Example Corp (ABCDE12345)" \
  --env "VOICE_AGENT_NOTARY_KEYCHAIN_PROFILE=test-profile" \
  --env "STUB_CODESIGN_VERIFY_EXIT=1" \
  -- --build-only --notarize
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "codesign verify fail" "expected failure"
elif assert_log_not_contains_prefix "codesign verify fail" "xcrun<SEP>"; then
  pass_case "codesign --verify failure blocks downstream notarization"
fi

check_display_reject() {
  local id=$1
  local display_text=$2
  setup_case "display-$id"
  printf '%s\n' "$display_text" > "$CASE_DIR/display.out"
  run_installer \
    --env "VOICE_AGENT_SIGN_IDENTITY=Developer ID Application: Example Corp (ABCDE12345)" \
    --env "VOICE_AGENT_SIGN_TEAM_ID=ABCDE12345" \
    --env "VOICE_AGENT_NOTARY_KEYCHAIN_PROFILE=test-profile" \
    --env "STUB_CODESIGN_DISPLAY_FILE=$CASE_DIR/display.out" \
    -- --build-only --notarize
  if [ "$LAST_RC" -eq 0 ]; then
    fail_case "display metadata $id" "expected failure"
  elif assert_log_not_contains_prefix "display metadata $id" "xcrun<SEP>"; then
    pass_case "codesign --display rejects $id"
  fi
}

check_display_reject "wrong-first-authority" \
'CodeDirectory v=20500 size=1000 flags=0x10000(runtime) hashes=10+2 location=embedded
Authority=Developer ID Application: Other Corp (ABCDE12345)
Authority=Developer ID Application: Example Corp (ABCDE12345)
Timestamp=Dec 13, 2026 at 12:00:00 PM
TeamIdentifier=ABCDE12345'

check_display_reject "missing-runtime-bit" \
'CodeDirectory v=20500 size=1000 flags=0x2(adhoc) hashes=10+2 location=embedded
Authority=Developer ID Application: Example Corp (ABCDE12345)
Timestamp=Dec 13, 2026 at 12:00:00 PM
TeamIdentifier=ABCDE12345'

check_display_reject "wrong-bit-0x100000" \
'CodeDirectory v=20500 size=1000 flags=0x100000 hashes=10+2 location=embedded
Authority=Developer ID Application: Example Corp (ABCDE12345)
Timestamp=Dec 13, 2026 at 12:00:00 PM
TeamIdentifier=ABCDE12345'

check_display_reject "missing-secure-timestamp" \
'CodeDirectory v=20500 size=1000 flags=0x10000(runtime) hashes=10+2 location=embedded
Authority=Developer ID Application: Example Corp (ABCDE12345)
Signed Time=Dec 13, 2026 at 12:00:00 PM
TeamIdentifier=ABCDE12345'

check_display_reject "timestamp-none" \
'CodeDirectory v=20500 size=1000 flags=0x10000(runtime) hashes=10+2 location=embedded
Authority=Developer ID Application: Example Corp (ABCDE12345)
Timestamp=none
TeamIdentifier=ABCDE12345'

check_display_reject "team-id-not-set" \
'CodeDirectory v=20500 size=1000 flags=0x10000(runtime) hashes=10+2 location=embedded
Authority=Developer ID Application: Example Corp (ABCDE12345)
Timestamp=Dec 13, 2026 at 12:00:00 PM
TeamIdentifier=not set'

check_display_reject "team-id-mismatch" \
'CodeDirectory v=20500 size=1000 flags=0x10000(runtime) hashes=10+2 location=embedded
Authority=Developer ID Application: Example Corp (ABCDE12345)
Timestamp=Dec 13, 2026 at 12:00:00 PM
TeamIdentifier=OTHER99999'

# Combined runtime bit 0x10200(runtime,kill) must be accepted.
setup_case "display-combined-runtime-bit"
run_installer \
  --env "VOICE_AGENT_SIGN_IDENTITY=Developer ID Application: Example Corp (ABCDE12345)" \
  --env "STUB_CODESIGN_FLAGS=0x10200(runtime,kill)" \
  -- --build-only
if [ "$LAST_RC" -ne 0 ]; then
  fail_case "display combined runtime bit" "expected success, got $LAST_RC: $("$REAL_CAT" "$LAST_ERR")"
else
  pass_case "codesign --display accepts combined runtime flag 0x10200"
fi

# =============================================================================
# 12. Notarization JSON, exit code, and stapling sequence failure handling
# =============================================================================
check_notary_reject() {
  local id=$1
  local exit_code=$2
  local json_body=$3
  setup_case "notary-$id"
  printf '%s' "$json_body" > "$CASE_DIR/notary.json"
  run_installer \
    --env "VOICE_AGENT_SIGN_IDENTITY=Developer ID Application: Example Corp (ABCDE12345)" \
    --env "VOICE_AGENT_NOTARY_KEYCHAIN_PROFILE=test-profile" \
    --env "STUB_NOTARY_EXIT=$exit_code" \
    --env "STUB_NOTARY_JSON_FILE=$CASE_DIR/notary.json" \
    -- --build-only --notarize --archive "$CASE_DIR/out/should-not-exist.zip"
  if [ "$LAST_RC" -eq 0 ]; then
    fail_case "notary $id" "expected failure"
  elif assert_log_not_contains_prefix "notary $id" "xcrun<SEP>stapler" && \
       assert_log_not_contains_prefix "notary $id" "spctl<SEP>" && \
       [ ! -e "$CASE_DIR/out/should-not-exist.zip" ] && \
       assert_no_scratch_left "notary $id" "$CASE_DIR/out"; then
    pass_case "notarytool rejects $id with no downstream work and cleans scratch"
  fi
}

check_notary_reject "nonzero-exit-with-accepted-json" 1 '{"status":"Accepted"}'
check_notary_reject "malformed-json" 0 '{not valid json'
check_notary_reject "status-invalid" 0 '{"id":"sub-1","status":"Invalid"}'
check_notary_reject "status-in-progress" 0 '{"id":"sub-1","status":"In Progress"}'
check_notary_reject "status-lowercase" 0 '{"id":"sub-1","status":"accepted"}'
check_notary_reject "status-in-message-only" 0 '{"message":"\"status\":\"Accepted\"","status":"Invalid"}'
check_notary_reject "nested-status-only" 0 '{"result":{"status":"Accepted"}}'
check_notary_reject "non-string-status" 0 '{"status":["Accepted"]}'

# Stapling sequence stops on stapler staple failure before validate or spctl.
setup_case "staple-fail"
run_installer \
  --env "VOICE_AGENT_SIGN_IDENTITY=Developer ID Application: Example Corp (ABCDE12345)" \
  --env "VOICE_AGENT_NOTARY_KEYCHAIN_PROFILE=test-profile" \
  --env "STUB_STAPLER_STAPLE_EXIT=1" \
  -- --build-only --notarize
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "stapler staple fail" "expected failure"
elif assert_log_not_contains_prefix "stapler staple fail" "xcrun<SEP>stapler<SEP>validate" && \
     assert_log_not_contains_prefix "stapler staple fail" "spctl<SEP>"; then
  pass_case "stapler staple failure stops before validate and spctl"
fi

# Stapling sequence stops on stapler validate failure before spctl.
setup_case "stapler-validate-fail"
run_installer \
  --env "VOICE_AGENT_SIGN_IDENTITY=Developer ID Application: Example Corp (ABCDE12345)" \
  --env "VOICE_AGENT_NOTARY_KEYCHAIN_PROFILE=test-profile" \
  --env "STUB_STAPLER_VALIDATE_EXIT=1" \
  -- --build-only --notarize
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "stapler validate fail" "expected failure"
elif assert_log_not_contains_prefix "stapler validate fail" "spctl<SEP>"; then
  pass_case "stapler validate failure stops before spctl"
fi

# spctl failure blocks archive publication.
setup_case "spctl-fail"
run_installer \
  --env "VOICE_AGENT_SIGN_IDENTITY=Developer ID Application: Example Corp (ABCDE12345)" \
  --env "VOICE_AGENT_NOTARY_KEYCHAIN_PROFILE=test-profile" \
  --env "STUB_SPCTL_EXIT=1" \
  -- --build-only --notarize --archive "$CASE_DIR/out/blocked.zip"
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "spctl fail" "expected failure"
elif [ -e "$CASE_DIR/out/blocked.zip" ]; then
  fail_case "spctl fail" "archive should not have been published"
elif assert_no_scratch_left "spctl fail" "$CASE_DIR/out"; then
  pass_case "spctl failure stops before archiving"
fi

# =============================================================================
# 13. Archive round-trip validation failure preserves prior ZIP & cleans scratch
# =============================================================================
setup_case "archive-roundtrip-codesign-fail"
prior_zip="$CASE_DIR/out/Voice Agent.zip"
printf 'prior-good-release\n' > "$prior_zip"
run_installer \
  --env "VOICE_AGENT_SIGN_IDENTITY=Developer ID Application: Example Corp (ABCDE12345)" \
  --env "STUB_CODESIGN_VERIFY_EXTRACTED_EXIT=1" \
  -- --build-only --archive "$prior_zip"
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "archive round-trip codesign fail" "expected failure"
elif [ "$("$REAL_CAT" "$prior_zip")" != "prior-good-release" ]; then
  fail_case "archive round-trip codesign fail" "prior destination ZIP was overwritten!"
elif assert_no_scratch_left "archive round-trip codesign fail" "$CASE_DIR/out"; then
  pass_case "archive round-trip codesign failure preserves prior ZIP and cleans scratch"
fi

setup_case "archive-roundtrip-stapler-fail"
prior_zip="$CASE_DIR/out/Voice Agent-notarized.zip"
printf 'prior-notarized-release\n' > "$prior_zip"
run_installer \
  --env "VOICE_AGENT_SIGN_IDENTITY=Developer ID Application: Example Corp (ABCDE12345)" \
  --env "VOICE_AGENT_NOTARY_KEYCHAIN_PROFILE=test-profile" \
  --env "STUB_STAPLER_VALIDATE_EXTRACTED_EXIT=1" \
  -- --build-only --notarize --archive "$prior_zip"
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "archive round-trip stapler fail" "expected failure"
elif [ "$("$REAL_CAT" "$prior_zip")" != "prior-notarized-release" ]; then
  fail_case "archive round-trip stapler fail" "prior destination ZIP was overwritten!"
elif assert_no_scratch_left "archive round-trip stapler fail" "$CASE_DIR/out"; then
  pass_case "archive round-trip stapler failure preserves prior ZIP and cleans scratch"
fi

setup_case "archive-roundtrip-missing-app"
prior_zip="$CASE_DIR/out/Voice Agent-empty.zip"
printf 'prior-empty-test\n' > "$prior_zip"
run_installer \
  --env "STUB_DITTO_EXTRACT_EMPTY=1" \
  -- --build-only --archive "$prior_zip"
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "archive round-trip missing app" "expected failure"
elif [ "$("$REAL_CAT" "$prior_zip")" != "prior-empty-test" ]; then
  fail_case "archive round-trip missing app" "prior destination ZIP was overwritten!"
elif assert_no_scratch_left "archive round-trip missing app" "$CASE_DIR/out"; then
  pass_case "archive round-trip missing app preserves prior ZIP and cleans scratch"
fi

# =============================================================================
# 14. Pinned Sparkle 2.10.1 asset & SHA-256 invariant (no production override)
# =============================================================================
setup_case "sparkle-pinned-constants"
if grep -Fq '_VOICE_AGENT_SPARKLE_VERSION="2.10.1"' "$repo_root/scripts/sparkle.sh" && \
   grep -Fq '_VOICE_AGENT_SPARKLE_ASSET="Sparkle-2.10.1.tar.xz"' "$repo_root/scripts/sparkle.sh" && \
   grep -Fq '_VOICE_AGENT_SPARKLE_URL="https://github.com/sparkle-project/Sparkle/releases/download/2.10.1/Sparkle-2.10.1.tar.xz"' "$repo_root/scripts/sparkle.sh" && \
   grep -Fq '_VOICE_AGENT_SPARKLE_SHA256="1a856d2a9edb8e628de88121d7be04cf0e2167f8641650b78fca00b14244cf27"' "$repo_root/scripts/sparkle.sh"; then
  pass_case "scripts/sparkle.sh pins official Sparkle 2.10.1 asset and SHA-256"
else
  fail_case "sparkle pinned constants" "expected exact Sparkle-2.10.1.tar.xz URL and SHA-256 in scripts/sparkle.sh"
fi

# =============================================================================
# 15. Updater preflight rejects incomplete, empty, malformed, and ad-hoc inputs
# =============================================================================
check_updater_preflight_reject() {
  local id=$1
  shift
  setup_case "updater-preflight-$id"
  run_installer "$@"
  if [ "$LAST_RC" -eq 0 ]; then
    fail_case "updater preflight $id" "expected failure, got exit 0"
  elif assert_log_empty "updater preflight $id"; then
    pass_case "updater preflight rejects $id before building"
  fi
}

# Incomplete metadata
check_updater_preflight_reject "missing-build-number" \
  --env "VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID" \
  --env "VOICE_AGENT_UPDATE_FEED_URL=$SYNTH_FEED_URL" \
  --env "VOICE_AGENT_UPDATE_PUBLIC_ED_KEY=$SYNTH_ED_KEY" -- --build-only
check_updater_preflight_reject "missing-feed-url" \
  --env "VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID" \
  --env "VOICE_AGENT_UPDATE_BUILD_NUMBER=42" \
  --env "VOICE_AGENT_UPDATE_PUBLIC_ED_KEY=$SYNTH_ED_KEY" -- --build-only
check_updater_preflight_reject "missing-public-key" \
  --env "VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID" \
  --env "VOICE_AGENT_UPDATE_BUILD_NUMBER=42" \
  --env "VOICE_AGENT_UPDATE_FEED_URL=$SYNTH_FEED_URL" -- --build-only

# Explicitly empty inputs
check_updater_preflight_reject "empty-build-number" \
  --env "VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID" \
  --env "VOICE_AGENT_UPDATE_BUILD_NUMBER=" \
  --env "VOICE_AGENT_UPDATE_FEED_URL=$SYNTH_FEED_URL" \
  --env "VOICE_AGENT_UPDATE_PUBLIC_ED_KEY=$SYNTH_ED_KEY" -- --build-only
check_updater_preflight_reject "empty-feed-url" \
  --env "VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID" \
  --env "VOICE_AGENT_UPDATE_BUILD_NUMBER=42" \
  --env "VOICE_AGENT_UPDATE_FEED_URL=" \
  --env "VOICE_AGENT_UPDATE_PUBLIC_ED_KEY=$SYNTH_ED_KEY" -- --build-only
check_updater_preflight_reject "empty-public-key" \
  --env "VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID" \
  --env "VOICE_AGENT_UPDATE_BUILD_NUMBER=42" \
  --env "VOICE_AGENT_UPDATE_FEED_URL=$SYNTH_FEED_URL" \
  --env "VOICE_AGENT_UPDATE_PUBLIC_ED_KEY=" -- --build-only
check_updater_preflight_reject "empty-sparkle-archive" \
  --env "VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID" \
  --env "VOICE_AGENT_UPDATE_BUILD_NUMBER=42" \
  --env "VOICE_AGENT_UPDATE_FEED_URL=$SYNTH_FEED_URL" \
  --env "VOICE_AGENT_UPDATE_PUBLIC_ED_KEY=$SYNTH_ED_KEY" \
  --env "VOICE_AGENT_SPARKLE_ARCHIVE=" -- --build-only
check_updater_preflight_reject "empty-feed-url-only" \
  --env "VOICE_AGENT_UPDATE_FEED_URL=" -- --build-only

# Malformed inputs
check_updater_preflight_reject "bad-build-zero" \
  --env "VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID" \
  --env "VOICE_AGENT_UPDATE_BUILD_NUMBER=0" \
  --env "VOICE_AGENT_UPDATE_FEED_URL=$SYNTH_FEED_URL" \
  --env "VOICE_AGENT_UPDATE_PUBLIC_ED_KEY=$SYNTH_ED_KEY" -- --build-only
check_updater_preflight_reject "bad-build-leading-zero" \
  --env "VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID" \
  --env "VOICE_AGENT_UPDATE_BUILD_NUMBER=042" \
  --env "VOICE_AGENT_UPDATE_FEED_URL=$SYNTH_FEED_URL" \
  --env "VOICE_AGENT_UPDATE_PUBLIC_ED_KEY=$SYNTH_ED_KEY" -- --build-only
check_updater_preflight_reject "bad-build-semver" \
  --env "VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID" \
  --env "VOICE_AGENT_UPDATE_BUILD_NUMBER=1.2.3" \
  --env "VOICE_AGENT_UPDATE_FEED_URL=$SYNTH_FEED_URL" \
  --env "VOICE_AGENT_UPDATE_PUBLIC_ED_KEY=$SYNTH_ED_KEY" -- --build-only
check_updater_preflight_reject "bad-feed-http" \
  --env "VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID" \
  --env "VOICE_AGENT_UPDATE_BUILD_NUMBER=42" \
  --env "VOICE_AGENT_UPDATE_FEED_URL=http://updates.example.test/stable/appcast.xml" \
  --env "VOICE_AGENT_UPDATE_PUBLIC_ED_KEY=$SYNTH_ED_KEY" -- --build-only
check_updater_preflight_reject "bad-feed-file-scheme" \
  --env "VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID" \
  --env "VOICE_AGENT_UPDATE_BUILD_NUMBER=42" \
  --env "VOICE_AGENT_UPDATE_FEED_URL=file:///tmp/appcast.xml" \
  --env "VOICE_AGENT_UPDATE_PUBLIC_ED_KEY=$SYNTH_ED_KEY" -- --build-only
check_updater_preflight_reject "bad-feed-empty-host" \
  --env "VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID" \
  --env "VOICE_AGENT_UPDATE_BUILD_NUMBER=42" \
  --env "VOICE_AGENT_UPDATE_FEED_URL=https:///stable/appcast.xml" \
  --env "VOICE_AGENT_UPDATE_PUBLIC_ED_KEY=$SYNTH_ED_KEY" -- --build-only
check_updater_preflight_reject "bad-feed-credentials" \
  --env "VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID" \
  --env "VOICE_AGENT_UPDATE_BUILD_NUMBER=42" \
  --env "VOICE_AGENT_UPDATE_FEED_URL=https://user:pass@updates.example.test/stable/appcast.xml" \
  --env "VOICE_AGENT_UPDATE_PUBLIC_ED_KEY=$SYNTH_ED_KEY" -- --build-only
check_updater_preflight_reject "bad-feed-whitespace" \
  --env "VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID" \
  --env "VOICE_AGENT_UPDATE_BUILD_NUMBER=42" \
  --env "VOICE_AGENT_UPDATE_FEED_URL=https://updates.example.test/stable/appcast.xml trailing" \
  --env "VOICE_AGENT_UPDATE_PUBLIC_ED_KEY=$SYNTH_ED_KEY" -- --build-only
check_updater_preflight_reject "bad-key-not-base64" \
  --env "VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID" \
  --env "VOICE_AGENT_UPDATE_BUILD_NUMBER=42" \
  --env "VOICE_AGENT_UPDATE_FEED_URL=$SYNTH_FEED_URL" \
  --env "VOICE_AGENT_UPDATE_PUBLIC_ED_KEY=not-a-valid-ed25519-key" -- --build-only
check_updater_preflight_reject "bad-key-noncanonical-pad" \
  --env "VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID" \
  --env "VOICE_AGENT_UPDATE_BUILD_NUMBER=42" \
  --env "VOICE_AGENT_UPDATE_FEED_URL=$SYNTH_FEED_URL" \
  --env "VOICE_AGENT_UPDATE_PUBLIC_ED_KEY=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAB=" -- --build-only

# Ad-hoc conflicts and missing Developer ID identity
check_updater_preflight_reject "adhoc-without-identity" \
  --env "VOICE_AGENT_UPDATE_BUILD_NUMBER=42" \
  --env "VOICE_AGENT_UPDATE_FEED_URL=$SYNTH_FEED_URL" \
  --env "VOICE_AGENT_UPDATE_PUBLIC_ED_KEY=$SYNTH_ED_KEY" -- --build-only
check_updater_preflight_reject "adhoc-explicit-mode" \
  --env "VOICE_AGENT_SIGN_MODE=adhoc" \
  --env "VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID" \
  --env "VOICE_AGENT_UPDATE_BUILD_NUMBER=42" \
  --env "VOICE_AGENT_UPDATE_FEED_URL=$SYNTH_FEED_URL" \
  --env "VOICE_AGENT_UPDATE_PUBLIC_ED_KEY=$SYNTH_ED_KEY" -- --build-only

# Local archive path validation before building
setup_case "updater-preflight-archive-only"
build_sparkle_fixture "$CASE_DIR/Sparkle-2.10.1.tar.xz"
run_installer \
  --env "VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID" \
  --env "VOICE_AGENT_SPARKLE_ARCHIVE=$CASE_DIR/Sparkle-2.10.1.tar.xz" -- --build-only
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "updater preflight archive-only" "expected failure when only VOICE_AGENT_SPARKLE_ARCHIVE is set"
elif assert_log_empty "updater preflight archive-only"; then
  pass_case "updater preflight rejects VOICE_AGENT_SPARKLE_ARCHIVE without updater metadata"
fi

setup_case "updater-preflight-archive-missing"
run_installer \
  --env "VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID" \
  --env "VOICE_AGENT_UPDATE_BUILD_NUMBER=42" \
  --env "VOICE_AGENT_UPDATE_FEED_URL=$SYNTH_FEED_URL" \
  --env "VOICE_AGENT_UPDATE_PUBLIC_ED_KEY=$SYNTH_ED_KEY" \
  --env "VOICE_AGENT_SPARKLE_ARCHIVE=$CASE_DIR/does-not-exist.tar.xz" -- --build-only
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "updater preflight missing archive" "expected failure"
elif assert_log_empty "updater preflight missing archive"; then
  pass_case "updater preflight rejects nonexistent VOICE_AGENT_SPARKLE_ARCHIVE before building"
fi

setup_case "updater-preflight-archive-dir"
"$REAL_MKDIR" -p "$CASE_DIR/archive-dir"
run_installer \
  --env "VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID" \
  --env "VOICE_AGENT_UPDATE_BUILD_NUMBER=42" \
  --env "VOICE_AGENT_UPDATE_FEED_URL=$SYNTH_FEED_URL" \
  --env "VOICE_AGENT_UPDATE_PUBLIC_ED_KEY=$SYNTH_ED_KEY" \
  --env "VOICE_AGENT_SPARKLE_ARCHIVE=$CASE_DIR/archive-dir" -- --build-only
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "updater preflight dir archive" "expected failure"
elif assert_log_empty "updater preflight dir archive"; then
  pass_case "updater preflight rejects directory VOICE_AGENT_SPARKLE_ARCHIVE before building"
fi

# Explicitly empty process env VOICE_AGENT_UPDATE_FEED_URL overrides signing.env and fails before building.
setup_case "updater-preflight-empty-env-overrides-file"
"$REAL_CAT" > "$CASE_DIR/updater.env" <<EOF
VOICE_AGENT_SIGN_MODE=distribution
VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID
VOICE_AGENT_UPDATE_BUILD_NUMBER=42
VOICE_AGENT_UPDATE_FEED_URL=$SYNTH_FEED_URL
VOICE_AGENT_UPDATE_PUBLIC_ED_KEY=$SYNTH_ED_KEY
EOF
run_installer \
  --env "VOICE_AGENT_SIGN_ENV=$CASE_DIR/updater.env" \
  --env "VOICE_AGENT_UPDATE_FEED_URL=" -- --build-only
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "empty env feed URL overrides file" "expected failure"
elif assert_log_empty "empty env feed URL overrides file"; then
  pass_case "explicitly empty process env VOICE_AGENT_UPDATE_FEED_URL overrides signing file"
fi

# =============================================================================
# 16. Pinned SHA-256 verification before extraction (local and fetched)
# =============================================================================
# Local archive SHA-256 mismatch against unmodified scripts/sparkle.sh (also proving no env override).
setup_case "sparkle-local-sha-mismatch"
build_sparkle_fixture "$CASE_DIR/Sparkle-2.10.1.tar.xz"
run_installer \
  --env "VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID" \
  --env "VOICE_AGENT_UPDATE_BUILD_NUMBER=42" \
  --env "VOICE_AGENT_UPDATE_FEED_URL=$SYNTH_FEED_URL" \
  --env "VOICE_AGENT_UPDATE_PUBLIC_ED_KEY=$SYNTH_ED_KEY" \
  --env "VOICE_AGENT_SPARKLE_ARCHIVE=$CASE_DIR/Sparkle-2.10.1.tar.xz" \
  --env "VOICE_AGENT_SPARKLE_SHA256=$SPARKLE_FIXTURE_SHA256" \
  -- --build-only
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "local Sparkle SHA-256 mismatch" "expected failure on pinned SHA-256 mismatch"
elif grep -Fq "shasum<SEP>-a<SEP>256<SEP>" "$STUB_LOG" && \
     assert_log_not_contains_prefix "local Sparkle SHA-256 mismatch" "curl<SEP>" && \
     assert_log_not_contains_prefix "local Sparkle SHA-256 mismatch" "tar<SEP>" && \
     assert_log_not_contains_prefix "local Sparkle SHA-256 mismatch" "ditto<SEP>" && \
     assert_log_not_contains_prefix "local Sparkle SHA-256 mismatch" "plutil<SEP>" && \
     assert_log_not_contains_prefix "local Sparkle SHA-256 mismatch" "security<SEP>" && \
     assert_log_not_contains_prefix "local Sparkle SHA-256 mismatch" "codesign<SEP>" && \
     assert_no_scratch_left "local Sparkle SHA-256 mismatch"; then
  pass_case "local Sparkle archive verifies pinned SHA-256 before extraction and ignores env overrides"
fi

# Fetched archive SHA-256 mismatch against unmodified scripts/sparkle.sh.
setup_case "sparkle-fetched-sha-mismatch"
build_sparkle_fixture "$CASE_DIR/Sparkle-2.10.1.tar.xz"
run_installer \
  --env "VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID" \
  --env "VOICE_AGENT_UPDATE_BUILD_NUMBER=42" \
  --env "VOICE_AGENT_UPDATE_FEED_URL=$SYNTH_FEED_URL" \
  --env "VOICE_AGENT_UPDATE_PUBLIC_ED_KEY=$SYNTH_ED_KEY" \
  --env "STUB_CURL_SOURCE_FILE=$CASE_DIR/Sparkle-2.10.1.tar.xz" \
  -- --build-only
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "fetched Sparkle SHA-256 mismatch" "expected failure on pinned SHA-256 mismatch"
elif grep -Fq "https://github.com/sparkle-project/Sparkle/releases/download/2.10.1/Sparkle-2.10.1.tar.xz" "$STUB_LOG" && \
     grep -Fq "shasum<SEP>-a<SEP>256<SEP>" "$STUB_LOG" && \
     assert_log_not_contains_prefix "fetched Sparkle SHA-256 mismatch" "tar<SEP>" && \
     assert_log_not_contains_prefix "fetched Sparkle SHA-256 mismatch" "codesign<SEP>" && \
     assert_no_scratch_left "fetched Sparkle SHA-256 mismatch"; then
  pass_case "fetched Sparkle archive verifies pinned SHA-256 before extraction and cleans scratch"
fi

# Fetched archive curl download failure stops before shasum, tar, and signing.
setup_case "sparkle-fetched-curl-fail"
run_installer \
  --env "VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID" \
  --env "VOICE_AGENT_UPDATE_BUILD_NUMBER=42" \
  --env "VOICE_AGENT_UPDATE_FEED_URL=$SYNTH_FEED_URL" \
  --env "VOICE_AGENT_UPDATE_PUBLIC_ED_KEY=$SYNTH_ED_KEY" \
  --env "STUB_CURL_EXIT=22" \
  -- --build-only
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "fetched Sparkle curl failure" "expected failure"
elif assert_log_not_contains_prefix "fetched Sparkle curl failure" "shasum<SEP>" && \
     assert_log_not_contains_prefix "fetched Sparkle curl failure" "tar<SEP>" && \
     assert_log_not_contains_prefix "fetched Sparkle curl failure" "codesign<SEP>" && \
     assert_no_scratch_left "fetched Sparkle curl failure"; then
  pass_case "Sparkle download failure stops before hash/extract/sign and cleans scratch"
fi

# Local archive SHA-256 match with leading ~/ expansion + sha256sum fallback (when shasum absent).
setup_case "sparkle-local-verified-tilde-and-sha256sum"
"$REAL_MKDIR" -p "$CASE_DIR/home/cache"
build_sparkle_fixture "$CASE_DIR/home/cache/Sparkle-2.10.1.tar.xz"
pin_fixture_sha_in_case "$SPARKLE_FIXTURE_SHA256"
if [ -n "$REAL_SHA256SUM" ]; then
  "$REAL_RM" -f "$CASE_DIR/bin/shasum"
  "$REAL_CAT" > "$CASE_DIR/bin/sha256sum" <<EOF
#!$REAL_BASH
set -euo pipefail
. "$CASE_DIR/stub-lib.sh"
stub_check_no_pw_env sha256sum
stub_log sha256sum "\$@"
exec "$REAL_SHA256SUM" "\$@"
EOF
  "$REAL_CHMOD" +x "$CASE_DIR/bin/sha256sum"
fi
run_installer \
  --env "VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID" \
  --env "VOICE_AGENT_UPDATE_BUILD_NUMBER=31" \
  --env "VOICE_AGENT_UPDATE_FEED_URL=$SYNTH_FEED_URL" \
  --env "VOICE_AGENT_UPDATE_PUBLIC_ED_KEY=$SYNTH_ED_KEY" \
  --env "VOICE_AGENT_SPARKLE_ARCHIVE=~/cache/Sparkle-2.10.1.tar.xz" \
  -- --build-only
if [ "$LAST_RC" -ne 0 ]; then
  fail_case "local verified archive with ~/ expansion" "exit $LAST_RC: $("$REAL_CAT" "$LAST_ERR")"
elif assert_log_not_contains_prefix "local verified archive" "curl<SEP>" && \
     assert_no_scratch_left "local verified archive"; then
  if ! "$REAL_NODE" -e '
    const fs = require("fs");
    const lines = fs.readFileSync(process.argv[1], "utf8").trim().split("\n");
    const hashIdx = lines.findIndex((l) => l.startsWith("shasum<SEP>") || l.startsWith("sha256sum<SEP>"));
    const tarIdx = lines.findIndex((l) => l.startsWith("tar<SEP>"));
    if (hashIdx === -1 || tarIdx === -1 || hashIdx >= tarIdx) {
      console.error("expected SHA-256 verification before tar extraction", { hashIdx, tarIdx });
      process.exit(1);
    }
    const stagedPath = lines[hashIdx].split("<SEP>").pop();
    if (!/\/voice-agent-sparkle\.[^/]+\/Sparkle-2\.10\.1\.tar\.xz$/.test(stagedPath)) {
      console.error("expected verification on staged scratch archive, got:", stagedPath);
      process.exit(1);
    }
  ' "$STUB_LOG"; then
    fail_case "local verified archive" "hash did not precede extraction on staged archive"
  else
    pass_case "local Sparkle archive stages, verifies SHA-256 before extraction, and expands leading ~/"
  fi
fi

# Fetched archive SHA-256 match verifies exact URL + hash before extraction.
setup_case "sparkle-fetched-verified"
build_sparkle_fixture "$CASE_DIR/Sparkle-2.10.1.tar.xz"
pin_fixture_sha_in_case "$SPARKLE_FIXTURE_SHA256"
run_installer \
  --env "VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID" \
  --env "VOICE_AGENT_UPDATE_BUILD_NUMBER=32" \
  --env "VOICE_AGENT_UPDATE_FEED_URL=$SYNTH_FEED_URL" \
  --env "VOICE_AGENT_UPDATE_PUBLIC_ED_KEY=$SYNTH_ED_KEY" \
  --env "STUB_CURL_SOURCE_FILE=$CASE_DIR/Sparkle-2.10.1.tar.xz" \
  -- --build-only
if [ "$LAST_RC" -ne 0 ]; then
  fail_case "fetched verified archive" "exit $LAST_RC: $("$REAL_CAT" "$LAST_ERR")"
elif assert_no_scratch_left "fetched verified archive"; then
  if ! "$REAL_NODE" -e '
    const fs = require("fs");
    const lines = fs.readFileSync(process.argv[1], "utf8").trim().split("\n");
    const curlIdx = lines.findIndex((l) => l.startsWith("curl<SEP>"));
    const shaIdx = lines.findIndex((l) => l.startsWith("shasum<SEP>"));
    const tarIdx = lines.findIndex((l) => l.startsWith("tar<SEP>"));
    if (curlIdx === -1 || shaIdx === -1 || tarIdx === -1 || !(curlIdx < shaIdx && shaIdx < tarIdx)) {
      console.error("expected curl -> shasum -> tar order", { curlIdx, shaIdx, tarIdx });
      process.exit(1);
    }
    const curlArgs = lines[curlIdx].split("<SEP>");
    if (curlArgs[curlArgs.length - 1] !== "https://github.com/sparkle-project/Sparkle/releases/download/2.10.1/Sparkle-2.10.1.tar.xz") {
      console.error("unexpected curl URL:", curlArgs);
      process.exit(1);
    }
  ' "$STUB_LOG"; then
    fail_case "fetched verified archive" "curl/shasum/tar sequence mismatch"
  else
    pass_case "fetched Sparkle archive downloads pinned asset and verifies SHA-256 before extraction"
  fi
fi

# =============================================================================
# 17. Framework embedding (symlinks, modes, license, no bin/) & Info.plist write
#     with process env VOICE_AGENT_UPDATE_FEED_URL overriding signing.env
# =============================================================================
setup_case "sparkle-embed-and-plist-override"
build_sparkle_fixture "$CASE_DIR/Sparkle-2.10.1.tar.xz"
pin_fixture_sha_in_case "$SPARKLE_FIXTURE_SHA256"
"$REAL_CAT" > "$CASE_DIR/updater.env" <<EOF
VOICE_AGENT_SIGN_MODE=distribution
VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID
VOICE_AGENT_UPDATE_BUILD_NUMBER=80
VOICE_AGENT_UPDATE_FEED_URL=https://updates.example.test/stable/appcast.xml
VOICE_AGENT_UPDATE_PUBLIC_ED_KEY=$SYNTH_ED_KEY
VOICE_AGENT_SPARKLE_ARCHIVE=$CASE_DIR/Sparkle-2.10.1.tar.xz
EOF
override_feed="https://staging.example.test:8443/stable/candidate-appcast.xml?slot=1"
run_installer \
  --env "VOICE_AGENT_SIGN_ENV=$CASE_DIR/updater.env" \
  --env "VOICE_AGENT_UPDATE_FEED_URL=$override_feed" \
  -- --build-only
built_app="$CASE_DIR/repo/apps/desktop/target/release/bundle/macos/Voice Agent.app"
fw_embedded="$built_app/Contents/Frameworks/Sparkle.framework"
if [ "$LAST_RC" -ne 0 ]; then
  fail_case "sparkle embed and plist override" "exit $LAST_RC: $("$REAL_CAT" "$LAST_ERR")"
elif [ ! -d "$fw_embedded" ] || [ -L "$fw_embedded" ]; then
  fail_case "sparkle embed and plist override" "Sparkle.framework directory missing"
elif [ ! -L "$fw_embedded/Versions/Current" ] || [ "$("$REAL_READLINK" "$fw_embedded/Versions/Current")" != "B" ] || \
     [ ! -L "$fw_embedded/Sparkle" ] || [ "$("$REAL_READLINK" "$fw_embedded/Sparkle")" != "Versions/Current/Sparkle" ] || \
     [ ! -L "$fw_embedded/Resources" ] || [ "$("$REAL_READLINK" "$fw_embedded/Resources")" != "Versions/Current/Resources" ] || \
     [ ! -L "$fw_embedded/XPCServices" ] || [ "$("$REAL_READLINK" "$fw_embedded/XPCServices")" != "Versions/Current/XPCServices" ]; then
  fail_case "sparkle embed and plist override" "Sparkle.framework symlinks not preserved intact"
elif [ ! -x "$fw_embedded/Versions/B/Sparkle" ] || \
     [ ! -x "$fw_embedded/Versions/B/Autoupdate" ] || \
     [ ! -x "$fw_embedded/Versions/B/Updater.app/Contents/MacOS/Updater" ] || \
     [ ! -x "$fw_embedded/Versions/B/XPCServices/Installer.xpc/Contents/MacOS/Installer" ] || \
     [ ! -x "$fw_embedded/Versions/B/XPCServices/Downloader.xpc/Contents/MacOS/Downloader" ]; then
  fail_case "sparkle embed and plist override" "executable modes not preserved in embedded Sparkle.framework"
elif [ ! -f "$built_app/Contents/Resources/Sparkle-LICENSE.txt" ] || \
     [ "$("$REAL_CAT" "$built_app/Contents/Resources/Sparkle-LICENSE.txt")" != "Sparkle synthetic MIT license (fixture)" ]; then
  fail_case "sparkle embed and plist override" "Sparkle-LICENSE.txt missing or contents mismatch"
elif [ -e "$built_app/Contents/Frameworks/bin" ] || [ -e "$built_app/Contents/bin" ] || [ -e "$built_app/bin" ]; then
  fail_case "sparkle embed and plist override" "unexpected Sparkle bin/ files embedded into app"
elif assert_plist_entries "sparkle embed and plist override" "$built_app/Contents/Info.plist" \
       "CFBundleIdentifier=com.jasonweddington.voice-agent" \
       "CFBundleShortVersionString=0.20.0" \
       "CFBundleVersion=80" \
       "SUFeedURL=$override_feed" \
       "SUPublicEDKey=$SYNTH_ED_KEY" \
       "SUVerifyUpdateBeforeExtraction=bool:true" \
       "SURequireSignedFeed=bool:true" && \
     assert_no_scratch_left "sparkle embed and plist override"; then
  # Confirm plutil writes (3 strings + 2 bools) and lint occur before security/codesign, without --keychain when unset.
  if ! "$REAL_NODE" -e '
    const fs = require("fs");
    const lines = fs.readFileSync(process.argv[1], "utf8").trim().split("\n");
    const plutilIndices = lines.map((l, i) => l.startsWith("plutil<SEP>") ? i : -1).filter((i) => i >= 0);
    const firstSignIdx = lines.findIndex((l) => l.startsWith("security<SEP>") || l.startsWith("codesign<SEP>"));
    if (plutilIndices.length !== 6 || firstSignIdx === -1 || plutilIndices[plutilIndices.length - 1] >= firstSignIdx) {
      console.error("expected 6 plutil calls before signing", { plutilIndices, firstSignIdx });
      process.exit(1);
    }
    const verifyBoolIdx = lines.findIndex((l) => l.includes("plutil<SEP>-replace<SEP>SUVerifyUpdateBeforeExtraction<SEP>-bool<SEP>true<SEP>--<SEP>"));
    const signedFeedBoolIdx = lines.findIndex((l) => l.includes("plutil<SEP>-replace<SEP>SURequireSignedFeed<SEP>-bool<SEP>true<SEP>--<SEP>"));
    const lintIdx = lines.findIndex((l) => l.startsWith("plutil<SEP>-lint<SEP>--<SEP>"));
    if (verifyBoolIdx === -1 || signedFeedBoolIdx === -1 || lintIdx === -1 || !(verifyBoolIdx < lintIdx && signedFeedBoolIdx < lintIdx)) {
      console.error("expected both Sparkle Boolean true writes before plutil -lint", { verifyBoolIdx, signedFeedBoolIdx, lintIdx });
      process.exit(1);
    }
    if (lines.some((l) => l.includes("--keychain<SEP>"))) {
      console.error("unexpected --keychain flag when VOICE_AGENT_SIGN_KEYCHAIN is unset");
      process.exit(1);
    }
  ' "$STUB_LOG"; then
    fail_case "sparkle embed and plist override" "plutil ordering or keychain check failed"
  else
    pass_case "embeds Sparkle.framework with intact symlinks/modes, license, 3 strings, and 2 signed-update booleans (env feed overrides file)"
  fi
fi

# =============================================================================
# 18. Extraction, framework layout, copy, and plist failures stop before signing
# =============================================================================
check_packaging_fail_before_signing() {
  local id=$1
  local variant=$2
  shift 2
  setup_case "sparkle-pkg-fail-$id"
  build_sparkle_fixture "$CASE_DIR/Sparkle-2.10.1.tar.xz" "$variant"
  pin_fixture_sha_in_case "$SPARKLE_FIXTURE_SHA256"
  run_installer \
    --env "VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID" \
    --env "VOICE_AGENT_UPDATE_BUILD_NUMBER=42" \
    --env "VOICE_AGENT_UPDATE_FEED_URL=$SYNTH_FEED_URL" \
    --env "VOICE_AGENT_UPDATE_PUBLIC_ED_KEY=$SYNTH_ED_KEY" \
    --env "VOICE_AGENT_SPARKLE_ARCHIVE=$CASE_DIR/Sparkle-2.10.1.tar.xz" \
    "$@" \
    -- --build-only
  if [ "$LAST_RC" -eq 0 ]; then
    fail_case "packaging fail $id" "expected failure"
  elif assert_log_not_contains_prefix "packaging fail $id" "security<SEP>" && \
       assert_log_not_contains_prefix "packaging fail $id" "codesign<SEP>" && \
       assert_no_scratch_left "packaging fail $id"; then
    pass_case "packaging failure ($id) stops before signing and cleans scratch"
  fi
}

check_packaging_fail_before_signing "tar-extract-error" "valid" --env "STUB_TAR_EXIT=1"
check_packaging_fail_before_signing "layout-missing-framework" "missing-framework"
check_packaging_fail_before_signing "layout-missing-license" "missing-license"
check_packaging_fail_before_signing "layout-broken-current-symlink" "broken-current-link"
check_packaging_fail_before_signing "layout-missing-updater-app" "missing-updater-app"
check_packaging_fail_before_signing "layout-missing-downloader-xpc" "missing-downloader-xpc"
check_packaging_fail_before_signing "copy-ditto-error" "valid" --env "STUB_DITTO_COPY_EXIT=1"
check_packaging_fail_before_signing "copy-dereferenced-symlinks" "valid" --env "STUB_DITTO_DEREF_SYMLINKS=1"
check_packaging_fail_before_signing "plist-missing-file" "valid" --env "STUB_PNPM_SKIP_INFO_PLIST=1"
check_packaging_fail_before_signing "plist-replace-error" "valid" --env "STUB_PLUTIL_FAIL_KEY=SUFeedURL"
check_packaging_fail_before_signing "plist-verify-bool-error" "valid" --env "STUB_PLUTIL_FAIL_KEY=SUVerifyUpdateBeforeExtraction"
check_packaging_fail_before_signing "plist-signed-feed-bool-error" "valid" --env "STUB_PLUTIL_FAIL_KEY=SURequireSignedFeed"
check_packaging_fail_before_signing "plist-lint-error" "valid" --env "STUB_PLUTIL_LINT_EXIT=1"

# Direct voice_agent_sign_app check: missing nested target in pre-populated Sparkle.framework fails before signing.
setup_case "sign-missing-nested-target"
run_installer_rc=0
(
  cd "$CASE_DIR/repo"
  "$REAL_MKDIR" -p "broken.app/Contents/Frameworks/Sparkle.framework/Versions/B/XPCServices/Installer.xpc"
  "$REAL_MKDIR" -p "broken.app/Contents/Frameworks/Sparkle.framework/Versions/B/XPCServices/Downloader.xpc"
  "$REAL_MKDIR" -p "broken.app/Contents/Frameworks/Sparkle.framework/Versions/B/Updater.app"
  # Intentionally omit Versions/B/Autoupdate
  env -i \
    HOME="$CASE_DIR/home" \
    TMPDIR="$CASE_DIR/tmp" \
    PATH="$CASE_DIR/bin" \
    STUB_LOG="$STUB_LOG" \
    VOICE_AGENT_SIGN_IDENTITY="$SYNTH_DEV_ID" \
    "$REAL_BASH" -c '. scripts/sign-mac.sh && voice_agent_sign_preflight 0 apps/desktop/src-tauri/Entitlements.plist "$PWD" && voice_agent_sign_app broken.app apps/desktop/src-tauri/Entitlements.plist'
) >"$CASE_DIR/stdout.txt" 2>"$CASE_DIR/stderr.txt" || run_installer_rc=$?
if [ "$run_installer_rc" -eq 0 ]; then
  fail_case "sign missing nested target" "expected failure when Sparkle Autoupdate is missing"
elif assert_log_empty "sign missing nested target"; then
  pass_case "voice_agent_sign_app checks nested Sparkle target presence before touching keychain or codesign"
fi

# =============================================================================
# 19 & 21. Full updater build with inside-out signing, individual verification,
#          notarization, stapling, spctl, and archive round-trip publication
# =============================================================================
setup_case "updater-full-notarize-archive"
build_sparkle_fixture "$CASE_DIR/Sparkle-2.10.1.tar.xz"
pin_fixture_sha_in_case "$SPARKLE_FIXTURE_SHA256"
"$REAL_MKDIR" -p "$CASE_DIR/home/.config/voice-agent"
"$REAL_CAT" > "$CASE_DIR/home/.config/voice-agent/signing.env" <<EOF
VOICE_AGENT_SIGN_MODE=distribution
VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID
VOICE_AGENT_SIGN_TEAM_ID=ABCDE12345
VOICE_AGENT_SIGN_KEYCHAIN=~/Library/Keychains/sign.keychain-db
VOICE_AGENT_SIGN_KEYCHAIN_PASSWORD=synth-updater-pw
VOICE_AGENT_NOTARY_KEYCHAIN=~/Library/Keychains/notary.keychain-db
VOICE_AGENT_NOTARY_KEYCHAIN_PROFILE=updater-notary-profile
VOICE_AGENT_UPDATE_BUILD_NUMBER=42
VOICE_AGENT_UPDATE_FEED_URL=https://updates.example.test/stable/appcast.xml
VOICE_AGENT_UPDATE_PUBLIC_ED_KEY=$SYNTH_ED_KEY
VOICE_AGENT_SPARKLE_ARCHIVE=$CASE_DIR/Sparkle-2.10.1.tar.xz
EOF
feed_override="https://cdn.example.test/stable/appcast.xml"
archive_out="$CASE_DIR/out/Voice Agent-updater.zip"
run_installer \
  --env "VOICE_AGENT_UPDATE_FEED_URL=$feed_override" \
  -- --build-only --notarize --archive "$archive_out"

if [ "$LAST_RC" -ne 0 ]; then
  fail_case "full updater notarize-to-archive" "exit $LAST_RC: $("$REAL_CAT" "$LAST_ERR")"
elif [ ! -f "$archive_out" ]; then
  fail_case "full updater notarize-to-archive" "expected published archive at $archive_out"
else
  if ! "$REAL_NODE" -e '
    const fs = require("fs");
    const lines = fs.readFileSync(process.argv[1], "utf8").trim().split("\n");
    const home = process.argv[2];
    const feed = process.argv[3];
    const edKey = process.argv[4];
    const signKc = `${home}/Library/Keychains/sign.keychain-db`;
    const notaryKc = `${home}/Library/Keychains/notary.keychain-db`;
    const app = "apps/desktop/target/release/bundle/macos/Voice Agent.app";
    const plist = `${app}/Contents/Info.plist`;
    const fw = `${app}/Contents/Frameworks/Sparkle.framework`;
    const ver = `${fw}/Versions/B`;
    const installerXpc = `${ver}/XPCServices/Installer.xpc`;
    const downloaderXpc = `${ver}/XPCServices/Downloader.xpc`;
    const autoupdate = `${ver}/Autoupdate`;
    const updaterApp = `${ver}/Updater.app`;
    const ent = "apps/desktop/src-tauri/Entitlements.plist";
    const fp = "0123456789ABCDEF0123456789ABCDEF01234567";

    const expected = [
      ["pnpm", "install", "--frozen-lockfile", "--prefer-offline"],
      ["pnpm", "tauri", "build", "--bundles", "app"],
      ["shasum", "-a", "256", /^.*\/voice-agent-sparkle\.[^/]+\/Sparkle-2\.10\.1\.tar\.xz$/],
      ["tar", "-xJf", /^.*\/voice-agent-sparkle\.[^/]+\/Sparkle-2\.10\.1\.tar\.xz$/, "-C", /^.*\/voice-agent-sparkle\.[^/]+\/extract$/],
      ["ditto", /^.*\/voice-agent-sparkle\.[^/]+\/extract\/Sparkle\.framework$/, fw],
      ["plutil", "-replace", "CFBundleVersion", "-string", "42", "--", plist],
      ["plutil", "-replace", "SUFeedURL", "-string", feed, "--", plist],
      ["plutil", "-replace", "SUPublicEDKey", "-string", edKey, "--", plist],
      ["plutil", "-replace", "SUVerifyUpdateBeforeExtraction", "-bool", "true", "--", plist],
      ["plutil", "-replace", "SURequireSignedFeed", "-bool", "true", "--", plist],
      ["plutil", "-lint", "--", plist],
      ["security", "unlock-keychain", "-p", "synth-updater-pw", signKc],
      ["security", "find-identity", "-v", "-p", "codesigning", signKc],
      ["codesign", "--sign", fp, "--force", "--options", "runtime", "--timestamp", "--keychain", signKc, installerXpc],
      ["codesign", "--sign", fp, "--force", "--options", "runtime", "--timestamp", "--preserve-metadata=entitlements", "--keychain", signKc, downloaderXpc],
      ["codesign", "--sign", fp, "--force", "--options", "runtime", "--timestamp", "--keychain", signKc, autoupdate],
      ["codesign", "--sign", fp, "--force", "--options", "runtime", "--timestamp", "--keychain", signKc, updaterApp],
      ["codesign", "--sign", fp, "--force", "--options", "runtime", "--timestamp", "--keychain", signKc, fw],
      ["codesign", "--sign", fp, "--force", "--options", "runtime", "--timestamp", "--entitlements", ent, "--keychain", signKc, app],
      ["codesign", "--verify", "--strict", "--verbose=4", installerXpc],
      ["codesign", "--verify", "--strict", "--verbose=4", downloaderXpc],
      ["codesign", "--verify", "--strict", "--verbose=4", autoupdate],
      ["codesign", "--verify", "--strict", "--verbose=4", updaterApp],
      ["codesign", "--verify", "--strict", "--verbose=4", fw],
      ["codesign", "--verify", "--deep", "--strict", "--verbose=4", app],
      ["codesign", "--display", "--verbose=4", app],
      ["ditto", "-c", "-k", "--keepParent", app, /^.*\/voice-agent-notary\.[^/]+\/Voice Agent\.zip$/],
      ["xcrun", "notarytool", "submit", /^.*\/voice-agent-notary\.[^/]+\/Voice Agent\.zip$/, "--keychain-profile", "updater-notary-profile", "--keychain", notaryKc, "--wait", "--output-format", "json"],
      ["xcrun", "stapler", "staple", app],
      ["xcrun", "stapler", "validate", app],
      ["spctl", "--assess", "-vvv", "--type", "execute", app],
      ["ditto", "-c", "-k", "--keepParent", app, /^.*\/\.voice-agent-archive\.[^/]+\/Voice Agent-updater\.zip$/],
      ["ditto", "-x", "-k", /^.*\/\.voice-agent-archive\.[^/]+\/Voice Agent-updater\.zip$/, /^.*\/voice-agent-extract\.[^/]+$/],
      ["codesign", "--verify", "--deep", "--strict", /^.*\/voice-agent-extract\.[^/]+\/Voice Agent\.app$/],
      ["xcrun", "stapler", "validate", /^.*\/voice-agent-extract\.[^/]+\/Voice Agent\.app$/],
    ];

    if (lines.length !== expected.length) {
      console.error(`expected ${expected.length} calls, got ${lines.length}:\n${lines.join("\n")}`);
      process.exit(1);
    }
    for (let i = 0; i < expected.length; i++) {
      const actual = lines[i].split("<SEP>");
      const exp = expected[i];
      if (actual.length !== exp.length) {
        console.error(`call ${i}: expected ${exp.length} args, got ${actual.length}: ${JSON.stringify(actual)}`);
        process.exit(1);
      }
      for (let j = 0; j < exp.length; j++) {
        if (exp[j] instanceof RegExp) {
          if (!exp[j].test(actual[j])) {
            console.error(`call ${i} arg ${j}: ${JSON.stringify(actual[j])} did not match ${exp[j]}`);
            process.exit(1);
          }
        } else if (actual[j] !== exp[j]) {
          console.error(`call ${i} arg ${j}: expected ${JSON.stringify(exp[j])}, got ${JSON.stringify(actual[j])}`);
          process.exit(1);
        }
      }
    }
  ' "$STUB_LOG" "$CASE_DIR/home" "$feed_override" "$SYNTH_ED_KEY"; then
    fail_case "full updater notarize-to-archive" "exact inside-out sign/verify/notarize/archive call sequence mismatch"
  else
    # Inspect the published archive contents as well.
    inspect_dir="$CASE_DIR/inspect-published"
    "$REAL_MKDIR" -p "$inspect_dir"
    "$REAL_TAR" -C "$inspect_dir" -xf "$archive_out"
    pub_app="$inspect_dir/Voice Agent.app"
    if [ ! -L "$pub_app/Contents/Frameworks/Sparkle.framework/Versions/Current" ] || \
       [ ! -f "$pub_app/Contents/Resources/Sparkle-LICENSE.txt" ]; then
      fail_case "full updater notarize-to-archive" "published archive missing Sparkle symlinks or license"
    elif assert_plist_entries "full updater notarize-to-archive" "$pub_app/Contents/Info.plist" \
           "CFBundleVersion=42" \
           "SUFeedURL=$feed_override" \
           "SUPublicEDKey=$SYNTH_ED_KEY" \
           "SUVerifyUpdateBeforeExtraction=bool:true" \
           "SURequireSignedFeed=bool:true" && \
         assert_no_scratch_left "full updater notarize-to-archive" "$CASE_DIR/out"; then
      pass_case "full updater build signs inside-out, verifies individually and deeply, notarizes, and publishes verified ZIP"
    fi
  fi
fi

# =============================================================================
# 20. Nested signing/verification errors block notarization & archive publication,
#     preserve prior ZIP, and clean scratch
# =============================================================================
check_nested_sign_or_verify_fail() {
  local id=$1
  local env_flag=$2
  local forbidden_call=$3
  setup_case "nested-fail-$id"
  build_sparkle_fixture "$CASE_DIR/Sparkle-2.10.1.tar.xz"
  pin_fixture_sha_in_case "$SPARKLE_FIXTURE_SHA256"
  local prior_zip="$CASE_DIR/out/Voice Agent-prior.zip"
  printf 'prior-updater-release\n' > "$prior_zip"
  run_installer \
    --env "VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID" \
    --env "VOICE_AGENT_NOTARY_KEYCHAIN_PROFILE=updater-notary-profile" \
    --env "VOICE_AGENT_UPDATE_BUILD_NUMBER=42" \
    --env "VOICE_AGENT_UPDATE_FEED_URL=$SYNTH_FEED_URL" \
    --env "VOICE_AGENT_UPDATE_PUBLIC_ED_KEY=$SYNTH_ED_KEY" \
    --env "VOICE_AGENT_SPARKLE_ARCHIVE=$CASE_DIR/Sparkle-2.10.1.tar.xz" \
    --env "$env_flag" \
    -- --build-only --notarize --archive "$prior_zip"
  if [ "$LAST_RC" -eq 0 ]; then
    fail_case "nested fail $id" "expected failure"
  elif [ "$("$REAL_CAT" "$prior_zip")" != "prior-updater-release" ]; then
    fail_case "nested fail $id" "prior destination ZIP was overwritten!"
  elif assert_log_not_contains_prefix "nested fail $id" "$forbidden_call" && \
       assert_log_not_contains_prefix "nested fail $id" "xcrun<SEP>" && \
       assert_log_not_contains_prefix "nested fail $id" "spctl<SEP>" && \
       assert_no_scratch_left "nested fail $id" "$CASE_DIR/out"; then
    pass_case "nested failure ($id) blocks notarization and archive publication, preserves prior ZIP, and cleans scratch"
  fi
}

check_nested_sign_or_verify_fail "sign-installer-xpc" "STUB_CODESIGN_SIGN_FAIL_MATCH=Installer.xpc" "Downloader.xpc"
check_nested_sign_or_verify_fail "sign-downloader-xpc" "STUB_CODESIGN_SIGN_FAIL_MATCH=Downloader.xpc" "Autoupdate"
check_nested_sign_or_verify_fail "sign-sparkle-framework" "STUB_CODESIGN_SIGN_FAIL_MATCH=Sparkle.framework" "--entitlements<SEP>"
check_nested_sign_or_verify_fail "verify-installer-xpc" "STUB_CODESIGN_VERIFY_FAIL_MATCH=Installer.xpc" "codesign<SEP>--display"
check_nested_sign_or_verify_fail "verify-updater-app" "STUB_CODESIGN_VERIFY_FAIL_MATCH=Updater.app" "codesign<SEP>--display"
check_nested_sign_or_verify_fail "verify-sparkle-framework" "STUB_CODESIGN_VERIFY_FAIL_MATCH=Sparkle.framework" "codesign<SEP>--display"

# Updater build with notarization rejection also preserves prior ZIP and cleans scratch.
setup_case "updater-notary-rejected-preserves-zip"
build_sparkle_fixture "$CASE_DIR/Sparkle-2.10.1.tar.xz"
pin_fixture_sha_in_case "$SPARKLE_FIXTURE_SHA256"
printf '{"id":"sub-99","status":"Invalid"}\n' > "$CASE_DIR/notary-invalid.json"
prior_zip="$CASE_DIR/out/Voice Agent-prior.zip"
printf 'prior-notarized-updater\n' > "$prior_zip"
run_installer \
  --env "VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID" \
  --env "VOICE_AGENT_NOTARY_KEYCHAIN_PROFILE=updater-notary-profile" \
  --env "VOICE_AGENT_UPDATE_BUILD_NUMBER=42" \
  --env "VOICE_AGENT_UPDATE_FEED_URL=$SYNTH_FEED_URL" \
  --env "VOICE_AGENT_UPDATE_PUBLIC_ED_KEY=$SYNTH_ED_KEY" \
  --env "VOICE_AGENT_SPARKLE_ARCHIVE=$CASE_DIR/Sparkle-2.10.1.tar.xz" \
  --env "STUB_NOTARY_JSON_FILE=$CASE_DIR/notary-invalid.json" \
  -- --build-only --notarize --archive "$prior_zip"
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "updater notary rejected" "expected failure"
elif [ "$("$REAL_CAT" "$prior_zip")" != "prior-notarized-updater" ]; then
  fail_case "updater notary rejected" "prior destination ZIP was overwritten!"
elif assert_log_not_contains_prefix "updater notary rejected" "xcrun<SEP>stapler" && \
     assert_log_not_contains_prefix "updater notary rejected" "spctl<SEP>" && \
     assert_no_scratch_left "updater notary rejected" "$CASE_DIR/out"; then
  pass_case "updater notarization rejection blocks stapling and archiving, preserves prior ZIP, and cleans scratch"
fi

# =============================================================================
# 21. MLX Metal library: stage, check, and install refusing a bundle without it
# =============================================================================
run_metallib() {
  LAST_OUT="$CASE_DIR/stdout.txt"
  LAST_ERR="$CASE_DIR/stderr.txt"
  local rc=0
  env -i HOME="$CASE_DIR/home" TMPDIR="$CASE_DIR/tmp" PATH="$CASE_DIR/bin" STUB_LOG="$STUB_LOG" \
    "$REAL_BASH" "$CASE_DIR/repo/scripts/mlx-metallib.sh" "$@" >"$LAST_OUT" 2>"$LAST_ERR" || rc=$?
  LAST_RC=$rc
}

assert_metallib_error() {
  local name=$1
  local needle=$2
  if [ "$LAST_RC" -eq 0 ]; then
    fail_case "$name" "expected a non-zero exit"
  elif ! grep -q '^error: ' "$LAST_ERR" || ! grep -Fq -- "$needle" "$LAST_ERR"; then
    fail_case "$name" "expected an 'error:' line naming '$needle', got: $("$REAL_CAT" "$LAST_ERR")"
  else
    pass_case "$name"
  fi
}

# A fake binary is a file holding the path strings, one per line.
check_stage_fails() {
  local id=$1
  local needle=$2
  setup_case "stage-$id"
  local lib="$CASE_DIR/build one/mlx.metallib"
  local other="$CASE_DIR/build two/mlx.metallib"
  local binary="$CASE_DIR/binary"
  "$REAL_MKDIR" -p "$CASE_DIR/build one" "$CASE_DIR/build two"
  case "$id" in
    missing-binary) ;;
    no-path) printf 'mlx.metallib\nResources/mlx.metallib\nload %s\n' "$lib" > "$binary" ;;
    two-paths)
      printf 'library\n' > "$lib"
      printf 'library\n' > "$other"
      printf '%s\n%s\n' "$lib" "$other" > "$binary"
      ;;
    missing-library) printf '%s\n' "$lib" > "$binary" ;;
    empty-library)
      : > "$lib"
      printf '%s\n' "$lib" > "$binary"
      ;;
  esac
  run_metallib stage "$binary" "$CASE_DIR/out/stage"
  assert_metallib_error "metallib stage refuses: $id" "$needle"
}

check_stage_fails missing-binary "binary not found"
check_stage_fails no-path "names no mlx.metallib path"
check_stage_fails two-paths "names more than one"
check_stage_fails missing-library "missing or empty"
check_stage_fails empty-library "missing or empty"

setup_case "stage-ok"
lib="$CASE_DIR/build one/mlx.metallib"
"$REAL_MKDIR" -p "$CASE_DIR/build one"
printf 'library-bytes\n' > "$lib"
printf 'mlx.metallib\n%s\n%s\n' "$lib" "$lib" > "$CASE_DIR/binary"
run_metallib stage "$CASE_DIR/binary" "$CASE_DIR/out/stage"
first_rc=$LAST_RC
run_metallib stage "$CASE_DIR/binary" "$CASE_DIR/out/stage"
if [ "$first_rc" -ne 0 ] || [ "$LAST_RC" -ne 0 ]; then
  fail_case "metallib stage" "exit $first_rc then $LAST_RC: $("$REAL_CAT" "$LAST_ERR")"
elif [ -L "$CASE_DIR/out/stage/Resources/mlx.metallib" ] ||
  [ "$("$REAL_CAT" "$CASE_DIR/out/stage/Resources/mlx.metallib")" != "library-bytes" ]; then
  fail_case "metallib stage" "staged library is not a copy of the named file"
elif [ "$("$REAL_READLINK" "$CASE_DIR/out/stage/MacOS/mlx.metallib")" != "../Resources/mlx.metallib" ]; then
  fail_case "metallib stage" "staged symlink has the wrong target"
else
  pass_case "metallib stage copies the named library, links it, and can be rerun"
fi

check_app_fails() {
  local id=$1
  local needle=$2
  setup_case "check-$id"
  local app="$CASE_DIR/out/Voice Agent.app"
  local library="$app/Contents/Resources/mlx.metallib"
  local link="$app/Contents/MacOS/mlx.metallib"
  "$REAL_MKDIR" -p "$app/Contents/Resources" "$app/Contents/MacOS"
  printf 'library\n' > "$library"
  "$REAL_LN" -s ../Resources/mlx.metallib "$link"
  case "$id" in
    missing-library) "$REAL_RM" "$library" ;;
    empty-library) : > "$library" ;;
    missing-link) "$REAL_RM" "$link" ;;
    link-is-copy)
      "$REAL_RM" "$link"
      printf 'library\n' > "$link"
      ;;
    wrong-target)
      "$REAL_RM" "$link"
      "$REAL_LN" -s "$library" "$link"
      ;;
  esac
  run_metallib check "$app"
  if [ "$id" = "ok" ]; then
    if [ "$LAST_RC" -eq 0 ]; then
      pass_case "metallib check accepts a complete app"
    else
      fail_case "metallib check ok" "exit $LAST_RC: $("$REAL_CAT" "$LAST_ERR")"
    fi
  else
    assert_metallib_error "metallib check refuses: $id" "$needle"
  fi
}

check_app_fails ok ""
check_app_fails missing-library "missing or empty"
check_app_fails empty-library "missing or empty"
check_app_fails missing-link "must be a symlink"
check_app_fails link-is-copy "must be a symlink"
check_app_fails wrong-target "must be a symlink"

setup_case "install-missing-metallib"
run_installer \
  --env "STUB_PNPM_SKIP_METALLIB=1" \
  --env "VOICE_AGENT_SIGN_IDENTITY=$SYNTH_DEV_ID" \
  --env "VOICE_AGENT_NOTARY_KEYCHAIN_PROFILE=metallib-profile" \
  -- --notarize --archive "$CASE_DIR/out/Voice Agent.zip"
if [ "$LAST_RC" -eq 0 ]; then
  fail_case "install without metallib" "expected failure"
elif ! grep -q '^error: .*Metal library' "$LAST_ERR"; then
  fail_case "install without metallib" "wrong failure: $("$REAL_CAT" "$LAST_ERR")"
elif [ -e "$CASE_DIR/out/Voice Agent.zip" ]; then
  fail_case "install without metallib" "an archive was written"
elif assert_log_contains "install without metallib" "pnpm<SEP>tauri<SEP>build<SEP>--bundles<SEP>app" &&
  assert_log_not_contains_prefix "install without metallib" "codesign<SEP>" &&
  assert_log_not_contains_prefix "install without metallib" "xcrun<SEP>" &&
  assert_log_not_contains_prefix "install without metallib" "spctl<SEP>" &&
  assert_log_not_contains_prefix "install without metallib" "ditto<SEP>" &&
  assert_log_not_contains_prefix "install without metallib" "tar<SEP>" &&
  assert_log_not_contains_prefix "install without metallib" "mv<SEP>" &&
  assert_no_scratch_left "install without metallib" "$CASE_DIR/out"; then
  pass_case "install refuses a bundle without the Metal library before signing, notarizing, archiving, or copying"
fi

echo "test-install-signing: $pass_count passed, $fail_count failed" >&2
[ "$fail_count" -eq 0 ]
