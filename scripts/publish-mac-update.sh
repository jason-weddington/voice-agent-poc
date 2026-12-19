#!/usr/bin/env bash
# Single-channel (stable) macOS Sparkle 2.10.1 appcast publisher for Voice Agent.
# Verifies final signed/notarized bundles, archives immutable release bytes,
# emits Sparkle 2.10.1 Ed25519 archive and embedded feed signatures, enforces
# build monotonicity / tag uniqueness / compare-and-swap under
# origin locking across ssh and local transports, supports
# candidate->live exact-byte promotion and same-key host-to-host feed transitions.
# Compatible with macOS Bash 3.2 and Linux Bash.
{ set +x +v; } 2>/dev/null
set -euo pipefail
unset CDPATH

caller_pwd=$PWD
repo_root=$(cd "$(dirname "$0")/.." && pwd)

usage() {
  cat >&2 <<'EOF'
usage:
  scripts/publish-mac-update.sh publish [options]
  scripts/publish-mac-update.sh promote [options]
  scripts/publish-mac-update.sh unlock-lock [options]

common options:
  --config <file>                  Literal KEY=VALUE config file (or VOICE_AGENT_PUBLISH_ENV / ~/.config/voice-agent/publish.env)
  --transport <ssh|local>          Origin transport (default: ssh)
  --base-url <url>                 Public origin base URL (e.g. https://updates.example.test/voice-agent)
  --remote-root <dir>              Origin filesystem root directory
  --ssh-target <user@host>         SSH destination (required for ssh transport)
  --ssh-port <port>                Optional SSH port
  --team-id <10-alnum>             Expected Apple Developer ID Team Identifier
  --public-ed-key <base64>         Expected 32-byte Ed25519 public key
  --private-ed-key-file <path>     Ed25519 private key file (Sparkle 32-byte seed base64 or PKCS#8 PEM)
  --required-arch <arch...>        Required Mach-O architecture(s) (default: arm64)
  --min-macos <ver>                Minimum supported LSMinimumSystemVersion floor
  --max-macos <ver>                Maximum supported LSMinimumSystemVersion ceiling
  --lock-timeout <secs>            Lock wait timeout in seconds (default: 15)
  --allow-loopback-http            Allow http://127.0.0.1|localhost|[::1] URLs for offline loopback tests

publish options:
  --app <path/to/Voice Agent.app>      Verified signed/notarized app bundle (mutually exclusive with --archive)
  --archive <path/to/Voice Agent.zip>  Verified signed/notarized app ZIP (mutually exclusive with --app)
  --target <candidate|live>        Feed target to advance (default: candidate)
  --tag <release-tag>              Unique release tag (default: v<CFBundleShortVersionString>)
  --release-notes <text>           Optional inline plain release notes
  --release-notes-file <path>      Optional file containing inline plain release notes
  --expected-live-sha256 <hex|none> Compare-and-swap guard on live appcast.xml SHA-256
  --transition-feed-url <url>      Allow same-key host-to-host SUFeedURL transition to a new origin

promote options:
  --release <version>-b<build>     Candidate release selector (default: candidate-appcast.xml head)
  --version <ver>                  Optional candidate version selector
  --build <num>                    Optional candidate numeric build selector
  --expected-live-sha256 <hex|none> Compare-and-swap guard on live appcast.xml SHA-256

unlock-lock options:
  --min-age-secs <secs>            Minimum lock age in seconds before removal (default: 300)
  --force                          Remove lock regardless of age (same as --min-age-secs 0)
EOF
}

usage_error() {
  echo "$1" >&2
  usage
  exit 2
}

require_opt_val() {
  local flag=$1
  local count=$2
  local val=${3:-}
  if [ "$count" -lt 2 ] || [ -z "$val" ] || [ "${val#-}" != "$val" ]; then
    usage_error "error: $flag requires a non-empty value"
  fi
}

_is_valid_key() {
  case "$1" in
    "") return 1 ;;
    [0123456789]*) return 1 ;;
    *[!ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_]*) return 1 ;;
    *) return 0 ;;
  esac
}

_is_valid_team_id() {
  if [ "${#1}" -ne 10 ]; then
    return 1
  fi
  case "$1" in
    *[!ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789]*) return 1 ;;
    *) return 0 ;;
  esac
}

_is_positive_int() {
  case "$1" in
    ""|0*|*[!0123456789]*) return 1 ;;
    *) return 0 ;;
  esac
}

_is_nonneg_int() {
  case "$1" in
    ""|*[!0123456789]*) return 1 ;;
    0) return 0 ;;
    0*) return 1 ;;
    *) return 0 ;;
  esac
}

_is_valid_sha256_or_none() {
  if [ "$1" = "none" ]; then
    return 0
  fi
  if [ "${#1}" -ne 64 ]; then
    return 1
  fi
  case "$1" in
    *[!0123456789abcdef]*) return 1 ;;
    *) return 0 ;;
  esac
}

_trim_ws() {
  local s=$1
  while [ "${s# }" != "$s" ] || [ "${s#	}" != "$s" ]; do
    s=${s#[ 	]}
  done
  while [ "${s% }" != "$s" ] || [ "${s%	}" != "$s" ]; do
    s=${s%[ 	]}
  done
  _trimmed=$s
}

_expand_leading_tilde() {
  local p=$1
  case "$p" in
    "~/"*)
      if [ -z "${HOME:-}" ]; then
        echo "error: HOME must be set to expand ~/ in path: $p" >&2
        return 1
      fi
      _expanded="${HOME%/}/${p#"~/"}"
      ;;
    *)
      _expanded=$p
      ;;
  esac
  return 0
}

