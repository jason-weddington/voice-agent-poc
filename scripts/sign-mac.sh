#!/usr/bin/env bash
# Private macOS Developer ID signing and notarization helper for scripts/install.sh.
# Sourced directly by scripts/install.sh; compatible with macOS Bash 3.2.
{ set +x +v; } 2>/dev/null

_voice_agent_sign_mode=""
_voice_agent_sign_identity=""
_voice_agent_sign_team_id=""
_voice_agent_sign_keychain=""
_voice_agent_sign_keychain_password=""
_voice_agent_notary_keychain=""
_voice_agent_notary_profile=""
_voice_agent_effective_sign_mode="adhoc"
_voice_agent_update_build_number=""
_voice_agent_update_feed_url=""
_voice_agent_update_public_ed_key=""
_voice_agent_sparkle_archive=""
_voice_agent_updater_requested=0
_voice_agent_sparkle_archive_set=0

_voice_agent_sign_is_valid_key() {
  case "$1" in
    "") return 1 ;;
    [0123456789]*) return 1 ;;
    *[!ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_]*) return 1 ;;
    *) return 0 ;;
  esac
}

_voice_agent_sign_is_valid_team_id() {
  if [ "${#1}" -ne 10 ]; then
    return 1
  fi
  case "$1" in
    *[!ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789]*) return 1 ;;
    *) return 0 ;;
  esac
}

_voice_agent_sign_is_valid_hex40() {
  if [ "${#1}" -ne 40 ]; then
    return 1
  fi
  case "$1" in
    *[!0123456789ABCDEFabcdef]*) return 1 ;;
    *) return 0 ;;
  esac
}

_voice_agent_sign_trim_ws() {
  local s=$1
  while [ "${s# }" != "$s" ] || [ "${s#	}" != "$s" ]; do
    s=${s#[ 	]}
  done
  while [ "${s% }" != "$s" ] || [ "${s%	}" != "$s" ]; do
    s=${s%[ 	]}
  done
  _voice_agent_trimmed=$s
}

_voice_agent_sign_expand_keychain_path() {
  local p=$1
  case "$p" in
    "~/"*)
      if [ -z "${HOME:-}" ]; then
        echo "error: HOME must be set to expand ~/ in keychain path" >&2
        return 1
      fi
      _voice_agent_expanded="${HOME%/}/${p#"~/"}"
      ;;
    *)
      _voice_agent_expanded=$p
      ;;
  esac
  return 0
}

