#!/usr/bin/env bash
# Pinned Sparkle 2 acquisition, verification, embedding, and Info.plist helper
# for scripts/install.sh. Sourced directly by scripts/install.sh; compatible
# with macOS Bash 3.2.
{ set +x +v; } 2>/dev/null

# Official pinned Sparkle 2 release asset and SHA-256 digest (no production override).
_VOICE_AGENT_SPARKLE_VERSION="2.10.1"
_VOICE_AGENT_SPARKLE_ASSET="Sparkle-2.10.1.tar.xz"
_VOICE_AGENT_SPARKLE_URL="https://github.com/sparkle-project/Sparkle/releases/download/2.10.1/Sparkle-2.10.1.tar.xz"
_VOICE_AGENT_SPARKLE_SHA256="1a856d2a9edb8e628de88121d7be04cf0e2167f8641650b78fca00b14244cf27"

_voice_agent_updater_enabled=0
_voice_agent_sparkle_digest=""

_voice_agent_sparkle_sha256_file() {
  local file=$1
  local out=""
  local raw=""
  if command -v shasum >/dev/null 2>&1; then
    out=$(shasum -a 256 "$file") || return 1
  elif command -v sha256sum >/dev/null 2>&1; then
    out=$(sha256sum "$file") || return 1
  else
    echo "error: neither shasum nor sha256sum is available to verify $_VOICE_AGENT_SPARKLE_ASSET" >&2
    return 1
  fi
  raw=${out%%[ 	]*}
  if [ "${#raw}" -ne 64 ]; then
    echo "error: unexpected SHA-256 output for $file" >&2
    return 1
  fi
  case "$raw" in
    *[!0123456789ABCDEFabcdef]*)
      echo "error: unexpected SHA-256 output for $file" >&2
      return 1
      ;;
  esac
  _voice_agent_sparkle_digest=$(printf '%s' "$raw" | tr 'ABCDEF' 'abcdef')
  return 0
}

_voice_agent_sparkle_validate_layout() {
  local extract_dir=$1
  local fw="$extract_dir/Sparkle.framework"
  local lic="$extract_dir/LICENSE"

  if [ ! -d "$fw" ] || [ -L "$fw" ]; then
    echo "error: extracted Sparkle archive is missing top-level Sparkle.framework directory" >&2
    return 1
  fi
  if [ ! -f "$lic" ] || [ -L "$lic" ] || [ ! -r "$lic" ]; then
    echo "error: extracted Sparkle archive is missing top-level LICENSE file" >&2
    return 1
  fi
  if [ ! -d "$fw/Versions/B" ] || [ -L "$fw/Versions/B" ]; then
    echo "error: Sparkle.framework is missing Versions/B directory" >&2
    return 1
  fi
  if [ ! -L "$fw/Versions/Current" ] || [ "$(readlink "$fw/Versions/Current")" != "B" ]; then
    echo "error: Sparkle.framework/Versions/Current symlink is missing or does not point to B" >&2
    return 1
  fi
  if [ ! -L "$fw/Sparkle" ] || [ "$(readlink "$fw/Sparkle")" != "Versions/Current/Sparkle" ]; then
    echo "error: Sparkle.framework/Sparkle symlink is missing or unexpected" >&2
    return 1
  fi
  if [ ! -L "$fw/Resources" ] || [ "$(readlink "$fw/Resources")" != "Versions/Current/Resources" ]; then
    echo "error: Sparkle.framework/Resources symlink is missing or unexpected" >&2
    return 1
  fi
  if [ ! -f "$fw/Versions/B/Sparkle" ] || [ -L "$fw/Versions/B/Sparkle" ]; then
    echo "error: Sparkle.framework is missing Versions/B/Sparkle binary" >&2
    return 1
  fi
  if [ ! -d "$fw/Versions/B/Resources" ] || [ -L "$fw/Versions/B/Resources" ]; then
    echo "error: Sparkle.framework is missing Versions/B/Resources directory" >&2
    return 1
  fi
  if [ ! -d "$fw/Versions/B/XPCServices/Installer.xpc" ] || [ -L "$fw/Versions/B/XPCServices/Installer.xpc" ]; then
    echo "error: Sparkle.framework is missing Versions/B/XPCServices/Installer.xpc" >&2
    return 1
  fi
  if [ ! -d "$fw/Versions/B/XPCServices/Downloader.xpc" ] || [ -L "$fw/Versions/B/XPCServices/Downloader.xpc" ]; then
    echo "error: Sparkle.framework is missing Versions/B/XPCServices/Downloader.xpc" >&2
    return 1
  fi
  if [ ! -f "$fw/Versions/B/Autoupdate" ] || [ -L "$fw/Versions/B/Autoupdate" ]; then
    echo "error: Sparkle.framework is missing Versions/B/Autoupdate" >&2
    return 1
  fi
  if [ ! -d "$fw/Versions/B/Updater.app" ] || [ -L "$fw/Versions/B/Updater.app" ]; then
    echo "error: Sparkle.framework is missing Versions/B/Updater.app" >&2
    return 1
  fi
  return 0
}