_resolve_local_path() {
  local p=$1
  _expand_leading_tilde "$p" || return 1
  p=$_expanded
  case "$p" in
    /*) _resolved=$p ;;
    *) _resolved="${caller_pwd%/}/$p" ;;
  esac
  return 0
}

_sh_quote() {
  local s=$1
  local escaped=""
  local rest=$s
  local prefix=""
  while :; do
    case "$rest" in
      *"'"*)
        prefix=${rest%%"'"*}
        escaped="${escaped}${prefix}'\\''"
        rest=${rest#*"'"}
        ;;
      *)
        escaped="${escaped}${rest}"
        break
        ;;
    esac
  done
  _quoted="'${escaped}'"
}

_cleanup_paths=()
register_cleanup() {
  _cleanup_paths[${#_cleanup_paths[@]}]=$1
}
do_cleanup() {
  local p=""
  if [ "${#_cleanup_paths[@]}" -gt 0 ]; then
    for p in "${_cleanup_paths[@]}"; do
      if [ -n "$p" ]; then
        rm -rf "$p" || true
      fi
    done
  fi
}
trap do_cleanup EXIT

if [ $# -lt 1 ]; then
  usage_error "error: missing subcommand (expected publish, promote, or unlock-lock)"
fi

subcommand=$1
shift
case "$subcommand" in
  publish|promote|unlock-lock) ;;
  -h|--help)
    usage
    exit 0
    ;;
  *)
    usage_error "error: unknown subcommand: $subcommand"
    ;;
esac

# CLI overrides (presence tracked explicitly)
cli_config_set=0 cli_config=""
cli_transport_set=0 cli_transport=""
cli_base_url_set=0 cli_base_url=""
cli_remote_root_set=0 cli_remote_root=""
cli_ssh_target_set=0 cli_ssh_target=""
cli_ssh_port_set=0 cli_ssh_port=""
cli_team_id_set=0 cli_team_id=""
cli_pub_key_set=0 cli_pub_key=""
cli_priv_key_file_set=0 cli_priv_key_file=""
cli_required_arch_set=0 cli_required_arch=""
cli_min_macos_set=0 cli_min_macos=""
cli_max_macos_set=0 cli_max_macos=""
cli_lock_timeout_set=0 cli_lock_timeout=""
cli_allow_loopback_http=0

cli_target="candidate"
cli_app=""
cli_archive=""
cli_tag=""
cli_release_notes=""
cli_release_notes_set=0
cli_release_notes_file=""
cli_expected_live_sha256=""
cli_transition_feed_url=""
cli_release=""
cli_version=""
cli_build=""
cli_min_age_secs="300"

while [ $# -gt 0 ]; do
  case "$1" in
    --config)
      require_opt_val "$1" "$#" "${2:-}"
      cli_config_set=1; cli_config=$2; shift 2 ;;
    --transport)
      require_opt_val "$1" "$#" "${2:-}"
      cli_transport_set=1; cli_transport=$2; shift 2 ;;
    --base-url)
      require_opt_val "$1" "$#" "${2:-}"
      cli_base_url_set=1; cli_base_url=$2; shift 2 ;;
    --remote-root)
      require_opt_val "$1" "$#" "${2:-}"
      cli_remote_root_set=1; cli_remote_root=$2; shift 2 ;;
    --ssh-target)
      require_opt_val "$1" "$#" "${2:-}"
      cli_ssh_target_set=1; cli_ssh_target=$2; shift 2 ;;
    --ssh-port)
      require_opt_val "$1" "$#" "${2:-}"
      cli_ssh_port_set=1; cli_ssh_port=$2; shift 2 ;;
    --team-id)
      require_opt_val "$1" "$#" "${2:-}"
      cli_team_id_set=1; cli_team_id=$2; shift 2 ;;
    --public-ed-key)
      require_opt_val "$1" "$#" "${2:-}"
      cli_pub_key_set=1; cli_pub_key=$2; shift 2 ;;
    --private-ed-key-file)
      require_opt_val "$1" "$#" "${2:-}"
      cli_priv_key_file_set=1; cli_priv_key_file=$2; shift 2 ;;
    --required-arch)
      require_opt_val "$1" "$#" "${2:-}"
      cli_required_arch_set=1; cli_required_arch=$2; shift 2 ;;
    --min-macos)
      require_opt_val "$1" "$#" "${2:-}"
      cli_min_macos_set=1; cli_min_macos=$2; shift 2 ;;
    --max-macos)
      require_opt_val "$1" "$#" "${2:-}"
      cli_max_macos_set=1; cli_max_macos=$2; shift 2 ;;
    --lock-timeout)
      require_opt_val "$1" "$#" "${2:-}"
      cli_lock_timeout_set=1; cli_lock_timeout=$2; shift 2 ;;
    --allow-loopback-http)
      cli_allow_loopback_http=1; shift ;;
    --target)
      if [ "$subcommand" != "publish" ]; then
        usage_error "error: --target is only valid with publish"
      fi
      require_opt_val "$1" "$#" "${2:-}"
      cli_target=$2; shift 2 ;;
    --app)
      if [ "$subcommand" != "publish" ]; then
        usage_error "error: --app is only valid with publish"
      fi
      require_opt_val "$1" "$#" "${2:-}"
      cli_app=$2; shift 2 ;;
    --archive)
      if [ "$subcommand" != "publish" ]; then
        usage_error "error: --archive is only valid with publish"
      fi
      require_opt_val "$1" "$#" "${2:-}"
      cli_archive=$2; shift 2 ;;
    --tag)
      if [ "$subcommand" != "publish" ]; then
        usage_error "error: --tag is only valid with publish"
      fi
      require_opt_val "$1" "$#" "${2:-}"
      cli_tag=$2; shift 2 ;;
    --release-notes)
      if [ "$subcommand" != "publish" ]; then
        usage_error "error: --release-notes is only valid with publish"
      fi
      if [ $# -lt 2 ]; then
        usage_error "error: --release-notes requires a value"
      fi
      cli_release_notes_set=1; cli_release_notes=$2; shift 2 ;;
    --release-notes-file)
      if [ "$subcommand" != "publish" ]; then
        usage_error "error: --release-notes-file is only valid with publish"
      fi
      require_opt_val "$1" "$#" "${2:-}"
      cli_release_notes_file=$2; shift 2 ;;
    --expected-live-sha256)
      if [ "$subcommand" != "publish" ] && [ "$subcommand" != "promote" ]; then
        usage_error "error: --expected-live-sha256 is only valid with publish or promote"
      fi
      require_opt_val "$1" "$#" "${2:-}"
      cli_expected_live_sha256=$2; shift 2 ;;
    --transition-feed-url)
      if [ "$subcommand" != "publish" ]; then
        usage_error "error: --transition-feed-url is only valid with publish"
      fi
      require_opt_val "$1" "$#" "${2:-}"
      cli_transition_feed_url=$2; shift 2 ;;
    --release)
      if [ "$subcommand" != "promote" ]; then
        usage_error "error: --release is only valid with promote"
      fi
      require_opt_val "$1" "$#" "${2:-}"
      cli_release=$2; shift 2 ;;
    --version)
      if [ "$subcommand" != "promote" ]; then
        usage_error "error: --version is only valid with promote"
      fi
      require_opt_val "$1" "$#" "${2:-}"
      cli_version=$2; shift 2 ;;
    --build)
      if [ "$subcommand" != "promote" ]; then
        usage_error "error: --build is only valid with promote"
      fi
      require_opt_val "$1" "$#" "${2:-}"
      cli_build=$2; shift 2 ;;
    --min-age-secs)
      if [ "$subcommand" != "unlock-lock" ]; then
        usage_error "error: --min-age-secs is only valid with unlock-lock"
      fi
      require_opt_val "$1" "$#" "${2:-}"
      cli_min_age_secs=$2; shift 2 ;;
    --force)
      if [ "$subcommand" != "unlock-lock" ]; then
        usage_error "error: --force is only valid with unlock-lock"
      fi
      cli_min_age_secs="0"; shift ;;
    -h|--help)
      usage
      exit 0 ;;
    *)
      usage_error "error: unknown argument: $1" ;;
  esac
done

# Validate subcommand-specific argument combinations before touching config/origin.
if [ "$subcommand" = "publish" ]; then
  if [ -n "$cli_app" ] && [ -n "$cli_archive" ]; then
    usage_error "error: pass either --app or --archive, not both"
  fi
  if [ -z "$cli_app" ] && [ -z "$cli_archive" ]; then
    usage_error "error: publish requires --app <Voice Agent.app> or --archive <Voice Agent.zip>"
  fi
  if [ "$cli_release_notes_set" -eq 1 ] && [ -n "$cli_release_notes_file" ]; then
    usage_error "error: pass either --release-notes or --release-notes-file, not both"
  fi
  case "$cli_target" in
    candidate|live) ;;
    *) usage_error "error: unsupported --target: $cli_target (expected candidate or live)" ;;
  esac
fi

if [ "$subcommand" = "unlock-lock" ]; then
  if ! _is_nonneg_int "$cli_min_age_secs"; then
    usage_error "error: --min-age-secs must be a non-negative integer"
  fi
fi

# Snapshot process environment (including explicitly empty values).
env_transport_set=0 env_transport=""
env_base_url_set=0 env_base_url=""
env_remote_root_set=0 env_remote_root=""
env_ssh_target_set=0 env_ssh_target=""
env_ssh_port_set=0 env_ssh_port=""
env_team_id_set=0 env_team_id=""
env_sign_team_id_set=0 env_sign_team_id=""
env_sign_identity_set=0 env_sign_identity=""
env_stable_pub_set=0 env_stable_pub=""
env_stable_priv_set=0 env_stable_priv=""
env_required_arch_set=0 env_required_arch=""
env_min_macos_set=0 env_min_macos=""
env_max_macos_set=0 env_max_macos=""
env_lock_timeout_set=0 env_lock_timeout=""

[ -n "${VOICE_AGENT_PUBLISH_TRANSPORT+x}" ] && { env_transport_set=1; env_transport=$VOICE_AGENT_PUBLISH_TRANSPORT; }
[ -n "${VOICE_AGENT_PUBLISH_BASE_URL+x}" ] && { env_base_url_set=1; env_base_url=$VOICE_AGENT_PUBLISH_BASE_URL; }
[ -n "${VOICE_AGENT_PUBLISH_REMOTE_ROOT+x}" ] && { env_remote_root_set=1; env_remote_root=$VOICE_AGENT_PUBLISH_REMOTE_ROOT; }
[ -n "${VOICE_AGENT_PUBLISH_SSH_TARGET+x}" ] && { env_ssh_target_set=1; env_ssh_target=$VOICE_AGENT_PUBLISH_SSH_TARGET; }
[ -n "${VOICE_AGENT_PUBLISH_SSH_PORT+x}" ] && { env_ssh_port_set=1; env_ssh_port=$VOICE_AGENT_PUBLISH_SSH_PORT; }
[ -n "${VOICE_AGENT_PUBLISH_TEAM_ID+x}" ] && { env_team_id_set=1; env_team_id=$VOICE_AGENT_PUBLISH_TEAM_ID; }
[ -n "${VOICE_AGENT_SIGN_TEAM_ID+x}" ] && { env_sign_team_id_set=1; env_sign_team_id=$VOICE_AGENT_SIGN_TEAM_ID; }
[ -n "${VOICE_AGENT_SIGN_IDENTITY+x}" ] && { env_sign_identity_set=1; env_sign_identity=$VOICE_AGENT_SIGN_IDENTITY; }
[ -n "${VOICE_AGENT_PUBLISH_PUBLIC_ED_KEY+x}" ] && { env_stable_pub_set=1; env_stable_pub=$VOICE_AGENT_PUBLISH_PUBLIC_ED_KEY; }
[ -n "${VOICE_AGENT_PUBLISH_PRIVATE_ED_KEY_FILE+x}" ] && { env_stable_priv_set=1; env_stable_priv=$VOICE_AGENT_PUBLISH_PRIVATE_ED_KEY_FILE; }
[ -n "${VOICE_AGENT_PUBLISH_REQUIRED_ARCH+x}" ] && { env_required_arch_set=1; env_required_arch=$VOICE_AGENT_PUBLISH_REQUIRED_ARCH; }
[ -n "${VOICE_AGENT_PUBLISH_MIN_MACOS+x}" ] && { env_min_macos_set=1; env_min_macos=$VOICE_AGENT_PUBLISH_MIN_MACOS; }
[ -n "${VOICE_AGENT_PUBLISH_MAX_MACOS+x}" ] && { env_max_macos_set=1; env_max_macos=$VOICE_AGENT_PUBLISH_MAX_MACOS; }
[ -n "${VOICE_AGENT_PUBLISH_LOCK_TIMEOUT_SECS+x}" ] && { env_lock_timeout_set=1; env_lock_timeout=$VOICE_AGENT_PUBLISH_LOCK_TIMEOUT_SECS; }

# Never propagate unrelated signing keychain passwords into child tools.
unset VOICE_AGENT_SIGN_KEYCHAIN_PASSWORD

# Locate optional literal KEY=VALUE config file (never shell-sourced).
config_file=""
if [ "$cli_config_set" -eq 1 ]; then
  _resolve_local_path "$cli_config"
  config_file=$_resolved
  if [ ! -f "$config_file" ] || [ ! -r "$config_file" ]; then
    echo "error: config file is not readable: $cli_config" >&2
    exit 1
  fi
elif [ -n "${VOICE_AGENT_PUBLISH_ENV+x}" ]; then
  if [ -z "$VOICE_AGENT_PUBLISH_ENV" ]; then
    echo "error: VOICE_AGENT_PUBLISH_ENV is set but empty" >&2
    exit 1
  fi
  _resolve_local_path "$VOICE_AGENT_PUBLISH_ENV"
  config_file=$_resolved
  if [ ! -f "$config_file" ] || [ ! -r "$config_file" ]; then
    echo "error: VOICE_AGENT_PUBLISH_ENV file is not readable: $VOICE_AGENT_PUBLISH_ENV" >&2
    exit 1
  fi
elif [ -n "${HOME:-}" ]; then
  default_cfg="${HOME%/}/.config/voice-agent/publish.env"
  if [ -e "$default_cfg" ] || [ -L "$default_cfg" ]; then
    if [ ! -f "$default_cfg" ] || [ ! -r "$default_cfg" ]; then
      echo "error: default config file is not readable: $default_cfg" >&2
      exit 1
    fi
    config_file=$default_cfg
  fi
fi

file_transport=""
file_base_url=""
file_remote_root=""
file_ssh_target=""
file_ssh_port=""
file_team_id=""
file_sign_team_id=""
file_sign_identity=""
file_stable_pub=""
file_stable_priv=""
file_required_arch=""
file_min_macos=""
file_max_macos=""
file_lock_timeout=""

if [ -n "$config_file" ]; then
  line_no=0
  while IFS= read -r line || [ -n "$line" ]; do
    line_no=$((line_no + 1))
    line=${line%$'\r'}
    _trim_ws "$line"
    if [ -z "$_trimmed" ] || [ "${_trimmed#\#}" != "$_trimmed" ]; then
      continue
    fi
    case "$line" in
      *=*) ;;
      *)
        echo "error: malformed assignment in config file at line $line_no" >&2
        exit 1
        ;;
    esac
    key=${line%%=*}
    val=${line#*=}
    if ! _is_valid_key "$key"; then
      echo "error: malformed assignment in config file at line $line_no" >&2
      exit 1
    fi
    case "$key" in
      VOICE_AGENT_PUBLISH_TRANSPORT) file_transport=$val ;;
      VOICE_AGENT_PUBLISH_BASE_URL) file_base_url=$val ;;
      VOICE_AGENT_PUBLISH_REMOTE_ROOT) file_remote_root=$val ;;
      VOICE_AGENT_PUBLISH_SSH_TARGET) file_ssh_target=$val ;;
      VOICE_AGENT_PUBLISH_SSH_PORT) file_ssh_port=$val ;;
      VOICE_AGENT_PUBLISH_TEAM_ID) file_team_id=$val ;;
      VOICE_AGENT_SIGN_TEAM_ID) file_sign_team_id=$val ;;
      VOICE_AGENT_SIGN_IDENTITY) file_sign_identity=$val ;;
      VOICE_AGENT_PUBLISH_PUBLIC_ED_KEY) file_stable_pub=$val ;;
      VOICE_AGENT_PUBLISH_PRIVATE_ED_KEY_FILE) file_stable_priv=$val ;;
      VOICE_AGENT_PUBLISH_REQUIRED_ARCH) file_required_arch=$val ;;
      VOICE_AGENT_PUBLISH_MIN_MACOS) file_min_macos=$val ;;
      VOICE_AGENT_PUBLISH_MAX_MACOS) file_max_macos=$val ;;
      VOICE_AGENT_PUBLISH_LOCK_TIMEOUT_SECS) file_lock_timeout=$val ;;
      *) ;;
    esac
  done < "$config_file"
fi

# Resolve effective settings: CLI > process env > config file > default.
if [ "$cli_transport_set" -eq 1 ]; then transport=$cli_transport
elif [ "$env_transport_set" -eq 1 ]; then transport=$env_transport
elif [ -n "$file_transport" ]; then transport=$file_transport
else transport="ssh"
fi

if [ "$cli_base_url_set" -eq 1 ]; then base_url=$cli_base_url
elif [ "$env_base_url_set" -eq 1 ]; then base_url=$env_base_url
else base_url=$file_base_url
fi

if [ "$cli_remote_root_set" -eq 1 ]; then remote_root=$cli_remote_root
elif [ "$env_remote_root_set" -eq 1 ]; then remote_root=$env_remote_root
else remote_root=$file_remote_root
fi

if [ "$cli_ssh_target_set" -eq 1 ]; then ssh_target=$cli_ssh_target
elif [ "$env_ssh_target_set" -eq 1 ]; then ssh_target=$env_ssh_target
else ssh_target=$file_ssh_target
fi

if [ "$cli_ssh_port_set" -eq 1 ]; then ssh_port=$cli_ssh_port
elif [ "$env_ssh_port_set" -eq 1 ]; then ssh_port=$env_ssh_port
else ssh_port=$file_ssh_port
fi

if [ "$cli_team_id_set" -eq 1 ]; then team_id=$cli_team_id
elif [ "$env_team_id_set" -eq 1 ]; then team_id=$env_team_id
elif [ -n "$file_team_id" ]; then team_id=$file_team_id
elif [ "$env_sign_team_id_set" -eq 1 ]; then team_id=$env_sign_team_id
else team_id=$file_sign_team_id
fi

if [ "$env_sign_identity_set" -eq 1 ]; then expected_sign_identity=$env_sign_identity
else expected_sign_identity=$file_sign_identity
fi

channel=stable

if [ "$env_stable_pub_set" -eq 1 ]; then stable_pub=$env_stable_pub
else stable_pub=$file_stable_pub
fi
if [ "$env_stable_priv_set" -eq 1 ]; then stable_priv=$env_stable_priv
else stable_priv=$file_stable_priv
fi
if [ "$cli_required_arch_set" -eq 1 ]; then required_arch=$cli_required_arch
elif [ "$env_required_arch_set" -eq 1 ]; then required_arch=$env_required_arch
elif [ -n "$file_required_arch" ]; then required_arch=$file_required_arch
else required_arch="arm64"
fi

if [ "$cli_min_macos_set" -eq 1 ]; then min_macos=$cli_min_macos
elif [ "$env_min_macos_set" -eq 1 ]; then min_macos=$env_min_macos
elif [ -n "$file_min_macos" ]; then min_macos=$file_min_macos
else
  if [ -f "$repo_root/apps/desktop/src-tauri/tauri.conf.json" ]; then
    min_macos=$(node -e '
      const fs = require("fs");
      const cfg = JSON.parse(fs.readFileSync(process.argv[1], "utf8"));
      const v = cfg && cfg.bundle && cfg.bundle.macOS && cfg.bundle.macOS.minimumSystemVersion;
      process.stdout.write(typeof v === "string" && v ? v : "26.0");
    ' "$repo_root/apps/desktop/src-tauri/tauri.conf.json")
  else
    min_macos="26.0"
  fi
fi

if [ "$cli_max_macos_set" -eq 1 ]; then max_macos=$cli_max_macos
elif [ "$env_max_macos_set" -eq 1 ]; then max_macos=$env_max_macos
elif [ -n "$file_max_macos" ]; then max_macos=$file_max_macos
else
  max_macos="${min_macos%%.*}.99"
fi

if [ "$cli_lock_timeout_set" -eq 1 ]; then lock_timeout=$cli_lock_timeout
elif [ "$env_lock_timeout_set" -eq 1 ]; then lock_timeout=$env_lock_timeout
elif [ -n "$file_lock_timeout" ]; then lock_timeout=$file_lock_timeout
else lock_timeout="15"
fi

# Validate common transport/channel/origin settings.
case "$transport" in
  ssh|local) ;;
  *)
    echo "error: unsupported transport: $transport (expected ssh or local)" >&2
    exit 1
    ;;
esac

if [ -z "$remote_root" ]; then
  echo "error: remote root directory is required (--remote-root or VOICE_AGENT_PUBLISH_REMOTE_ROOT)" >&2
  exit 1
fi
if [ "$transport" = "local" ]; then
  _resolve_local_path "$remote_root"
  remote_root=$_resolved
fi

if [ "$transport" = "ssh" ]; then
  if [ -z "$ssh_target" ]; then
    echo "error: ssh transport requires --ssh-target or VOICE_AGENT_PUBLISH_SSH_TARGET" >&2
    exit 1
  fi
  case "$ssh_target" in
    -*|*[[:space:]]*)
      echo "error: invalid VOICE_AGENT_PUBLISH_SSH_TARGET: $ssh_target" >&2
      exit 1
      ;;
  esac
  if [ -n "$ssh_port" ] && ! _is_positive_int "$ssh_port"; then
    echo "error: VOICE_AGENT_PUBLISH_SSH_PORT must be a positive integer" >&2
    exit 1
  fi
fi

if ! _is_positive_int "$lock_timeout"; then
  echo "error: lock timeout must be a positive integer" >&2
  exit 1
fi

# Keys (CLI override if supplied).
if [ "$cli_pub_key_set" -eq 1 ]; then channel_pub_key=$cli_pub_key; else channel_pub_key=$stable_pub; fi
if [ "$cli_priv_key_file_set" -eq 1 ]; then channel_priv_key_file=$cli_priv_key_file; else channel_priv_key_file=$stable_priv; fi

# Create per-invocation private scratch directory.
tmp_base=${TMPDIR:-/tmp}
tmp_base=${tmp_base%/}
work_tmp=$(umask 077 && mktemp -d "${tmp_base}/voice-agent-publish.XXXXXX")
chmod 700 "$work_tmp"
register_cleanup "$work_tmp"

# =============================================================================
# Shared origin transaction executor (identical POSIX sh for local and ssh)
# =============================================================================
origin_exec() {
  local tx_cmd=$1
  if [ "$transport" = "local" ]; then
    sh -c "$tx_cmd"
    return $?
  fi
  local ssh_args=(-o BatchMode=yes -T)
  if [ -n "$ssh_port" ]; then
    ssh_args[${#ssh_args[@]}]="-p"
    ssh_args[${#ssh_args[@]}]=$ssh_port
  fi
  ssh_args[${#ssh_args[@]}]="--"
  ssh_args[${#ssh_args[@]}]=$ssh_target
  ssh_args[${#ssh_args[@]}]=$tx_cmd
  ssh "${ssh_args[@]}"
}

build_origin_read_state_cmd() {
  local q_root="" q_ch=""
  _sh_quote "$remote_root"; q_root=$_quoted
  _sh_quote "$channel"; q_ch=$_quoted
  cat <<EOF
set -eu
ROOT=$q_root
CH=$q_ch
CH_DIR="\$ROOT/\$CH"
sha256_of() {
  if command -v shasum >/dev/null 2>&1; then
    _o=\$(shasum -a 256 "\$1")
  elif command -v sha256sum >/dev/null 2>&1; then
    _o=\$(sha256sum "\$1")
  else
    echo "error: origin host needs shasum or sha256sum" >&2
    return 1
  fi
  printf '%s' "\${_o%%[ 	]*}" | tr 'ABCDEF' 'abcdef'
}
emit_file() {
  _prefix=\$1
  _path=\$2
  if [ -f "\$_path" ]; then
    _sha=\$(sha256_of "\$_path")
    _b64=\$(base64 < "\$_path" | tr -d '\r\n')
    printf '%s_EXISTS=1\n%s_SHA256=%s\n%s_B64=%s\n' "\$_prefix" "\$_prefix" "\$_sha" "\$_prefix" "\$_b64"
  else
    printf '%s_EXISTS=0\n%s_SHA256=none\n%s_B64=\n' "\$_prefix" "\$_prefix" "\$_prefix"
  fi
}
emit_file LIVE "\$CH_DIR/appcast.xml"
emit_file CANDIDATE "\$CH_DIR/candidate-appcast.xml"
emit_file STATE "\$CH_DIR/channel-state.json"
EOF
}

build_origin_upload_archive_cmd() {
  local rel_dir=$1
  local filename=$2
  local expected_len=$3
  local expected_sha=$4
  local q_root="" q_ch="" q_reldir="" q_file="" q_len="" q_sha=""
  _sh_quote "$remote_root"; q_root=$_quoted
  _sh_quote "$channel"; q_ch=$_quoted
  _sh_quote "$rel_dir"; q_reldir=$_quoted
  _sh_quote "$filename"; q_file=$_quoted
  _sh_quote "$expected_len"; q_len=$_quoted
  _sh_quote "$expected_sha"; q_sha=$_quoted
  cat <<EOF
set -eu
ROOT=$q_root
CH=$q_ch
REL_DIR=$q_reldir
FILE=$q_file
EXP_LEN=$q_len
EXP_SHA=$q_sha
DEST_DIR="\$ROOT/\$CH/\$REL_DIR"
DEST="\$DEST_DIR/\$FILE"
mkdir -p "\$DEST_DIR"
TMP_FILE="\$DEST_DIR/.upload.\$\$.tmp"
cleanup() { rm -f "\$TMP_FILE" 2>/dev/null || true; }
trap cleanup EXIT INT TERM
sha256_of() {
  if command -v shasum >/dev/null 2>&1; then
    _o=\$(shasum -a 256 "\$1")
  elif command -v sha256sum >/dev/null 2>&1; then
    _o=\$(sha256sum "\$1")
  else
    echo "error: origin host needs shasum or sha256sum" >&2
    return 1
  fi
  printf '%s' "\${_o%%[ 	]*}" | tr 'ABCDEF' 'abcdef'
}
cat > "\$TMP_FILE"
ACT_LEN=\$(wc -c < "\$TMP_FILE" | tr -d ' 	\r\n')
if [ "\$ACT_LEN" != "\$EXP_LEN" ]; then
  echo "error: uploaded archive byte length mismatch (expected \$EXP_LEN, got \$ACT_LEN)" >&2
  exit 1
fi
ACT_SHA=\$(sha256_of "\$TMP_FILE")
if [ "\$ACT_SHA" != "\$EXP_SHA" ]; then
  echo "error: uploaded archive SHA-256 mismatch (expected \$EXP_SHA, got \$ACT_SHA)" >&2
  exit 1
fi
chmod 644 "\$TMP_FILE"
if ln "\$TMP_FILE" "\$DEST" 2>/dev/null; then
  rm -f "\$TMP_FILE"
  exit 0
fi
if [ -e "\$DEST" ]; then
  EXIST_SHA=\$(sha256_of "\$DEST")
  if [ "\$EXIST_SHA" = "\$EXP_SHA" ]; then
    rm -f "\$TMP_FILE"
    exit 0
  fi
  echo "error: immutable archive path already exists with different bytes: \$DEST" >&2
  exit 1
fi
mv "\$TMP_FILE" "\$DEST"
EOF
}

build_origin_commit_feed_cmd() {
  local feed_file=$1
  local exp_live_sha=$2
  local exp_state_sha=$3
  local timeout_secs=$4
  local op_label=$5
  local q_root="" q_ch="" q_feed="" q_live="" q_state="" q_timeout="" q_op=""
  _sh_quote "$remote_root"; q_root=$_quoted
  _sh_quote "$channel"; q_ch=$_quoted
  _sh_quote "$feed_file"; q_feed=$_quoted
  _sh_quote "$exp_live_sha"; q_live=$_quoted
  _sh_quote "$exp_state_sha"; q_state=$_quoted
  _sh_quote "$timeout_secs"; q_timeout=$_quoted
  _sh_quote "$op_label"; q_op=$_quoted
  cat <<EOF
set -eu
ROOT=$q_root
CH=$q_ch
FEED_FILE=$q_feed
EXP_LIVE_SHA=$q_live
EXP_STATE_SHA=$q_state
TIMEOUT_SECS=$q_timeout
OP_LABEL=$q_op
CH_DIR="\$ROOT/\$CH"
mkdir -p "\$CH_DIR"
LOCK_FILE="\$CH_DIR/.publish.lock"
TMP_FEED="\$CH_DIR/.\${FEED_FILE}.tmp.\$\$"
TMP_STATE="\$CH_DIR/.channel-state.json.tmp.\$\$"
LOCK_HELD=0
cleanup() {
  rm -f "\$TMP_FEED" "\$TMP_STATE" 2>/dev/null || true
  if [ "\$LOCK_HELD" -eq 1 ]; then
    rm -f "\$LOCK_FILE" 2>/dev/null || true
  fi
}
trap cleanup EXIT INT TERM
sha256_of() {
  if command -v shasum >/dev/null 2>&1; then
    _o=\$(shasum -a 256 "\$1")
  elif command -v sha256sum >/dev/null 2>&1; then
    _o=\$(sha256sum "\$1")
  else
    echo "error: origin host needs shasum or sha256sum" >&2
    return 1
  fi
  printf '%s' "\${_o%%[ 	]*}" | tr 'ABCDEF' 'abcdef'
}
if printf 'QQ==' | base64 -d >/dev/null 2>&1; then
  b64_decode() { base64 -d; }
else
  b64_decode() { base64 -D; }
fi
IFS= read -r FEED_B64
IFS= read -r STATE_B64
if [ -z "\$FEED_B64" ] || [ -z "\$STATE_B64" ]; then
  echo "error: origin commit payload is empty" >&2
  exit 1
fi
START_EPOCH=\$(date +%s)
HOST_NAME=\$(hostname 2>/dev/null || echo unknown)
while ! (
  set -C
  {
    printf 'pid=%s\n' "\$\$"
    printf 'host=%s\n' "\$HOST_NAME"
    printf 'channel=%s\n' "\$CH"
    printf 'operation=%s\n' "\$OP_LABEL"
    printf 'acquired_epoch=%s\n' "\$(date +%s)"
  } > "\$LOCK_FILE"
) 2>/dev/null; do
  NOW_EPOCH=\$(date +%s)
  ELAPSED=\$((NOW_EPOCH - START_EPOCH))
  if [ "\$ELAPSED" -ge "\$TIMEOUT_SECS" ]; then
    echo "error: timed out waiting for per-channel lock \$LOCK_FILE" >&2
    if [ -f "\$LOCK_FILE" ]; then
      cat "\$LOCK_FILE" >&2 || true
    fi
    exit 1
  fi
  sleep 0.05 2>/dev/null || sleep 1
done
LOCK_HELD=1
if [ -f "\$CH_DIR/appcast.xml" ]; then
  ACT_LIVE_SHA=\$(sha256_of "\$CH_DIR/appcast.xml")
else
  ACT_LIVE_SHA="none"
fi
if [ "\$ACT_LIVE_SHA" != "\$EXP_LIVE_SHA" ]; then
  echo "error: compare-and-swap failed for live appcast.xml (expected \$EXP_LIVE_SHA, actual \$ACT_LIVE_SHA)" >&2
  exit 42
fi
if [ -f "\$CH_DIR/channel-state.json" ]; then
  ACT_STATE_SHA=\$(sha256_of "\$CH_DIR/channel-state.json")
else
  ACT_STATE_SHA="none"
fi
if [ "\$ACT_STATE_SHA" != "\$EXP_STATE_SHA" ]; then
  echo "error: compare-and-swap failed for channel-state.json (expected \$EXP_STATE_SHA, actual \$ACT_STATE_SHA)" >&2
  exit 42
fi
printf '%s' "\$FEED_B64" | b64_decode > "\$TMP_FEED"
printf '%s' "\$STATE_B64" | b64_decode > "\$TMP_STATE"
if [ ! -s "\$TMP_FEED" ] || [ ! -s "\$TMP_STATE" ]; then
  echo "error: decoded feed or state payload is empty" >&2
  exit 1
fi
chmod 644 "\$TMP_FEED" "\$TMP_STATE"
mv -f "\$TMP_STATE" "\$CH_DIR/channel-state.json"
mv -f "\$TMP_FEED" "\$CH_DIR/\$FEED_FILE"
EOF
}

build_origin_unlock_lock_cmd() {
  local min_age=$1
  local q_root="" q_ch="" q_age=""
  _sh_quote "$remote_root"; q_root=$_quoted
  _sh_quote "$channel"; q_ch=$_quoted
  _sh_quote "$min_age"; q_age=$_quoted
  cat <<EOF
set -eu
ROOT=$q_root
CH=$q_ch
MIN_AGE=$q_age
LOCK_FILE="\$ROOT/\$CH/.publish.lock"
if [ ! -e "\$LOCK_FILE" ]; then
  echo "no lock present at \$LOCK_FILE"
  exit 0
fi
ACQ_EPOCH=0
if [ -f "\$LOCK_FILE" ]; then
  cat "\$LOCK_FILE" >&2
  while IFS= read -r _line || [ -n "\$_line" ]; do
    case "\$_line" in
      acquired_epoch=*) ACQ_EPOCH=\${_line#acquired_epoch=} ;;
    esac
  done < "\$LOCK_FILE"
fi
NOW_EPOCH=\$(date +%s)
if [ "\$MIN_AGE" -gt 0 ] && [ "\$ACQ_EPOCH" -gt 0 ]; then
  AGE=\$((NOW_EPOCH - ACQ_EPOCH))
  if [ "\$AGE" -lt "\$MIN_AGE" ]; then
    echo "error: lock age \${AGE}s is less than --min-age-secs \${MIN_AGE}s; pass --force only after confirming no publisher is running" >&2
    exit 1
  fi
fi
rm -rf "\$LOCK_FILE"
echo "removed stale lock \$LOCK_FILE"
EOF
}

# Handle unlock-lock subcommand early (does not need keys or base URL).
if [ "$subcommand" = "unlock-lock" ]; then
  unlock_cmd=$(build_origin_unlock_lock_cmd "$cli_min_age_secs")
  origin_exec "$unlock_cmd"
  exit 0
fi

# =============================================================================
# Validate publish / promote prerequisites
# =============================================================================
if [ -z "$base_url" ]; then
  echo "error: base URL is required (--base-url or VOICE_AGENT_PUBLISH_BASE_URL)" >&2
  exit 1
fi

if [ -z "$channel_priv_key_file" ]; then
  echo "error: channel private Ed25519 key file is required for channel '$channel'" >&2
  exit 1
fi
_resolve_local_path "$channel_priv_key_file"
channel_priv_key_file=$_resolved
if [ ! -f "$channel_priv_key_file" ] || [ ! -r "$channel_priv_key_file" ]; then
  echo "error: channel private Ed25519 key file is not readable: $channel_priv_key_file" >&2
  exit 1
fi

if [ -n "$cli_expected_live_sha256" ] && ! _is_valid_sha256_or_none "$cli_expected_live_sha256"; then
  echo "error: --expected-live-sha256 must be a lowercase 64-hex SHA-256 or 'none'" >&2
  exit 1
fi

if [ "$subcommand" = "publish" ]; then
  if [ -z "$team_id" ] || ! _is_valid_team_id "$team_id"; then
    echo "error: a valid 10-character Apple Team ID is required (--team-id or VOICE_AGENT_PUBLISH_TEAM_ID)" >&2
    exit 1
  fi
  if [ -n "$cli_release_notes_file" ]; then
    _resolve_local_path "$cli_release_notes_file"
    cli_release_notes_file=$_resolved
    if [ ! -f "$cli_release_notes_file" ] || [ ! -r "$cli_release_notes_file" ]; then
      echo "error: release notes file is not readable: $cli_release_notes_file" >&2
      exit 1
    fi
  fi
fi

# Write self-contained Node core helper into private scratch directory.
core_js="$work_tmp/publisher-core.js"
cat > "$core_js" <<'JS'
"use strict";
const fs = require("fs");
const crypto = require("crypto");

const ED25519_PKCS8_PREFIX = Buffer.from("302e020100300506032b657004220420", "hex");
const ED25519_SPKI_PREFIX = Buffer.from("302a300506032b6570032100", "hex");
const SPARKLE_SIG_PREFIX = "<!-- sparkle-signatures:\n";
const SPARKLE_SIG_SUFFIX = "-->";
const SPARKLE_SIGN_WARNING =
  "<!-- sparkle-sign-warning:\n" +
  "IMPORTANT: This file was signed by Sparkle. Any modifications to this file requires re-signing this file with generate_appcast or sign_update! The signed signature will be embedded at the end of this file.\n" +
  "-->\n";

function die(msg) {
  process.stderr.write(`error: ${msg}\n`);
  process.exit(1);
}

function sha256Hex(buf) {
  return crypto.createHash("sha256").update(buf).digest("hex");
}

function validateCanonicalBase64Bytes(raw, expectedBytes, label) {
  if (typeof raw !== "string" || raw.length === 0 || /[\s]/.test(raw)) {
    die(`${label} must be canonical base64`);
  }
  const buf = Buffer.from(raw, "base64");
  if (buf.length !== expectedBytes || buf.toString("base64") !== raw) {
    die(`${label} must be canonical base64 encoding ${expectedBytes} bytes`);
  }
  return buf;
}

function loadKeyPair(privateKeyPath, expectedPubB64) {
  let rawText;
  try {
    rawText = fs.readFileSync(privateKeyPath, "utf8");
  } catch {
    die(`unable to read private Ed25519 key file: ${privateKeyPath}`);
  }
  const trimmed = rawText.trim();
  if (!trimmed) {
    die(`private Ed25519 key file is empty: ${privateKeyPath}`);
  }
  let privateKeyObj;
  if (trimmed.startsWith("-----BEGIN ")) {
    try {
      privateKeyObj = crypto.createPrivateKey({ key: trimmed, format: "pem" });
    } catch {
      die("failed to parse PEM Ed25519 private key");
    }
    if (privateKeyObj.asymmetricKeyType !== "ed25519") {
      die(`expected Ed25519 private key, got ${privateKeyObj.asymmetricKeyType}`);
    }
  } else {
    const seed = validateCanonicalBase64Bytes(trimmed, 32, "Sparkle private Ed25519 seed");
    const pkcs8 = Buffer.concat([ED25519_PKCS8_PREFIX, seed]);
    privateKeyObj = crypto.createPrivateKey({ key: pkcs8, format: "der", type: "pkcs8" });
  }
  const publicKeyObj = crypto.createPublicKey(privateKeyObj);
  const spki = publicKeyObj.export({ format: "der", type: "spki" });
  if (spki.length !== 44 || !spki.subarray(0, 12).equals(ED25519_SPKI_PREFIX)) {
    die("unexpected Ed25519 SPKI export");
  }
  const pubRaw = spki.subarray(12);
  const pubB64 = pubRaw.toString("base64");
  if (expectedPubB64) {
    validateCanonicalBase64Bytes(expectedPubB64, 32, "channel public Ed25519 key");
    if (expectedPubB64 !== pubB64) {
      die("channel private Ed25519 key does not match configured channel public Ed25519 key");
    }
  }
  return { privateKeyObj, publicKeyObj, pubB64 };
}

function isLoopbackHost(hostname) {
  return hostname === "127.0.0.1" || hostname === "localhost" || hostname === "[::1]" || hostname === "::1";
}

function validateUrl(raw, allowLoopbackHttp, label) {
  if (!raw || /[\s\x00-\x1f\x7f]/.test(raw)) {
    die(`${label} must not contain whitespace or control characters`);
  }
  let u;
  try {
    u = new URL(raw);
  } catch {
    die(`${label} is not a valid URL: ${raw}`);
  }
  if (!u.hostname || u.username || u.password) {
    die(`${label} must have a hostname and no embedded credentials`);
  }
  if (u.protocol === "https:") {
    if (raw.startsWith("https:///")) {
      die(`${label} is malformed: ${raw}`);
    }
  } else if (u.protocol === "http:") {
    if (!allowLoopbackHttp || !isLoopbackHost(u.hostname)) {
      die(`${label} must use https:// (loopback http:// requires --allow-loopback-http)`);
    }
  } else {
    die(`${label} has unsupported scheme: ${u.protocol}`);
  }
  return u;
}

function escapeXml(s) {
  return String(s)
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&apos;");
}

function unescapeXml(s) {
  return String(s)
    .replace(/&apos;/g, "'")
    .replace(/&quot;/g, '"')
    .replace(/&gt;/g, ">")
    .replace(/&lt;/g, "<")
    .replace(/&amp;/g, "&");
}

function parseVersionTuple(v, label) {
  if (typeof v !== "string" || !/^[0-9]+(?:\.[0-9]+){0,2}$/.test(v)) {
    die(`invalid macOS version for ${label}: ${v}`);
  }
  const parts = v.split(".").map((p) => Number(p));
  while (parts.length < 3) parts.push(0);
  return parts;
}

function compareTuples(a, b) {
  for (let i = 0; i < 3; i++) {
    if (a[i] !== b[i]) return a[i] - b[i];
  }
  return 0;
}

function parsePlistXml(xmlText) {
  const entries = new Map();
  const tokenRe = /<(\/?)(dict|array|key|string|integer|true|false)\b[^>]*?(\/?)>|([^<]+)/g;
  let depth = 0;
  let sawRootDict = false;
  let pendingKey = null;
  let inTag = null;
  let tagBuf = "";
  let m;
  while ((m = tokenRe.exec(xmlText)) !== null) {
    const [, closing, tag, selfClose, text] = m;
    if (text !== undefined) {
      if (inTag) tagBuf += text;
      continue;
    }
    if (tag === "dict" || tag === "array") {
      if (!closing && !selfClose) {
        if (tag === "dict" && depth === 0) sawRootDict = true;
        depth++;
        if (depth > 1) pendingKey = null;
      } else if (closing) {
        depth--;
      } else if (selfClose && depth === 1) {
        pendingKey = null;
      }
      continue;
    }
    if (depth !== 1) continue;
    if (!closing && !selfClose && (tag === "key" || tag === "string" || tag === "integer")) {
      inTag = tag;
      tagBuf = "";
    } else if (closing && inTag === tag) {
      const val = unescapeXml(tagBuf);
      if (tag === "key") {
        pendingKey = val;
      } else if (pendingKey !== null) {
        entries.set(pendingKey, { type: tag, value: tag === "integer" ? val.trim() : val });
        pendingKey = null;
      }
      inTag = null;
      tagBuf = "";
    } else if (!closing && (tag === "true" || tag === "false")) {
      if (pendingKey !== null) {
        entries.set(pendingKey, { type: "bool", value: tag === "true" });
        pendingKey = null;
      }
    }
  }
  if (!sawRootDict) {
    die("Info.plist does not contain a root <dict>");
  }
  return entries;
}

function getPlistString(entries, key) {
  const e = entries.get(key);
  if (!e || e.type !== "string" || e.value.length === 0) {
    die(`Info.plist is missing required non-empty string key: ${key}`);
  }
  return e.value;
}

function getPlistBool(entries, key) {
  const e = entries.get(key);
  if (!e || e.type !== "bool") {
    die(`Info.plist is missing required boolean key: ${key}`);
  }
  return e.value;
}

function parseAppcastItems(contentXml) {
  const items = [];
  const itemRe = /<item>([\s\S]*?)<\/item>/g;
  let m;
  while ((m = itemRe.exec(contentXml)) !== null) {
    const block = m[1];
    const tagVal = (tag) => {
      const r = new RegExp(`<${tag}>([\\s\\S]*?)</${tag}>`);
      const tm = block.match(r);
      return tm ? unescapeXml(tm[1].trim()) : null;
    };
    const title = tagVal("title");
    const pubDate = tagVal("pubDate");
    const versionStr = tagVal("sparkle:version");
    const shortVersion = tagVal("sparkle:shortVersionString");
    const minMacos = tagVal("sparkle:minimumSystemVersion");
    if (!versionStr || !/^[1-9][0-9]*$/.test(versionStr)) {
      die(`signed appcast item has invalid sparkle:version: ${versionStr}`);
    }
    if (!shortVersion) {
      die("signed appcast item is missing sparkle:shortVersionString");
    }
    const encMatch = block.match(/<enclosure\b([^>]*?)\/?>(?:\s*<\/enclosure>)?/);
    if (!encMatch) {
      die("signed appcast item is missing <enclosure>");
    }
    const attrText = encMatch[1];
    const attrs = {};
    const attrRe = /([A-Za-z0-9:_-]+)="([^"]*)"/g;
    let am;
    while ((am = attrRe.exec(attrText)) !== null) {
      attrs[am[1]] = unescapeXml(am[2]);
    }
    if (!attrs.url || !attrs.length || !attrs["sparkle:edSignature"]) {
      die("signed appcast <enclosure> is missing url, length, or sparkle:edSignature");
    }
    if (!/^[1-9][0-9]*$/.test(attrs.length)) {
      die(`signed appcast <enclosure> has invalid length: ${attrs.length}`);
    }
    let releaseNotes = null;
    const descMatch = block.match(/<description>([\s\S]*?)<\/description>/);
    if (descMatch) {
      const inner = descMatch[1].trim();
      if (inner.startsWith("<![CDATA[") && inner.endsWith("]]>")) {
        releaseNotes = inner.slice(9, -3).replace(/\]\]\]\]><!\[CDATA\[>/g, "]]>");
      } else {
        releaseNotes = unescapeXml(inner);
      }
    }
    items.push({
      title: title || `Version ${shortVersion}`,
      pubDate: pubDate || "",
      build: Number(versionStr),
      version: shortVersion,
      minMacos: minMacos || "",
      enclosureUrl: attrs.url,
      archiveLength: Number(attrs.length),
      archiveEdSignature: attrs["sparkle:edSignature"],
      releaseNotes,
    });
  }
  if (items.length === 0) {
    die("signed appcast contains no <item> entries");
  }
  return items;
}

function verifySignedAppcast(buf, publicKeyObj, label) {
  const prefixBuf = Buffer.from(SPARKLE_SIG_PREFIX, "utf8");
  const suffixBuf = Buffer.from(SPARKLE_SIG_SUFFIX, "utf8");
  const lastIdx = buf.lastIndexOf(prefixBuf);
  if (lastIdx === -1) {
    die(`${label} is missing Sparkle 2.10.1 embedded signature block`);
  }
  const firstIdx = buf.indexOf(prefixBuf);
  if (firstIdx !== lastIdx) {
    die(`${label} contains multiple embedded signature blocks`);
  }
  const contentBuf = buf.subarray(0, lastIdx);
  const afterPrefixStart = lastIdx + prefixBuf.length;
  const suffixIdx = buf.indexOf(suffixBuf, afterPrefixStart);
  if (suffixIdx === -1) {
    die(`${label} has unterminated Sparkle signature comment`);
  }
  const trailing = buf.subarray(suffixIdx + suffixBuf.length).toString("utf8");
  if (!/^[\r\n]*$/.test(trailing)) {
    die(`${label} has unexpected trailing data after signature block`);
  }
  const blockText = buf.subarray(afterPrefixStart, suffixIdx).toString("utf8");
  let edSig = null;
  let lengthVal = null;
  for (const rawLine of blockText.split(/\r?\n/)) {
    if (rawLine.startsWith("edSignature:")) {
      edSig = rawLine.slice("edSignature:".length).trim();
    } else if (rawLine.startsWith("length:")) {
      lengthVal = rawLine.slice("length:".length).trim();
    }
  }
  if (!edSig || !lengthVal || !/^[0-9]+$/.test(lengthVal)) {
    die(`${label} signature block is missing valid edSignature or length`);
  }
  const declaredLen = Number(lengthVal);
  if (declaredLen !== contentBuf.length) {
    die(`${label} signed content length mismatch (declared ${declaredLen}, actual ${contentBuf.length})`);
  }
  const sigBuf = validateCanonicalBase64Bytes(edSig, 64, `${label} edSignature`);
  const ok = crypto.verify(null, contentBuf, publicKeyObj, sigBuf);
  if (!ok) {
    die(`${label} Ed25519 feed signature verification failed (payload modified or wrong key)`);
  }
  const items = parseAppcastItems(contentBuf.toString("utf8"));
  return { contentBuf, items, edSig, declaredLen };
}

function buildSignedAppcast(channel, feedLinkUrl, items, privateKeyObj, publicKeyObj) {
  const lines = [
    '<?xml version="1.0" encoding="utf-8"?>',
    SPARKLE_SIGN_WARNING.trimEnd(),
    '<rss version="2.0" xmlns:sparkle="http://www.andymatuschak.org/xml-namespaces/sparkle" xmlns:dc="http://purl.org/dc/elements/1.1/">',
    "  <channel>",
    `    <title>Voice Agent (${escapeXml(channel)})</title>`,
    `    <link>${escapeXml(feedLinkUrl)}</link>`,
    `    <description>Voice Agent macOS updates (${escapeXml(channel)} channel)</description>`,
    "    <language>en</language>",
  ];
  for (const it of items) {
    lines.push("    <item>");
    lines.push(`      <title>Version ${escapeXml(it.version)}</title>`);
    lines.push(`      <pubDate>${escapeXml(it.pubDate)}</pubDate>`);
    lines.push(`      <sparkle:version>${it.build}</sparkle:version>`);
    lines.push(`      <sparkle:shortVersionString>${escapeXml(it.version)}</sparkle:shortVersionString>`);
    if (it.minMacos) {
      lines.push(`      <sparkle:minimumSystemVersion>${escapeXml(it.minMacos)}</sparkle:minimumSystemVersion>`);
    }
    if (it.releaseNotes !== null && it.releaseNotes !== undefined && it.releaseNotes !== "") {
      const safeCdata = String(it.releaseNotes).replace(/\]\]>/g, "]]]]><![CDATA[>");
      lines.push(`      <description><![CDATA[${safeCdata}]]></description>`);
    }
    lines.push(
      `      <enclosure url="${escapeXml(it.archiveUrl || it.enclosureUrl)}" length="${it.archiveLength}" type="application/octet-stream" sparkle:edSignature="${escapeXml(it.archiveEdSignature)}" />`
    );
    lines.push("    </item>");
  }
  lines.push("  </channel>");
  lines.push("</rss>");
  const contentStr = lines.join("\n") + "\n";
  const contentBuf = Buffer.from(contentStr, "utf8");
  const sigB64 = crypto.sign(null, contentBuf, privateKeyObj).toString("base64");
  const trailer = `${SPARKLE_SIG_PREFIX}edSignature: ${sigB64}\nlength: ${contentBuf.length}\n${SPARKLE_SIG_SUFFIX}\n`;
  const finalBuf = Buffer.concat([contentBuf, Buffer.from(trailer, "utf8")]);
  // Self-verify before emitting.
  verifySignedAppcast(finalBuf, publicKeyObj, "emitted appcast");
  return finalBuf;
}

function parseReadStateOutput(text) {
  const kv = {};
  for (const line of text.split(/\r?\n/)) {
    if (!line) continue;
    const eq = line.indexOf("=");
    if (eq === -1) continue;
    kv[line.slice(0, eq)] = line.slice(eq + 1);
  }
  const decode = (prefix) => {
    const exists = kv[`${prefix}_EXISTS`] === "1";
    const sha256 = kv[`${prefix}_SHA256`] || "none";
    const buf = exists ? Buffer.from(kv[`${prefix}_B64`] || "", "base64") : null;
    if (exists && sha256Hex(buf) !== sha256) {
      die(`origin ${prefix} SHA-256 mismatch during state read`);
    }
    return { exists, sha256, buf };
  };
  return {
    live: decode("LIVE"),
    candidate: decode("CANDIDATE"),
    state: decode("STATE"),
  };
}

function loadAndVerifyOriginState(readStatePath, channel, publicKeyObj, expectedLiveSha) {
  const raw = fs.readFileSync(readStatePath, "utf8");
  const origin = parseReadStateOutput(raw);

  if (expectedLiveSha && origin.live.sha256 !== expectedLiveSha) {
    die(`expected live appcast SHA-256 mismatch (expected ${expectedLiveSha}, actual ${origin.live.sha256})`);
  }

  let liveParsed = null;
  if (origin.live.exists) {
    liveParsed = verifySignedAppcast(origin.live.buf, publicKeyObj, `${channel}/appcast.xml`);
  }

  let candParsed = null;
  if (origin.candidate.exists) {
    candParsed = verifySignedAppcast(origin.candidate.buf, publicKeyObj, `${channel}/candidate-appcast.xml`);
  }

  let stateObj;
  if (origin.state.exists) {
    let envObj;
    try {
      envObj = JSON.parse(origin.state.buf.toString("utf8"));
    } catch {
      die(`${channel}/channel-state.json is not valid JSON`);
    }
    if (!envObj || typeof envObj.payload !== "string" || typeof envObj.edSignature !== "string") {
      die(`${channel}/channel-state.json is missing signed envelope fields`);
    }
    const sigBuf = validateCanonicalBase64Bytes(envObj.edSignature, 64, "channel-state.json edSignature");
    const ok = crypto.verify(null, Buffer.from(envObj.payload, "utf8"), publicKeyObj, sigBuf);
    if (!ok) {
      die(`${channel}/channel-state.json Ed25519 signature verification failed`);
    }
    try {
      stateObj = JSON.parse(envObj.payload);
    } catch {
      die(`${channel}/channel-state.json payload is not valid JSON`);
    }
    if (stateObj.channel !== channel) {
      die(`channel-state.json channel mismatch (expected ${channel}, got ${stateObj.channel})`);
    }
    if (liveParsed) {
      const head = liveParsed.items[0];
      if (
        !stateObj.liveHead ||
        stateObj.liveHead.build !== head.build ||
        stateObj.liveHead.version !== head.version ||
        stateObj.liveHead.archiveUrl !== head.enclosureUrl ||
        stateObj.liveHead.archiveLength !== head.archiveLength ||
        stateObj.liveHead.archiveEdSignature !== head.archiveEdSignature
      ) {
        die(`${channel}/channel-state.json liveHead disagrees with verified ${channel}/appcast.xml`);
      }
    } else if (stateObj.liveHead !== null) {
      die(`${channel}/channel-state.json has liveHead but ${channel}/appcast.xml is missing`);
    }
  } else if (liveParsed) {
    const usedTags = {};
    const reservedBuilds = {};
    const liveHistory = [];
    for (const it of liveParsed.items) {
      const tag = `v${it.version}`;
      const rec = {
        tag,
        version: it.version,
        build: it.build,
        status: "live",
        archiveUrl: it.enclosureUrl,
        archiveLength: it.archiveLength,
        archiveEdSignature: it.archiveEdSignature,
        archiveSha256: null,
        minMacos: it.minMacos,
        pubDate: it.pubDate,
        releaseNotes: it.releaseNotes,
      };
      usedTags[tag] = { version: it.version, build: it.build, status: "live" };
      reservedBuilds[String(it.build)] = rec;
      liveHistory.push(rec);
    }
    stateObj = {
      schemaVersion: 1,
      channel,
      liveHead: liveHistory[0],
      usedTags,
      reservedBuilds,
      liveHistory,
      candidateHistory: [],
    };
  } else {
    stateObj = {
      schemaVersion: 1,
      channel,
      liveHead: null,
      usedTags: {},
      reservedBuilds: {},
      liveHistory: [],
      candidateHistory: [],
    };
  }

  return { origin, liveParsed, candParsed, stateObj };
}

function signState(stateObj, privateKeyObj, publicKeyObj) {
  const payload = JSON.stringify(stateObj);
  const sigB64 = crypto.sign(null, Buffer.from(payload, "utf8"), privateKeyObj).toString("base64");
  const ok = crypto.verify(null, Buffer.from(payload, "utf8"), publicKeyObj, Buffer.from(sigB64, "base64"));
  if (!ok) {
    die("self-verification of channel-state.json signature failed");
  }
  return Buffer.from(JSON.stringify({ payload, edSignature: sigB64 }, null, 2) + "\n", "utf8");
}

const cmd = process.argv[2];

if (cmd === "validate-config") {
  const [privFile, expectedPub, baseUrlRaw, allowLoopbackRaw, transitionRaw, channel, minMacos, maxMacos] =
    process.argv.slice(3);
  const allowLoopback = allowLoopbackRaw === "1";
  const kp = loadKeyPair(privFile, expectedPub);
  const baseU = validateUrl(baseUrlRaw, allowLoopback, "base URL");
  const normalizedBase = baseUrlRaw.replace(/\/+$/, "");
  parseVersionTuple(minMacos, "min-macos");
  parseVersionTuple(maxMacos, "max-macos");
  if (compareTuples(parseVersionTuple(minMacos, "min-macos"), parseVersionTuple(maxMacos, "max-macos")) > 0) {
    die(`min-macos (${minMacos}) cannot be greater than max-macos (${maxMacos})`);
  }
  let normalizedTransition = "";
  if (transitionRaw) {
    const transU = validateUrl(transitionRaw, allowLoopback, "transition feed URL");
    if (transU.origin === baseU.origin) {
      die("--transition-feed-url must point to a different host/origin than --base-url");
    }
    const requiredSuffix = `/${channel}/appcast.xml`;
    if (!transU.pathname.endsWith(requiredSuffix)) {
      die(`--transition-feed-url must target the same channel path ending in ${requiredSuffix}`);
    }
    normalizedTransition = transitionRaw;
  }
  function emitKv(obj) {
    for (const [k, v] of Object.entries(obj)) {
      const s = v === null || v === undefined ? "" : String(v);
      if (/[\r\n]/.test(s)) die(`internal: newline in output field ${k}`);
      process.stdout.write(`${k}=${s}\n`);
    }
  }
  emitKv({
    pubKeyB64: kp.pubB64,
    baseUrl: normalizedBase,
    baseIsLoopbackHttp: baseU.protocol === "http:" ? "1" : "0",
    transitionFeedUrl: normalizedTransition,
  });
} else if (cmd === "validate-plist") {
  const [
    plistXmlPath,
    channel,
    expectedPubKey,
    baseUrl,
    transitionFeedUrl,
    minMacos,
    maxMacos,
    allowLoopbackRaw,
  ] = process.argv.slice(3);
  const allowLoopback = allowLoopbackRaw === "1";
  const xml = fs.readFileSync(plistXmlPath, "utf8");
  const entries = parsePlistXml(xml);

  const bundleId = getPlistString(entries, "CFBundleIdentifier");
  if (bundleId !== "com.jasonweddington.voice-agent") {
    die(`unexpected CFBundleIdentifier: ${bundleId} (expected com.jasonweddington.voice-agent)`);
  }
  const shortVersion = getPlistString(entries, "CFBundleShortVersionString");
  if (!/^[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?$/.test(shortVersion)) {
    die(`invalid CFBundleShortVersionString: ${shortVersion}`);
  }
  const buildStr = getPlistString(entries, "CFBundleVersion");
  if (!/^[1-9][0-9]*$/.test(buildStr)) {
    die(`CFBundleVersion must be a positive base-10 integer, got: ${buildStr}`);
  }
  const executable = getPlistString(entries, "CFBundleExecutable");
  if (executable.includes("/") || executable.includes("..")) {
    die(`invalid CFBundleExecutable: ${executable}`);
  }
  const plistPubKey = getPlistString(entries, "SUPublicEDKey");
  validateCanonicalBase64Bytes(plistPubKey, 32, "Info.plist SUPublicEDKey");
  if (plistPubKey !== expectedPubKey) {
    die("bundle SUPublicEDKey does not match configured channel Ed25519 public key");
  }
  const verifyBeforeExtract = getPlistBool(entries, "SUVerifyUpdateBeforeExtraction");
  if (verifyBeforeExtract !== true) {
    die("Info.plist SUVerifyUpdateBeforeExtraction must be Boolean true");
  }
  const requireSignedFeed = getPlistBool(entries, "SURequireSignedFeed");
  if (requireSignedFeed !== true) {
    die("Info.plist SURequireSignedFeed must be Boolean true");
  }
  const plistFeedUrl = getPlistString(entries, "SUFeedURL");
  validateUrl(plistFeedUrl, allowLoopback, "Info.plist SUFeedURL");
  const expectedFeedUrl = transitionFeedUrl || `${baseUrl}/${channel}/appcast.xml`;
  if (plistFeedUrl !== expectedFeedUrl) {
    die(`bundle SUFeedURL (${plistFeedUrl}) does not match expected channel feed URL (${expectedFeedUrl})`);
  }
  const bundleMinMacos = getPlistString(entries, "LSMinimumSystemVersion");
  const actualTuple = parseVersionTuple(bundleMinMacos, "LSMinimumSystemVersion");
  const minTuple = parseVersionTuple(minMacos, "min-macos");
  const maxTuple = parseVersionTuple(maxMacos, "max-macos");
  if (compareTuples(actualTuple, minTuple) < 0 || compareTuples(actualTuple, maxTuple) > 0) {
    die(
      `unsupported LSMinimumSystemVersion ${bundleMinMacos} (supported range: ${minMacos}..${maxMacos})`
    );
  }
  process.stdout.write(
    `version=${shortVersion}\nbuild=${Number(buildStr)}\nexecutable=${executable}\nminMacos=${bundleMinMacos}\nfeedUrlInBundle=${plistFeedUrl}\n`
  );
} else if (cmd === "preflight-publish") {
  const [readStatePath, channel, privFile, expectedPub, version, buildStr, tagRaw, expectedLiveSha] =
    process.argv.slice(3);
  const kp = loadKeyPair(privFile, expectedPub);
  const { origin, stateObj } = loadAndVerifyOriginState(readStatePath, channel, kp.publicKeyObj, expectedLiveSha);
  const build = Number(buildStr);
  const tag = tagRaw || `v${version}`;
  if (/[\s\x00-\x1f\x7f]/.test(tag)) {
    die(`release tag must not contain whitespace: ${tag}`);
  }
  if (Object.prototype.hasOwnProperty.call(stateObj.usedTags, tag)) {
    const prev = stateObj.usedTags[tag];
    die(`release tag '${tag}' was already used in channel '${channel}' (version ${prev.version}, build ${prev.build})`);
  }
  if (stateObj.liveHead && build <= stateObj.liveHead.build) {
    die(
      `build ${build} must be strictly greater than live '${channel}' head build ${stateObj.liveHead.build}`
    );
  }
  if (Object.prototype.hasOwnProperty.call(stateObj.reservedBuilds, String(build))) {
    const prev = stateObj.reservedBuilds[String(build)];
    die(
      `build ${build} is already reserved in channel '${channel}' for release ${prev.version} (tag ${prev.tag}, status ${prev.status})`
    );
  }
  process.stdout.write(
    `tag=${tag}\nexpectedLiveSha256=${origin.live.sha256}\nexpectedStateSha256=${origin.state.sha256}\n`
  );
} else if (cmd === "sign-archive") {
  const [archivePath, privFile, expectedPub] = process.argv.slice(3);
  const kp = loadKeyPair(privFile, expectedPub);
  const buf = fs.readFileSync(archivePath);
  if (buf.length === 0) {
    die("archive file is empty");
  }
  const sha256 = sha256Hex(buf);
  const sigBuf = crypto.sign(null, buf, kp.privateKeyObj);
  const sigB64 = sigBuf.toString("base64");
  if (!crypto.verify(null, buf, kp.publicKeyObj, sigBuf)) {
    die("self-verification of archive Ed25519 signature failed");
  }
  process.stdout.write(
    `length=${buf.length}\nsha256=${sha256}\nedSignature=${sigB64}\n`
  );
} else if (cmd === "verify-served-archive") {
  const [downloadedPath, expectedLenStr, expectedSha, expectedSigB64, privFile, expectedPub] =
    process.argv.slice(3);
  const kp = loadKeyPair(privFile, expectedPub);
  const buf = fs.readFileSync(downloadedPath);
  const expectedLen = Number(expectedLenStr);
  if (buf.length !== expectedLen) {
    die(`served archive length mismatch (expected ${expectedLen}, got ${buf.length})`);
  }
  const actualSha = sha256Hex(buf);
  if (expectedSha && actualSha !== expectedSha) {
    die(`served archive SHA-256 mismatch (expected ${expectedSha}, got ${actualSha})`);
  }
  const sigBuf = validateCanonicalBase64Bytes(expectedSigB64, 64, "archive edSignature");
  if (!crypto.verify(null, buf, kp.publicKeyObj, sigBuf)) {
    die("served archive Ed25519 signature verification failed");
  }
  process.stdout.write(`verified=1\nsha256=${actualSha}\nlength=${buf.length}\n`);
} else if (cmd === "prepare-publish-commit") {
  const [
    readStatePath,
    channel,
    target,
    baseUrl,
    privFile,
    expectedPub,
    version,
    buildStr,
    tag,
    archiveRelPath,
    archiveUrl,
    archiveLenStr,
    archiveSha,
    archiveEdSig,
    minMacos,
    feedUrlInBundle,
    releaseNotesPath,
    expectedLiveSha,
    outPayloadPath,
  ] = process.argv.slice(3);
  const kp = loadKeyPair(privFile, expectedPub);
  const { origin, stateObj } = loadAndVerifyOriginState(readStatePath, channel, kp.publicKeyObj, expectedLiveSha);
  const build = Number(buildStr);
  const archiveLength = Number(archiveLenStr);
  const releaseNotes = releaseNotesPath ? fs.readFileSync(releaseNotesPath, "utf8") : null;
  const pubDate = new Date().toUTCString().replace("GMT", "+0000");

  const entry = {
    tag,
    version,
    build,
    status: target,
    archiveRelPath,
    archiveUrl,
    archiveSha256: archiveSha,
    archiveLength,
    archiveEdSignature: archiveEdSig,
    minMacos,
    feedUrlInBundle,
    pubDate,
    releaseNotes,
  };

  stateObj.usedTags[tag] = {
    version,
    build,
    status: target,
    archiveSha256: archiveSha,
  };
  stateObj.reservedBuilds[String(build)] = entry;

  let feedBuf;
  let feedFile;
  if (target === "live") {
    stateObj.liveHead = entry;
    const prevLive = (stateObj.liveHistory || []).filter((x) => x.build !== build);
    stateObj.liveHistory = [entry, ...prevLive].sort((a, b) => b.build - a.build);
    stateObj.candidateHistory = (stateObj.candidateHistory || []).filter((x) => x.build !== build);
    feedFile = "appcast.xml";
    feedBuf = buildSignedAppcast(
      channel,
      `${baseUrl}/${channel}/appcast.xml`,
      stateObj.liveHistory,
      kp.privateKeyObj,
      kp.publicKeyObj
    );
  } else {
    const prevCands = (stateObj.candidateHistory || []).filter((x) => x.build !== build);
    stateObj.candidateHistory = [entry, ...prevCands].sort((a, b) => b.build - a.build);
    feedFile = "candidate-appcast.xml";
    feedBuf = buildSignedAppcast(
      channel,
      `${baseUrl}/${channel}/candidate-appcast.xml`,
      stateObj.candidateHistory,
      kp.privateKeyObj,
      kp.publicKeyObj
    );
  }

  const stateBuf = signState(stateObj, kp.privateKeyObj, kp.publicKeyObj);
  fs.writeFileSync(outPayloadPath, `${feedBuf.toString("base64")}\n${stateBuf.toString("base64")}\n`, "utf8");
  process.stdout.write(
    `feedFile=${feedFile}\nexpectedLiveSha256=${origin.live.sha256}\nexpectedStateSha256=${origin.state.sha256}\nnewFeedSha256=${sha256Hex(feedBuf)}\n`
  );
} else if (cmd === "select-promote-candidate") {
  const [readStatePath, channel, privFile, expectedPub, releaseSel, verSel, buildSel, expectedLiveSha] =
    process.argv.slice(3);
  const kp = loadKeyPair(privFile, expectedPub);
  const { origin, candParsed, stateObj } = loadAndVerifyOriginState(
    readStatePath,
    channel,
    kp.publicKeyObj,
    expectedLiveSha
  );
  if (!candParsed) {
    die(`${channel}/candidate-appcast.xml does not exist on origin`);
  }
  let wantVer = verSel || "";
  let wantBuild = buildSel ? Number(buildSel) : null;
  if (releaseSel) {
    const rm = releaseSel.match(/^(.+)-b([1-9][0-9]*)$/);
    if (!rm) {
      die(`--release must have format <version>-b<build>, got: ${releaseSel}`);
    }
    if (wantVer && wantVer !== rm[1]) {
      die("--release version conflicts with --version");
    }
    if (wantBuild !== null && wantBuild !== Number(rm[2])) {
      die("--release build conflicts with --build");
    }
    wantVer = rm[1];
    wantBuild = Number(rm[2]);
  }
  let chosen = null;
  for (const it of candParsed.items) {
    if (wantVer && it.version !== wantVer) continue;
    if (wantBuild !== null && it.build !== wantBuild) continue;
    chosen = it;
    break;
  }
  if (!chosen) {
    die(`no matching candidate found in verified ${channel}/candidate-appcast.xml`);
  }
  const reserved = stateObj.reservedBuilds[String(chosen.build)];
  if (!reserved) {
    die(`candidate build ${chosen.build} is not recorded in verified ${channel}/channel-state.json`);
  }
  if (reserved.status !== "candidate") {
    die(`release build ${chosen.build} in channel '${channel}' is not a promotable candidate (status: ${reserved.status})`);
  }
  if (
    reserved.version !== chosen.version ||
    reserved.archiveUrl !== chosen.enclosureUrl ||
    reserved.archiveLength !== chosen.archiveLength ||
    reserved.archiveEdSignature !== chosen.archiveEdSignature
  ) {
    die(`candidate build ${chosen.build} metadata disagrees between candidate-appcast.xml and channel-state.json`);
  }
  if (stateObj.liveHead && chosen.build <= stateObj.liveHead.build) {
    die(
      `candidate build ${chosen.build} is not strictly greater than live '${channel}' head build ${stateObj.liveHead.build}`
    );
  }
  process.stdout.write(
    `version=${reserved.version}\nbuild=${reserved.build}\ntag=${reserved.tag}\narchiveUrl=${reserved.archiveUrl}\narchiveLength=${reserved.archiveLength}\narchiveSha256=${reserved.archiveSha256 || ""}\narchiveEdSignature=${reserved.archiveEdSignature}\nexpectedLiveSha256=${origin.live.sha256}\nexpectedStateSha256=${origin.state.sha256}\n`
  );
} else if (cmd === "prepare-promote-commit") {
  const [
    readStatePath,
    channel,
    baseUrl,
    privFile,
    expectedPub,
    buildStr,
    verifiedSha256,
    expectedLiveSha,
    outPayloadPath,
  ] = process.argv.slice(3);
  const kp = loadKeyPair(privFile, expectedPub);
  const { origin, stateObj } = loadAndVerifyOriginState(readStatePath, channel, kp.publicKeyObj, expectedLiveSha);
  const build = Number(buildStr);
  const reserved = stateObj.reservedBuilds[String(build)];
  if (!reserved || reserved.status !== "candidate") {
    die(`candidate build ${build} is no longer promotable`);
  }
  if (stateObj.liveHead && build <= stateObj.liveHead.build) {
    die(`candidate build ${build} is not strictly greater than live head build ${stateObj.liveHead.build}`);
  }
  const liveEntry = Object.assign({}, reserved, {
    status: "live",
    archiveSha256: verifiedSha256 || reserved.archiveSha256,
  });
  stateObj.reservedBuilds[String(build)] = liveEntry;
  stateObj.usedTags[liveEntry.tag] = {
    version: liveEntry.version,
    build: liveEntry.build,
    status: "live",
    archiveSha256: liveEntry.archiveSha256,
  };
  stateObj.liveHead = liveEntry;
  const prevLive = (stateObj.liveHistory || []).filter((x) => x.build !== build);
  stateObj.liveHistory = [liveEntry, ...prevLive].sort((a, b) => b.build - a.build);
  stateObj.candidateHistory = (stateObj.candidateHistory || []).filter((x) => x.build !== build);

  const feedBuf = buildSignedAppcast(
    channel,
    `${baseUrl}/${channel}/appcast.xml`,
    stateObj.liveHistory,
    kp.privateKeyObj,
    kp.publicKeyObj
  );
  const stateBuf = signState(stateObj, kp.privateKeyObj, kp.publicKeyObj);
  fs.writeFileSync(outPayloadPath, `${feedBuf.toString("base64")}\n${stateBuf.toString("base64")}\n`, "utf8");
  process.stdout.write(
    `feedFile=appcast.xml\nexpectedLiveSha256=${origin.live.sha256}\nexpectedStateSha256=${origin.state.sha256}\nnewFeedSha256=${sha256Hex(feedBuf)}\n`
  );
} else {
  die(`unknown internal command: ${cmd}`);
}
JS

# Helper: read KEY=VALUE output lines without spawning extra subshells.
kv_get() {
  local text=$1
  local target_key=$2
  local line=""
  _kv_val=""
  while IFS= read -r line || [ -n "$line" ]; do
    case "$line" in
      "${target_key}="*)
        _kv_val=${line#"${target_key}="}
        return 0
        ;;
    esac
  done <<< "$text"
  return 0
}

# Validate key pair, base URL, macOS bounds, and optional transition URL before any origin/bundle work.
cfg_kv=$(node "$core_js" validate-config \
  "$channel_priv_key_file" \
  "$channel_pub_key" \
  "$base_url" \
  "$cli_allow_loopback_http" \
  "$cli_transition_feed_url" \
  "$channel" \
  "$min_macos" \
  "$max_macos")

kv_get "$cfg_kv" pubKeyB64; derived_pub_key=$_kv_val
kv_get "$cfg_kv" baseUrl; base_url=$_kv_val
kv_get "$cfg_kv" baseIsLoopbackHttp; base_is_loopback_http=$_kv_val
kv_get "$cfg_kv" transitionFeedUrl; transition_feed_url=$_kv_val

curl_fetch_archive() {
  local url=$1
  local dest=$2
  if [ "$cli_allow_loopback_http" -eq 1 ] && [ "$base_is_loopback_http" -eq 1 ]; then
    curl --fail --silent --show-error --location \
      --proto '=http,https' \
      --output "$dest" \
      "$url"
  else
    curl --fail --silent --show-error --location \
      --proto '=https' --tlsv1.2 \
      --output "$dest" \
      "$url"
  fi
}

# =============================================================================
# Helper: verify codesign display metadata, nested Sparkle targets, staple,
# Gatekeeper, and Mach-O architecture on a verified app bundle
# =============================================================================
verify_app_bundle_security() {
  local app_path=$1
  local exec_name=$2

  local fw="$app_path/Contents/Frameworks/Sparkle.framework"
  local ver="$fw/Versions/B"
  local installer_xpc="$ver/XPCServices/Installer.xpc"
  local downloader_xpc="$ver/XPCServices/Downloader.xpc"
  local autoupdate_bin="$ver/Autoupdate"
  local updater_app="$ver/Updater.app"
  local sparkle_bin="$ver/Sparkle"
  local main_exec="$app_path/Contents/MacOS/$exec_name"

  if [ ! -f "$main_exec" ] || [ -L "$main_exec" ]; then
    echo "error: app executable is missing: $main_exec" >&2
    return 1
  fi
  if [ ! -d "$fw" ] || [ -L "$fw" ] || \
     [ ! -d "$installer_xpc" ] || [ -L "$installer_xpc" ] || \
     [ ! -d "$downloader_xpc" ] || [ -L "$downloader_xpc" ] || \
     [ ! -f "$autoupdate_bin" ] || [ -L "$autoupdate_bin" ] || \
     [ ! -d "$updater_app" ] || [ -L "$updater_app" ] || \
     [ ! -f "$sparkle_bin" ] || [ -L "$sparkle_bin" ]; then
    echo "error: Sparkle.framework or required Versions/B nested target is missing in $app_path" >&2
    return 1
  fi
  if [ ! -L "$fw/Versions/Current" ] || [ "$(readlink "$fw/Versions/Current")" != "B" ]; then
    echo "error: Sparkle.framework/Versions/Current symlink is missing or does not point to B" >&2
    return 1
  fi

  # Verify executable architectures via lipo -archs.
  local main_archs=""
  local fw_archs=""
  if ! main_archs=$(lipo -archs "$main_exec"); then
    echo "error: lipo -archs failed for $main_exec" >&2
    return 1
  fi
  if ! fw_archs=$(lipo -archs "$sparkle_bin"); then
    echo "error: lipo -archs failed for $sparkle_bin" >&2
    return 1
  fi
  local req=""
  for req in $required_arch; do
    case " $main_archs " in
      *" $req "*) ;;
      *)
        echo "error: app executable architecture mismatch (required '$req', found '$main_archs')" >&2
        return 1
        ;;
    esac
    case " $fw_archs " in
      *" $req "*) ;;
      *)
        echo "error: Sparkle.framework architecture mismatch (required '$req', found '$fw_archs')" >&2
        return 1
        ;;
    esac
  done

  # Strictly verify each nested Sparkle target and then the outer app bundle.
  codesign --verify --strict --verbose=4 "$installer_xpc"
  codesign --verify --strict --verbose=4 "$downloader_xpc"
  codesign --verify --strict --verbose=4 "$autoupdate_bin"
  codesign --verify --strict --verbose=4 "$updater_app"
  codesign --verify --strict --verbose=4 "$fw"
  codesign --verify --deep --strict --verbose=4 "$app_path"

  # Inspect outer codesign metadata (codesign --display writes to stderr).
  local display_out=""
  if ! display_out=$(codesign --display --verbose=4 "$app_path" 2>&1); then
    echo "error: codesign --display failed for $app_path" >&2
    return 1
  fi

  local identifier_val=""
  local first_authority=""
  local saw_authority=0
  local saw_dev_id_ca=0
  local saw_apple_root=0
  local has_runtime_flag=0
  local timestamp_val=""
  local saw_timestamp=0
  local team_id_val=""
  local saw_team_id=0
  local line=""

  while IFS= read -r line; do
    line=${line%$'\r'}
    case "$line" in
      Identifier=*)
        identifier_val=${line#Identifier=}
        ;;
      Authority=*)
        local auth_val=${line#Authority=}
        if [ "$saw_authority" -eq 0 ]; then
          first_authority=$auth_val
          saw_authority=1
        fi
        case "$auth_val" in
          "Developer ID Certification Authority"*) saw_dev_id_ca=1 ;;
          "Apple Root CA") saw_apple_root=1 ;;
        esac
        ;;
      "CodeDirectory "*)
        case "$line" in
          *" flags=0x"*)
            local after_flags=${line#*" flags=0x"}
            local hex_flags=""
            local i=0
            local len=${#after_flags}
            local ch=""
            while [ "$i" -lt "$len" ]; do
              ch=${after_flags:$i:1}
              case "$ch" in
                [0123456789ABCDEFabcdef])
                  hex_flags="${hex_flags}${ch}"
                  i=$((i + 1))
                  ;;
                *) break ;;
              esac
            done
            if [ -n "$hex_flags" ] && [ "${#hex_flags}" -le 15 ]; then
              if [ "$(( (16#$hex_flags) & 16#10000 ))" -ne 0 ]; then
                has_runtime_flag=1
              fi
            fi
            ;;
        esac
        ;;
      Timestamp=*)
        if [ "$saw_timestamp" -eq 0 ]; then
          timestamp_val=${line#Timestamp=}
          saw_timestamp=1
        fi
        ;;
      TeamIdentifier=*)
        if [ "$saw_team_id" -eq 0 ]; then
          team_id_val=${line#TeamIdentifier=}
          saw_team_id=1
        fi
        ;;
    esac
  done <<< "$display_out"

  if [ "$identifier_val" != "com.jasonweddington.voice-agent" ]; then
    echo "error: signed Identifier ($identifier_val) does not match com.jasonweddington.voice-agent" >&2
    return 1
  fi
  if [ "$saw_authority" -eq 0 ]; then
    echo "error: codesign --display is missing Authority" >&2
    return 1
  fi
  case "$first_authority" in
    "Developer ID Application: "?*) ;;
    *)
      echo "error: signature Authority is not Developer ID Application: $first_authority" >&2
      return 1
      ;;
  esac
  if [ -n "$expected_sign_identity" ] && [ "$first_authority" != "$expected_sign_identity" ]; then
    echo "error: signature Authority ($first_authority) does not match VOICE_AGENT_SIGN_IDENTITY ($expected_sign_identity)" >&2
    return 1
  fi
  if [ "$saw_dev_id_ca" -eq 0 ] || [ "$saw_apple_root" -eq 0 ]; then
    echo "error: signature is missing Apple Developer ID certificate chain" >&2
    return 1
  fi
  if [ "$has_runtime_flag" -eq 0 ]; then
    echo "error: signature is missing hardened runtime flag (0x10000)" >&2
    return 1
  fi
  _trim_ws "$timestamp_val"
  if [ "$saw_timestamp" -eq 0 ] || [ -z "$_trimmed" ]; then
    echo "error: signature is missing a secure timestamp" >&2
    return 1
  fi
  case "$_trimmed" in
    [Nn][Oo][Nn][Ee])
      echo "error: signature is missing a secure timestamp" >&2
      return 1
      ;;
  esac
  if [ "$saw_team_id" -eq 0 ] || ! _is_valid_team_id "$team_id_val"; then
    echo "error: signature is missing a valid TeamIdentifier" >&2
    return 1
  fi
  if [ "$team_id_val" != "$team_id" ]; then
    echo "error: signature TeamIdentifier ($team_id_val) does not match expected Team ID ($team_id)" >&2
    return 1
  fi

  # Verify notarization staple and Gatekeeper assessment.
  xcrun stapler validate "$app_path"
  spctl --assess -vvv --type execute "$app_path"
  return 0
}

# =============================================================================
# Subcommand: publish
# =============================================================================
if [ "$subcommand" = "publish" ]; then
  app_to_verify=""
  final_archive=""

  if [ -n "$cli_app" ]; then
    _resolve_local_path "$cli_app"
    app_to_verify=$_resolved
    if [ ! -d "$app_to_verify" ] || [ -L "$app_to_verify" ]; then
      echo "error: --app must be an existing .app bundle directory (not a symlink): $cli_app" >&2
      exit 1
    fi
    case "$app_to_verify" in
      *.app) ;;
      *)
        echo "error: --app path must end with .app: $cli_app" >&2
        exit 1
        ;;
    esac
  else
    _resolve_local_path "$cli_archive"
    final_archive=$_resolved
    if [ ! -f "$final_archive" ] || [ -L "$final_archive" ] || [ ! -r "$final_archive" ]; then
      echo "error: --archive must be a readable regular file (not a symlink): $cli_archive" >&2
      exit 1
    fi
    extract_in="$work_tmp/input-extract"
    mkdir -p "$extract_in"
    ditto -x -k "$final_archive" "$extract_in"
    app_to_verify="$extract_in/Voice Agent.app"
    if [ ! -d "$app_to_verify" ] || [ -L "$app_to_verify" ]; then
      echo "error: input archive did not extract Voice Agent.app" >&2
      exit 1
    fi
  fi

  info_plist="$app_to_verify/Contents/Info.plist"
  if [ ! -f "$info_plist" ] || [ ! -r "$info_plist" ]; then
    echo "error: app Info.plist is missing or unreadable: $info_plist" >&2
    exit 1
  fi

  plist_xml="$work_tmp/info.xml"
  plutil -convert xml1 -o - -- "$info_plist" > "$plist_xml"

  bundle_meta=$(node "$core_js" validate-plist \
    "$plist_xml" \
    "$channel" \
    "$derived_pub_key" \
    "$base_url" \
    "$transition_feed_url" \
    "$min_macos" \
    "$max_macos" \
    "$cli_allow_loopback_http")

  kv_get "$bundle_meta" version; rel_version=$_kv_val
  kv_get "$bundle_meta" build; rel_build=$_kv_val
  kv_get "$bundle_meta" executable; rel_exec=$_kv_val
  kv_get "$bundle_meta" minMacos; rel_min_macos=$_kv_val
  kv_get "$bundle_meta" feedUrlInBundle; rel_feed_in_bundle=$_kv_val

  # Verify codesign, Team ID, nested Sparkle targets, stapler, Gatekeeper, and arch BEFORE any origin upload.
  verify_app_bundle_security "$app_to_verify" "$rel_exec"

  # Read and cryptographically verify existing origin state BEFORE archiving/uploading.
  read_state_out="$work_tmp/origin-state.txt"
  read_cmd=$(build_origin_read_state_cmd)
  origin_exec "$read_cmd" > "$read_state_out"

  preflight_meta=$(node "$core_js" preflight-publish \
    "$read_state_out" \
    "$channel" \
    "$channel_priv_key_file" \
    "$derived_pub_key" \
    "$rel_version" \
    "$rel_build" \
    "$cli_tag" \
    "$cli_expected_live_sha256")

  kv_get "$preflight_meta" tag; rel_tag=$_kv_val

  archive_filename="Voice-Agent-${rel_version}-b${rel_build}.zip"
  rel_dir="releases/${rel_version}-b${rel_build}"
  archive_rel_path="${channel}/${rel_dir}/${archive_filename}"
  archive_url="${base_url}/${archive_rel_path}"

  if [ -z "$final_archive" ]; then
    final_archive="$work_tmp/$archive_filename"
    ditto -c -k --keepParent "$app_to_verify" "$final_archive"
    if [ ! -f "$final_archive" ]; then
      echo "error: failed to archive app bundle to $final_archive" >&2
      exit 1
    fi
    # Round-trip check staged archive before signing/uploading.
    rt_dir="$work_tmp/roundtrip"
    mkdir -p "$rt_dir"
    ditto -x -k "$final_archive" "$rt_dir"
    rt_app="$rt_dir/$(basename "$app_to_verify")"
    if [ ! -d "$rt_app" ]; then
      echo "error: round-trip archive extract did not contain $(basename "$app_to_verify")" >&2
      exit 1
    fi
    codesign --verify --deep --strict "$rt_app"
    xcrun stapler validate "$rt_app"
  fi

  # Ed25519 sign exact archive bytes.
  sig_meta=$(node "$core_js" sign-archive "$final_archive" "$channel_priv_key_file" "$derived_pub_key")
  kv_get "$sig_meta" length; archive_len=$_kv_val
  kv_get "$sig_meta" sha256; archive_sha=$_kv_val
  kv_get "$sig_meta" edSignature; archive_ed_sig=$_kv_val

  # Upload immutable archive first (never touches appcast if interrupted or mismatched).
  upload_cmd=$(build_origin_upload_archive_cmd "$rel_dir" "$archive_filename" "$archive_len" "$archive_sha")
  origin_exec "$upload_cmd" < "$final_archive"

  # Verify the exact served bytes from the public origin URL before advancing any appcast.
  served_archive="$work_tmp/served-archive.zip"
  curl_fetch_archive "$archive_url" "$served_archive"
  node "$core_js" verify-served-archive \
    "$served_archive" \
    "$archive_len" \
    "$archive_sha" \
    "$archive_ed_sig" \
    "$channel_priv_key_file" \
    "$derived_pub_key" >/dev/null

  # Prepare release notes file if inline text was provided.
  notes_path=""
  if [ "$cli_release_notes_set" -eq 1 ]; then
    notes_path="$work_tmp/release-notes.txt"
    printf '%s' "$cli_release_notes" > "$notes_path"
  elif [ -n "$cli_release_notes_file" ]; then
    notes_path=$cli_release_notes_file
  fi

  # Build signed Sparkle 2.10.1 appcast and signed channel-state.json, then commit under lock + CAS.
  commit_payload="$work_tmp/commit-payload.b64"
  commit_meta=$(node "$core_js" prepare-publish-commit \
    "$read_state_out" \
    "$channel" \
    "$cli_target" \
    "$base_url" \
    "$channel_priv_key_file" \
    "$derived_pub_key" \
    "$rel_version" \
    "$rel_build" \
    "$rel_tag" \
    "$archive_rel_path" \
    "$archive_url" \
    "$archive_len" \
    "$archive_sha" \
    "$archive_ed_sig" \
    "$rel_min_macos" \
    "$rel_feed_in_bundle" \
    "$notes_path" \
    "$cli_expected_live_sha256" \
    "$commit_payload")

  kv_get "$commit_meta" feedFile; feed_file=$_kv_val
  kv_get "$commit_meta" expectedLiveSha256; exp_live_sha=$_kv_val
  kv_get "$commit_meta" expectedStateSha256; exp_state_sha=$_kv_val
  kv_get "$commit_meta" newFeedSha256; new_feed_sha=$_kv_val

  commit_cmd=$(build_origin_commit_feed_cmd "$feed_file" "$exp_live_sha" "$exp_state_sha" "$lock_timeout" "publish-${cli_target}-${rel_version}-b${rel_build}")
  origin_exec "$commit_cmd" < "$commit_payload"

  echo "published channel=$channel target=$cli_target version=$rel_version build=$rel_build tag=$rel_tag archive_sha256=$archive_sha feed=$feed_file feed_sha256=$new_feed_sha"
  exit 0
fi

# =============================================================================
# Subcommand: promote (advance live from verified candidate using identical served archive)
# =============================================================================
if [ "$subcommand" = "promote" ]; then
  read_state_out="$work_tmp/origin-state.txt"
  read_cmd=$(build_origin_read_state_cmd)
  origin_exec "$read_cmd" > "$read_state_out"

  cand_meta=$(node "$core_js" select-promote-candidate \
    "$read_state_out" \
    "$channel" \
    "$channel_priv_key_file" \
    "$derived_pub_key" \
    "$cli_release" \
    "$cli_version" \
    "$cli_build" \
    "$cli_expected_live_sha256")

  kv_get "$cand_meta" version; cand_version=$_kv_val
  kv_get "$cand_meta" build; cand_build=$_kv_val
  kv_get "$cand_meta" tag; cand_tag=$_kv_val
  kv_get "$cand_meta" archiveUrl; cand_archive_url=$_kv_val
  kv_get "$cand_meta" archiveLength; cand_archive_len=$_kv_val
  kv_get "$cand_meta" archiveSha256; cand_archive_sha=$_kv_val
  kv_get "$cand_meta" archiveEdSignature; cand_archive_sig=$_kv_val

  # Re-verify the IDENTICAL immutable archive already served by the origin (never re-uploaded).
  served_archive="$work_tmp/promoted-served-archive.zip"
  curl_fetch_archive "$cand_archive_url" "$served_archive"
  verified_meta=$(node "$core_js" verify-served-archive \
    "$served_archive" \
    "$cand_archive_len" \
    "$cand_archive_sha" \
    "$cand_archive_sig" \
    "$channel_priv_key_file" \
    "$derived_pub_key")
  kv_get "$verified_meta" sha256; verified_sha=$_kv_val

  commit_payload="$work_tmp/promote-payload.b64"
  commit_meta=$(node "$core_js" prepare-promote-commit \
    "$read_state_out" \
    "$channel" \
    "$base_url" \
    "$channel_priv_key_file" \
    "$derived_pub_key" \
    "$cand_build" \
    "$verified_sha" \
    "$cli_expected_live_sha256" \
    "$commit_payload")

  kv_get "$commit_meta" feedFile; feed_file=$_kv_val
  kv_get "$commit_meta" expectedLiveSha256; exp_live_sha=$_kv_val
  kv_get "$commit_meta" expectedStateSha256; exp_state_sha=$_kv_val
  kv_get "$commit_meta" newFeedSha256; new_feed_sha=$_kv_val

  commit_cmd=$(build_origin_commit_feed_cmd "$feed_file" "$exp_live_sha" "$exp_state_sha" "$lock_timeout" "promote-${cand_version}-b${cand_build}")
  origin_exec "$commit_cmd" < "$commit_payload"

  echo "promoted channel=$channel version=$cand_version build=$cand_build tag=$cand_tag archive_sha256=$verified_sha feed=$feed_file feed_sha256=$new_feed_sha"
  exit 0
fi