# Load and validate signing/notarization configuration before building.
# Usage: voice_agent_sign_preflight <notarize_flag:0|1> <entitlements_path> <caller_pwd>
voice_agent_sign_preflight() {
  { set +x +v; } 2>/dev/null
  local notarize_requested=${1:-0}
  local entitlements_path=${2:-}
  local caller_pwd=${3:-$PWD}

  _voice_agent_sign_mode=""
  _voice_agent_sign_identity=""
  _voice_agent_sign_team_id=""
  _voice_agent_sign_keychain=""
  _voice_agent_sign_keychain_password=""
  _voice_agent_notary_keychain=""
  _voice_agent_notary_profile=""
  _voice_agent_effective_sign_mode="adhoc"
  _voice_agent_update_build_number=""
  _voice_agent_update_feed_url=""
  _voice_agent_update_public_ed_key=""
  _voice_agent_sparkle_archive=""
  _voice_agent_updater_requested=0
  _voice_agent_sparkle_archive_set=0

  # Snapshot process environment presence (including explicitly empty values).
  local env_mode_set=0 env_mode_val=""
  local env_identity_set=0 env_identity_val=""
  local env_team_set=0 env_team_val=""
  local env_keychain_set=0 env_keychain_val=""
  local env_password_set=0 env_password_val=""
  local env_notary_keychain_set=0 env_notary_keychain_val=""
  local env_notary_profile_set=0 env_notary_profile_val=""
  local env_update_build_number_set=0 env_update_build_number_val=""
  local env_update_feed_url_set=0 env_update_feed_url_val=""
  local env_update_public_ed_key_set=0 env_update_public_ed_key_val=""
  local env_sparkle_archive_set=0 env_sparkle_archive_val=""

  if [ -n "${VOICE_AGENT_SIGN_MODE+x}" ]; then
    env_mode_set=1
    env_mode_val=$VOICE_AGENT_SIGN_MODE
  fi
  if [ -n "${VOICE_AGENT_SIGN_IDENTITY+x}" ]; then
    env_identity_set=1
    env_identity_val=$VOICE_AGENT_SIGN_IDENTITY
  fi
  if [ -n "${VOICE_AGENT_SIGN_TEAM_ID+x}" ]; then
    env_team_set=1
    env_team_val=$VOICE_AGENT_SIGN_TEAM_ID
  fi
  if [ -n "${VOICE_AGENT_SIGN_KEYCHAIN+x}" ]; then
    env_keychain_set=1
    env_keychain_val=$VOICE_AGENT_SIGN_KEYCHAIN
  fi
  if [ -n "${VOICE_AGENT_SIGN_KEYCHAIN_PASSWORD+x}" ]; then
    env_password_set=1
    env_password_val=$VOICE_AGENT_SIGN_KEYCHAIN_PASSWORD
  fi
  if [ -n "${VOICE_AGENT_NOTARY_KEYCHAIN+x}" ]; then
    env_notary_keychain_set=1
    env_notary_keychain_val=$VOICE_AGENT_NOTARY_KEYCHAIN
  fi
  if [ -n "${VOICE_AGENT_NOTARY_KEYCHAIN_PROFILE+x}" ]; then
    env_notary_profile_set=1
    env_notary_profile_val=$VOICE_AGENT_NOTARY_KEYCHAIN_PROFILE
  fi
  if [ -n "${VOICE_AGENT_UPDATE_BUILD_NUMBER+x}" ]; then
    env_update_build_number_set=1
    env_update_build_number_val=$VOICE_AGENT_UPDATE_BUILD_NUMBER
  fi
  if [ -n "${VOICE_AGENT_UPDATE_FEED_URL+x}" ]; then
    env_update_feed_url_set=1
    env_update_feed_url_val=$VOICE_AGENT_UPDATE_FEED_URL
  fi
  if [ -n "${VOICE_AGENT_UPDATE_PUBLIC_ED_KEY+x}" ]; then
    env_update_public_ed_key_set=1
    env_update_public_ed_key_val=$VOICE_AGENT_UPDATE_PUBLIC_ED_KEY
  fi
  if [ -n "${VOICE_AGENT_SPARKLE_ARCHIVE+x}" ]; then
    env_sparkle_archive_set=1
    env_sparkle_archive_val=$VOICE_AGENT_SPARKLE_ARCHIVE
  fi

  # Remove password from the exported process environment so no unrelated child
  # process (pnpm, cargo, node, codesign, xcrun, spctl, ditto) ever inherits it.
  unset VOICE_AGENT_SIGN_KEYCHAIN_PASSWORD

  # Determine signing env file (VOICE_AGENT_SIGN_ENV is environment-only).
  local sign_env_file=""
  local env_file_explicit=0
  local default_file_exists=0

  if [ -n "${VOICE_AGENT_SIGN_ENV+x}" ]; then
    env_file_explicit=1
    if [ -z "$VOICE_AGENT_SIGN_ENV" ]; then
      echo "error: VOICE_AGENT_SIGN_ENV is set but empty" >&2
      return 1
    fi
    sign_env_file=$VOICE_AGENT_SIGN_ENV
    case "$sign_env_file" in
      /*) ;;
      *) sign_env_file="$caller_pwd/$sign_env_file" ;;
    esac
    if [ ! -f "$sign_env_file" ] || [ ! -r "$sign_env_file" ]; then
      echo "error: signing env file is not readable: $VOICE_AGENT_SIGN_ENV" >&2
      return 1
    fi
  elif [ -n "${HOME:-}" ]; then
    local default_env_file="${HOME%/}/.config/voice-agent/signing.env"
    if [ -e "$default_env_file" ] || [ -L "$default_env_file" ]; then
      default_file_exists=1
      if [ ! -f "$default_env_file" ] || [ ! -r "$default_env_file" ]; then
        echo "error: default signing env file is not readable: $default_env_file" >&2
        return 1
      fi
      sign_env_file=$default_env_file
    fi
  fi

  local file_mode_val=""
  local file_identity_set=0 file_identity_val=""
  local file_team_val=""
  local file_keychain_val=""
  local file_password_val=""
  local file_notary_keychain_val=""
  local file_notary_profile_val=""
  local file_update_build_number_set=0 file_update_build_number_val=""
  local file_update_feed_url_set=0 file_update_feed_url_val=""
  local file_update_public_ed_key_set=0 file_update_public_ed_key_val=""
  local file_sparkle_archive_set=0 file_sparkle_archive_val=""

  if [ -n "$sign_env_file" ]; then
    local line_no=0
    local line=""
    local trimmed=""
    local key=""
    local val=""
    while IFS= read -r line || [ -n "$line" ]; do
      line_no=$((line_no + 1))
      line=${line%$'\r'}
      _voice_agent_sign_trim_ws "$line"
      trimmed=$_voice_agent_trimmed
      if [ -z "$trimmed" ] || [ "${trimmed#\#}" != "$trimmed" ]; then
        continue
      fi
      case "$line" in
        *=*) ;;
        *)
          echo "error: malformed assignment in signing env file at line $line_no" >&2
          return 1
          ;;
      esac
      key=${line%%=*}
      val=${line#*=}
      if ! _voice_agent_sign_is_valid_key "$key"; then
        echo "error: malformed assignment in signing env file at line $line_no" >&2
        return 1
      fi
      case "$key" in
        VOICE_AGENT_SIGN_MODE)
          file_mode_val=$val
          ;;
        VOICE_AGENT_SIGN_IDENTITY)
          file_identity_set=1
          file_identity_val=$val
          ;;
        VOICE_AGENT_SIGN_TEAM_ID)
          file_team_val=$val
          ;;
        VOICE_AGENT_SIGN_KEYCHAIN)
          file_keychain_val=$val
          ;;
        VOICE_AGENT_SIGN_KEYCHAIN_PASSWORD)
          file_password_val=$val
          ;;
        VOICE_AGENT_NOTARY_KEYCHAIN)
          file_notary_keychain_val=$val
          ;;
        VOICE_AGENT_NOTARY_KEYCHAIN_PROFILE)
          file_notary_profile_val=$val
          ;;
        VOICE_AGENT_UPDATE_BUILD_NUMBER)
          file_update_build_number_set=1
          file_update_build_number_val=$val
          ;;
        VOICE_AGENT_UPDATE_FEED_URL)
          file_update_feed_url_set=1
          file_update_feed_url_val=$val
          ;;
        VOICE_AGENT_UPDATE_PUBLIC_ED_KEY)
          file_update_public_ed_key_set=1
          file_update_public_ed_key_val=$val
          ;;
        VOICE_AGENT_SPARKLE_ARCHIVE)
          file_sparkle_archive_set=1
          file_sparkle_archive_val=$val
          ;;
        *)
          # Ignore unknown well-formed keys (including VOICE_AGENT_SIGN_ENV).
          ;;
      esac
    done < "$sign_env_file"
  fi

  # Apply precedence: process env wins over file even when explicitly empty.
  if [ "$env_mode_set" -eq 1 ]; then
    _voice_agent_sign_mode=$env_mode_val
  else
    _voice_agent_sign_mode=$file_mode_val
  fi

  if [ "$env_identity_set" -eq 1 ]; then
    _voice_agent_sign_identity=$env_identity_val
  else
    _voice_agent_sign_identity=$file_identity_val
  fi

  if [ "$env_team_set" -eq 1 ]; then
    _voice_agent_sign_team_id=$env_team_val
  else
    _voice_agent_sign_team_id=$file_team_val
  fi

  if [ "$env_keychain_set" -eq 1 ]; then
    _voice_agent_sign_keychain=$env_keychain_val
  else
    _voice_agent_sign_keychain=$file_keychain_val
  fi

  if [ "$env_password_set" -eq 1 ]; then
    _voice_agent_sign_keychain_password=$env_password_val
  else
    _voice_agent_sign_keychain_password=$file_password_val
  fi

  if [ "$env_notary_keychain_set" -eq 1 ]; then
    _voice_agent_notary_keychain=$env_notary_keychain_val
  else
    _voice_agent_notary_keychain=$file_notary_keychain_val
  fi

  if [ "$env_notary_profile_set" -eq 1 ]; then
    _voice_agent_notary_profile=$env_notary_profile_val
  else
    _voice_agent_notary_profile=$file_notary_profile_val
  fi

  if [ "$env_update_build_number_set" -eq 1 ]; then
    _voice_agent_update_build_number=$env_update_build_number_val
  else
    _voice_agent_update_build_number=$file_update_build_number_val
  fi

  if [ "$env_update_feed_url_set" -eq 1 ]; then
    _voice_agent_update_feed_url=$env_update_feed_url_val
  else
    _voice_agent_update_feed_url=$file_update_feed_url_val
  fi

  if [ "$env_update_public_ed_key_set" -eq 1 ]; then
    _voice_agent_update_public_ed_key=$env_update_public_ed_key_val
  else
    _voice_agent_update_public_ed_key=$file_update_public_ed_key_val
  fi

  if [ "$env_sparkle_archive_set" -eq 1 ]; then
    _voice_agent_sparkle_archive=$env_sparkle_archive_val
  else
    _voice_agent_sparkle_archive=$file_sparkle_archive_val
  fi

  if [ "$env_sparkle_archive_set" -eq 1 ] || [ "$file_sparkle_archive_set" -eq 1 ]; then
    _voice_agent_sparkle_archive_set=1
  fi

  if [ "$env_update_build_number_set" -eq 1 ] || [ "$file_update_build_number_set" -eq 1 ] || \
     [ "$env_update_feed_url_set" -eq 1 ] || [ "$file_update_feed_url_set" -eq 1 ] || \
     [ "$env_update_public_ed_key_set" -eq 1 ] || [ "$file_update_public_ed_key_set" -eq 1 ] || \
     [ "$_voice_agent_sparkle_archive_set" -eq 1 ]; then
    _voice_agent_updater_requested=1
  fi

  # Expand only leading ~/ on configured keychain and local Sparkle archive paths.
  if [ -n "$_voice_agent_sign_keychain" ]; then
    _voice_agent_sign_expand_keychain_path "$_voice_agent_sign_keychain" || return 1
    _voice_agent_sign_keychain=$_voice_agent_expanded
  fi
  if [ -n "$_voice_agent_notary_keychain" ]; then
    _voice_agent_sign_expand_keychain_path "$_voice_agent_notary_keychain" || return 1
    _voice_agent_notary_keychain=$_voice_agent_expanded
  fi
  if [ -n "$_voice_agent_sparkle_archive" ]; then
    _voice_agent_sign_expand_keychain_path "$_voice_agent_sparkle_archive" || return 1
    _voice_agent_sparkle_archive=$_voice_agent_expanded
  fi

  # Validate VOICE_AGENT_SIGN_MODE.
  case "$_voice_agent_sign_mode" in
    ""|adhoc|distribution) ;;
    *)
      echo "error: unsupported VOICE_AGENT_SIGN_MODE: $_voice_agent_sign_mode (expected adhoc or distribution)" >&2
      return 1
      ;;
  esac

  # Validate optional Team ID whenever supplied.
  if [ -n "$_voice_agent_sign_team_id" ]; then
    if ! _voice_agent_sign_is_valid_team_id "$_voice_agent_sign_team_id"; then
      echo "error: VOICE_AGENT_SIGN_TEAM_ID must be exactly 10 ASCII alphanumeric characters" >&2
      return 1
    fi
  fi

  # Password requires a signing keychain.
  if [ -n "$_voice_agent_sign_keychain_password" ] && [ -z "$_voice_agent_sign_keychain" ]; then
    _voice_agent_sign_keychain_password=""
    echo "error: VOICE_AGENT_SIGN_KEYCHAIN_PASSWORD requires VOICE_AGENT_SIGN_KEYCHAIN" >&2
    return 1
  fi

  # Determine whether Developer ID signing is required.
  local require_dev_id=0
  if [ "$notarize_requested" -eq 1 ] || \
     [ "$_voice_agent_sign_mode" = "distribution" ] || \
     [ "$env_identity_set" -eq 1 ] || \
     [ "$file_identity_set" -eq 1 ] || \
     [ "$env_file_explicit" -eq 1 ] || \
     [ "$default_file_exists" -eq 1 ] || \
     [ "$_voice_agent_updater_requested" -eq 1 ]; then
    require_dev_id=1
  fi

  if [ "$require_dev_id" -eq 1 ]; then
    if [ "$_voice_agent_sign_mode" = "adhoc" ]; then
      echo "error: VOICE_AGENT_SIGN_MODE=adhoc conflicts with Developer ID signing configuration, updater packaging, or --notarize" >&2
      return 1
    fi
    _voice_agent_effective_sign_mode="distribution"
  else
    _voice_agent_effective_sign_mode="adhoc"
  fi

  if [ "$_voice_agent_effective_sign_mode" = "distribution" ]; then
    if [ -z "$_voice_agent_sign_identity" ]; then
      echo "error: Developer ID signing requires a non-empty VOICE_AGENT_SIGN_IDENTITY" >&2
      return 1
    fi
    case "$_voice_agent_sign_identity" in
      "Developer ID Application: "?*) ;;
      *)
        echo "error: VOICE_AGENT_SIGN_IDENTITY must be a Developer ID Application certificate name" >&2
        return 1
        ;;
    esac
    if [ -z "$entitlements_path" ] || [ ! -f "$entitlements_path" ] || [ ! -r "$entitlements_path" ]; then
      echo "error: entitlements file is missing or unreadable: $entitlements_path" >&2
      return 1
    fi
    if [ "$notarize_requested" -eq 1 ] && [ -z "$_voice_agent_notary_profile" ]; then
      echo "error: --notarize requires a non-empty VOICE_AGENT_NOTARY_KEYCHAIN_PROFILE" >&2
      return 1
    fi
  fi

  return 0
}

_voice_agent_codesign_target() {
  local fp=$1
  local target=$2
  local extra_flag=${3:-}
  local extra_val=${4:-}

  local args=(--sign "$fp" --force --options runtime --timestamp)
  if [ -n "$extra_flag" ]; then
    args[${#args[@]}]=$extra_flag
    if [ -n "$extra_val" ]; then
      args[${#args[@]}]=$extra_val
    fi
  fi
  if [ -n "$_voice_agent_sign_keychain" ]; then
    args[${#args[@]}]="--keychain"
    args[${#args[@]}]=$_voice_agent_sign_keychain
  fi
  args[${#args[@]}]=$target
  codesign "${args[@]}"
}

# Verify ad-hoc signature or sign and verify with Developer ID.
# Usage: voice_agent_sign_app <app_path> <entitlements_path>
voice_agent_sign_app() {
  { set +x +v; } 2>/dev/null
  local app_path=$1
  local entitlements_path=$2

  if [ "$_voice_agent_effective_sign_mode" = "adhoc" ]; then
    codesign --verify --deep --strict "$app_path"
    return $?
  fi

  local has_sparkle=0
  local sparkle_fw="$app_path/Contents/Frameworks/Sparkle.framework"
  local sparkle_ver="$sparkle_fw/Versions/B"
  local installer_xpc="$sparkle_ver/XPCServices/Installer.xpc"
  local downloader_xpc="$sparkle_ver/XPCServices/Downloader.xpc"
  local autoupdate_bin="$sparkle_ver/Autoupdate"
  local updater_app="$sparkle_ver/Updater.app"

  if [ "${_voice_agent_updater_enabled:-0}" -eq 1 ] || [ -d "$sparkle_fw" ] || [ -L "$sparkle_fw" ]; then
    has_sparkle=1
    if [ ! -d "$sparkle_fw" ] || [ -L "$sparkle_fw" ]; then
      echo "error: Sparkle.framework is missing from app bundle: $sparkle_fw" >&2
      return 1
    fi
    if [ ! -d "$installer_xpc" ] || [ -L "$installer_xpc" ]; then
      echo "error: Sparkle nested target missing: $installer_xpc" >&2
      return 1
    fi
    if [ ! -d "$downloader_xpc" ] || [ -L "$downloader_xpc" ]; then
      echo "error: Sparkle nested target missing: $downloader_xpc" >&2
      return 1
    fi
    if [ ! -f "$autoupdate_bin" ] || [ -L "$autoupdate_bin" ]; then
      echo "error: Sparkle nested target missing: $autoupdate_bin" >&2
      return 1
    fi
    if [ ! -d "$updater_app" ] || [ -L "$updater_app" ]; then
      echo "error: Sparkle nested target missing: $updater_app" >&2
      return 1
    fi
  fi

  # Unlock signing keychain if a password was provided; never disclose password.
  if [ -n "$_voice_agent_sign_keychain_password" ]; then
    { set +x +v; } 2>/dev/null
    if ! security unlock-keychain -p "$_voice_agent_sign_keychain_password" "$_voice_agent_sign_keychain" >/dev/null 2>&1; then
      _voice_agent_sign_keychain_password=""
      echo "error: failed to unlock signing keychain" >&2
      return 1
    fi
    _voice_agent_sign_keychain_password=""
  fi

  # Resolve unique exact Developer ID Application identity with usable private key.
  local find_out=""
  if [ -n "$_voice_agent_sign_keychain" ]; then
    if ! find_out=$(security find-identity -v -p codesigning "$_voice_agent_sign_keychain"); then
      echo "error: security find-identity failed" >&2
      return 1
    fi
  else
    if ! find_out=$(security find-identity -v -p codesigning); then
      echo "error: security find-identity failed" >&2
      return 1
    fi
  fi

  local matched_fp=""
  local match_count=0
  local line=""
  local idx=""
  local rest=""
  local fp=""
  local label=""

  while IFS= read -r line; do
    line=${line%$'\r'}
    _voice_agent_sign_trim_ws "$line"
    line=$_voice_agent_trimmed
    case "$line" in
      *")"*) ;;
      *) continue ;;
    esac
    idx=${line%%")"*}
    case "$idx" in
      ""|*[!0123456789]*) continue ;;
    esac
    rest=${line#*")"}
    _voice_agent_sign_trim_ws "$rest"
    rest=$_voice_agent_trimmed
    fp=${rest%%[ 	]*}
    if ! _voice_agent_sign_is_valid_hex40 "$fp"; then
      continue
    fi
    rest=${rest#"$fp"}
    _voice_agent_sign_trim_ws "$rest"
    rest=$_voice_agent_trimmed
    case "$rest" in
      \"*\") ;;
      *) continue ;;
    esac
    label=${rest#\"}
    label=${label%\"}
    if [ "$label" = "$_voice_agent_sign_identity" ]; then
      matched_fp=$fp
      match_count=$((match_count + 1))
    fi
  done <<< "$find_out"

  if [ "$match_count" -eq 0 ]; then
    echo "error: signing identity not found with usable private key: $_voice_agent_sign_identity" >&2
    return 1
  fi
  if [ "$match_count" -gt 1 ]; then
    echo "error: ambiguous signing identity matched $match_count certificates: $_voice_agent_sign_identity" >&2
    return 1
  fi

  # Sign nested Sparkle 2 targets inside-out (without --deep), then outer app.
  if [ "$has_sparkle" -eq 1 ]; then
    _voice_agent_codesign_target "$matched_fp" "$installer_xpc"
    _voice_agent_codesign_target "$matched_fp" "$downloader_xpc" "--preserve-metadata=entitlements"
    _voice_agent_codesign_target "$matched_fp" "$autoupdate_bin"
    _voice_agent_codesign_target "$matched_fp" "$updater_app"
    _voice_agent_codesign_target "$matched_fp" "$sparkle_fw"
  fi

  # Sign the outer app bundle using the unique matched fingerprint and Voice Agent entitlements only.
  _voice_agent_codesign_target "$matched_fp" "$app_path" "--entitlements" "$entitlements_path"

  # Strictly verify each nested Sparkle target individually before outer deep verification.
  if [ "$has_sparkle" -eq 1 ]; then
    codesign --verify --strict --verbose=4 "$installer_xpc"
    codesign --verify --strict --verbose=4 "$downloader_xpc"
    codesign --verify --strict --verbose=4 "$autoupdate_bin"
    codesign --verify --strict --verbose=4 "$updater_app"
    codesign --verify --strict --verbose=4 "$sparkle_fw"
  fi

  # Deep strict verification.
  codesign --verify --deep --strict --verbose=4 "$app_path"

  # Inspect display metadata (codesign --display writes to stderr).
  local display_out=""
  if ! display_out=$(codesign --display --verbose=4 "$app_path" 2>&1); then
    echo "error: codesign --display failed for $app_path" >&2
    return 1
  fi

  local first_authority=""
  local saw_authority=0
  local has_runtime_flag=0
  local timestamp_val=""
  local saw_timestamp=0
  local team_id_val=""
  local saw_team_id=0

  while IFS= read -r line; do
    line=${line%$'\r'}
    case "$line" in
      Authority=*)
        if [ "$saw_authority" -eq 0 ]; then
          first_authority=${line#Authority=}
          saw_authority=1
        fi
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
                *)
                  break
                  ;;
              esac
            done
            local next_ch=""
            if [ "$i" -lt "$len" ]; then
              next_ch=${after_flags:$i:1}
            fi
            case "$next_ch" in
              ""|"("|" "|"	") ;;
              *) hex_flags="" ;;
            esac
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

  if [ "$saw_authority" -eq 0 ] || [ "$first_authority" != "$_voice_agent_sign_identity" ]; then
    echo "error: signature Authority does not match selected Developer ID identity" >&2
    return 1
  fi
  if [ "$has_runtime_flag" -eq 0 ]; then
    echo "error: signature is missing hardened runtime flag (0x10000)" >&2
    return 1
  fi
  _voice_agent_sign_trim_ws "$timestamp_val"
  local trimmed_ts=$_voice_agent_trimmed
  if [ "$saw_timestamp" -eq 0 ] || [ -z "$trimmed_ts" ]; then
    echo "error: signature is missing a secure timestamp" >&2
    return 1
  fi
  case "$trimmed_ts" in
    [Nn][Oo][Nn][Ee])
      echo "error: signature is missing a secure timestamp" >&2
      return 1
      ;;
  esac
  if [ "$saw_team_id" -eq 0 ] || ! _voice_agent_sign_is_valid_team_id "$team_id_val"; then
    echo "error: signature is missing a valid TeamIdentifier" >&2
    return 1
  fi
  if [ -n "$_voice_agent_sign_team_id" ] && [ "$team_id_val" != "$_voice_agent_sign_team_id" ]; then
    echo "error: signature TeamIdentifier ($team_id_val) does not match VOICE_AGENT_SIGN_TEAM_ID ($_voice_agent_sign_team_id)" >&2
    return 1
  fi

  return 0
}

# Submit the signed app bundle for notarization, then staple, validate, and assess.
# Usage: voice_agent_notarize_app <app_path> <app_title>
voice_agent_notarize_app() {
  { set +x +v; } 2>/dev/null
  local app_path=$1
  local app_title=$2

  local tmp_base=${TMPDIR:-/tmp}
  tmp_base=${tmp_base%/}
  local notary_dir=""
  notary_dir=$(umask 077 && mktemp -d "${tmp_base}/voice-agent-notary.XXXXXX")
  chmod 700 "$notary_dir"
  if declare -F voice_agent_register_cleanup >/dev/null 2>&1; then
    voice_agent_register_cleanup "$notary_dir"
  fi

  local notary_zip="$notary_dir/$app_title.zip"
  local notary_json="$notary_dir/notarytool.json"

  ditto -c -k --keepParent "$app_path" "$notary_zip"
  if [ ! -f "$notary_zip" ]; then
    echo "error: failed to create notarization submission archive" >&2
    return 1
  fi

  if [ -n "$_voice_agent_notary_keychain" ]; then
    if ! xcrun notarytool submit "$notary_zip" \
      --keychain-profile "$_voice_agent_notary_profile" \
      --keychain "$_voice_agent_notary_keychain" \
      --wait \
      --output-format json >"$notary_json"; then
      echo "error: notarytool submit failed" >&2
      return 1
    fi
  else
    if ! xcrun notarytool submit "$notary_zip" \
      --keychain-profile "$_voice_agent_notary_profile" \
      --wait \
      --output-format json >"$notary_json"; then
      echo "error: notarytool submit failed" >&2
      return 1
    fi
  fi

  if ! node -e '
    const fs = require("fs");
    let parsed;
    try {
      parsed = JSON.parse(fs.readFileSync(process.argv[1], "utf8"));
    } catch {
      process.exit(1);
    }
    if (
      parsed === null ||
      typeof parsed !== "object" ||
      Array.isArray(parsed) ||
      !Object.prototype.hasOwnProperty.call(parsed, "status") ||
      typeof parsed.status !== "string" ||
      parsed.status !== "Accepted"
    ) {
      process.exit(1);
    }
  ' "$notary_json"; then
    echo "error: notarization submission was not accepted" >&2
    return 1
  fi

  rm -rf "$notary_dir"

  xcrun stapler staple "$app_path"
  xcrun stapler validate "$app_path"
  spctl --assess -vvv --type execute "$app_path"

  return 0
}