# Validate updater packaging configuration after voice_agent_sign_preflight.
# Usage: voice_agent_sparkle_preflight <caller_pwd>
voice_agent_sparkle_preflight() {
  { set +x +v; } 2>/dev/null
  local caller_pwd=${1:-$PWD}

  _voice_agent_updater_enabled=0

  if [ "${_voice_agent_updater_requested:-0}" -ne 1 ]; then
    return 0
  fi

  if [ "${_voice_agent_effective_sign_mode:-adhoc}" != "distribution" ]; then
    echo "error: updater packaging requires Developer ID distribution signing" >&2
    return 1
  fi

  case "${_voice_agent_update_build_number:-}" in
    "")
      echo "error: updater packaging requires a non-empty VOICE_AGENT_UPDATE_BUILD_NUMBER" >&2
      return 1
      ;;
    0*|*[!0123456789]*)
      echo "error: VOICE_AGENT_UPDATE_BUILD_NUMBER must be a positive base-10 integer" >&2
      return 1
      ;;
  esac

  if [ -z "${_voice_agent_update_feed_url:-}" ]; then
    echo "error: updater packaging requires a non-empty VOICE_AGENT_UPDATE_FEED_URL" >&2
    return 1
  fi

  if ! node -e '
    const raw = process.argv[1];
    if (
      !raw ||
      /[\s\x00-\x1f\x7f]/.test(raw) ||
      !raw.startsWith("https://") ||
      raw.startsWith("https:///")
    ) {
      process.exit(1);
    }
    let u;
    try {
      u = new URL(raw);
    } catch {
      process.exit(1);
    }
    if (u.protocol !== "https:" || !u.hostname || u.username || u.password) {
      process.exit(1);
    }
  ' "$_voice_agent_update_feed_url"; then
    echo "error: VOICE_AGENT_UPDATE_FEED_URL must be a valid https:// URL without credentials or whitespace" >&2
    return 1
  fi

  if [ -z "${_voice_agent_update_public_ed_key:-}" ]; then
    echo "error: updater packaging requires a non-empty VOICE_AGENT_UPDATE_PUBLIC_ED_KEY" >&2
    return 1
  fi

  if ! node -e '
    const raw = process.argv[1];
    if (!raw || !/^[A-Za-z0-9+/]{43}=$/.test(raw)) {
      process.exit(1);
    }
    const buf = Buffer.from(raw, "base64");
    if (buf.length !== 32 || buf.toString("base64") !== raw) {
      process.exit(1);
    }
  ' "$_voice_agent_update_public_ed_key"; then
    echo "error: VOICE_AGENT_UPDATE_PUBLIC_ED_KEY must be a valid base64-encoded 32-byte Ed25519 public key" >&2
    return 1
  fi

  if [ "${_voice_agent_sparkle_archive_set:-0}" -eq 1 ]; then
    if [ -z "${_voice_agent_sparkle_archive:-}" ]; then
      echo "error: VOICE_AGENT_SPARKLE_ARCHIVE is set but empty" >&2
      return 1
    fi
    case "$_voice_agent_sparkle_archive" in
      /*) ;;
      *) _voice_agent_sparkle_archive="${caller_pwd%/}/$_voice_agent_sparkle_archive" ;;
    esac
    if [ ! -f "$_voice_agent_sparkle_archive" ] || [ ! -r "$_voice_agent_sparkle_archive" ]; then
      echo "error: VOICE_AGENT_SPARKLE_ARCHIVE is not a readable regular file: $_voice_agent_sparkle_archive" >&2
      return 1
    fi
  fi

  _voice_agent_updater_enabled=1
  return 0
}

# Stage and verify pinned Sparkle 2, embed Sparkle.framework + license, and
# inject updater keys into Contents/Info.plist before code signing.
# Usage: voice_agent_sparkle_package_app <app_path>
voice_agent_sparkle_package_app() {
  { set +x +v; } 2>/dev/null
  local app_path=$1

  if [ "${_voice_agent_updater_enabled:-0}" -ne 1 ]; then
    return 0
  fi

  local info_plist="$app_path/Contents/Info.plist"
  if [ ! -f "$info_plist" ] || [ ! -r "$info_plist" ]; then
    echo "error: app Info.plist is missing or unreadable: $info_plist" >&2
    return 1
  fi

  local tmp_base=${TMPDIR:-/tmp}
  tmp_base=${tmp_base%/}
  local sparkle_tmp=""
  sparkle_tmp=$(umask 077 && mktemp -d "${tmp_base}/voice-agent-sparkle.XXXXXX")
  chmod 700 "$sparkle_tmp"
  if declare -F voice_agent_register_cleanup >/dev/null 2>&1; then
    voice_agent_register_cleanup "$sparkle_tmp"
  fi

  local staged_archive="$sparkle_tmp/$_VOICE_AGENT_SPARKLE_ASSET"
  if [ -n "${_voice_agent_sparkle_archive:-}" ]; then
    if ! cp "$_voice_agent_sparkle_archive" "$staged_archive"; then
      echo "error: failed to stage local Sparkle archive: $_voice_agent_sparkle_archive" >&2
      return 1
    fi
  else
    if ! curl --fail --silent --show-error --location \
      --proto '=https' --tlsv1.2 \
      --output "$staged_archive" \
      "$_VOICE_AGENT_SPARKLE_URL"; then
      echo "error: failed to download Sparkle $_VOICE_AGENT_SPARKLE_VERSION from $_VOICE_AGENT_SPARKLE_URL" >&2
      return 1
    fi
  fi

  if [ ! -f "$staged_archive" ]; then
    echo "error: staged Sparkle archive is missing: $staged_archive" >&2
    return 1
  fi

  # Verify pinned SHA-256 on the staged bytes before extraction.
  if ! _voice_agent_sparkle_sha256_file "$staged_archive"; then
    return 1
  fi
  if [ "$_voice_agent_sparkle_digest" != "$_VOICE_AGENT_SPARKLE_SHA256" ]; then
    echo "error: $_VOICE_AGENT_SPARKLE_ASSET SHA-256 mismatch (expected $_VOICE_AGENT_SPARKLE_SHA256, got $_voice_agent_sparkle_digest)" >&2
    return 1
  fi

  local extract_dir="$sparkle_tmp/extract"
  mkdir -p "$extract_dir"
  chmod 700 "$extract_dir"
  if ! tar -xJf "$staged_archive" -C "$extract_dir"; then
    echo "error: failed to extract $_VOICE_AGENT_SPARKLE_ASSET" >&2
    return 1
  fi

  if ! _voice_agent_sparkle_validate_layout "$extract_dir"; then
    return 1
  fi

  local frameworks_dir="$app_path/Contents/Frameworks"
  local dst_framework="$frameworks_dir/Sparkle.framework"
  local resources_dir="$app_path/Contents/Resources"
  local dst_license="$resources_dir/Sparkle-LICENSE.txt"

  mkdir -p "$frameworks_dir" "$resources_dir"
  rm -rf "$dst_framework"

  if ! ditto "$extract_dir/Sparkle.framework" "$dst_framework"; then
    echo "error: failed to embed Sparkle.framework into $frameworks_dir" >&2
    return 1
  fi

  # Confirm embedded framework symlinks survived copy intact.
  if [ ! -L "$dst_framework/Versions/Current" ] || [ "$(readlink "$dst_framework/Versions/Current")" != "B" ] || \
     [ ! -L "$dst_framework/Sparkle" ] || [ "$(readlink "$dst_framework/Sparkle")" != "Versions/Current/Sparkle" ] || \
     [ ! -L "$dst_framework/Resources" ] || [ "$(readlink "$dst_framework/Resources")" != "Versions/Current/Resources" ]; then
    echo "error: embedded Sparkle.framework symlinks were not preserved" >&2
    return 1
  fi

  if ! cp "$extract_dir/LICENSE" "$dst_license"; then
    echo "error: failed to copy Sparkle LICENSE into $resources_dir" >&2
    return 1
  fi

  # Inject the updater Info.plist keys using native plutil with literal arguments.
  if ! plutil -replace CFBundleVersion -string "$_voice_agent_update_build_number" -- "$info_plist"; then
    echo "error: failed to write CFBundleVersion to $info_plist" >&2
    return 1
  fi
  if ! plutil -replace SUFeedURL -string "$_voice_agent_update_feed_url" -- "$info_plist"; then
    echo "error: failed to write SUFeedURL to $info_plist" >&2
    return 1
  fi
  if ! plutil -replace SUPublicEDKey -string "$_voice_agent_update_public_ed_key" -- "$info_plist"; then
    echo "error: failed to write SUPublicEDKey to $info_plist" >&2
    return 1
  fi
  if ! plutil -replace SUVerifyUpdateBeforeExtraction -bool true -- "$info_plist"; then
    echo "error: failed to write SUVerifyUpdateBeforeExtraction to $info_plist" >&2
    return 1
  fi
  if ! plutil -replace SURequireSignedFeed -bool true -- "$info_plist"; then
    echo "error: failed to write SURequireSignedFeed to $info_plist" >&2
    return 1
  fi
  if ! plutil -lint -- "$info_plist" >/dev/null; then
    echo "error: updated Info.plist failed plutil -lint: $info_plist" >&2
    return 1
  fi

  rm -rf "$sparkle_tmp"
  return 0
}
