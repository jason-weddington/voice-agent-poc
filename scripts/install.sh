#!/usr/bin/env bash
# Build the release app, verify its signature (ad hoc by default, or Apple
# Developer ID when configured), optionally notarize and archive it, and
# install it in /Applications for a person to open (unless --build-only is
# passed). An agent session builds and installs; it never launches the app.
{ set +x +v; } 2>/dev/null
set -euo pipefail
unset CDPATH

caller_pwd=$PWD
repo_root=$(cd "$(dirname "$0")/.." && pwd)

usage_error() {
  echo "$1" >&2
  echo "usage: scripts/install.sh [--build-only] [--notarize] [--archive <zip>]" >&2
  exit 2
}

validate_archive_dest() {
  local dest=$1
  case "$dest" in
    */)
      echo "error: archive destination must be a file path, not a directory: $dest" >&2
      exit 1
      ;;
  esac
  if [ -L "$dest" ]; then
    echo "error: archive destination must not be a symlink: $dest" >&2
    exit 1
  fi
  if [ -d "$dest" ]; then
    echo "error: archive destination must not be a directory: $dest" >&2
    exit 1
  fi
  if [ -e "$dest" ] && [ ! -f "$dest" ]; then
    echo "error: archive destination must be a regular file path: $dest" >&2
    exit 1
  fi
  local base
  base=$(basename "$dest")
  if [ "$base" = "." ] || [ "$base" = ".." ]; then
    echo "error: archive destination must be a file path, not a directory: $dest" >&2
    exit 1
  fi
  local parent
  parent=$(dirname "$dest")
  if [ -e "$parent" ] && [ ! -d "$parent" ]; then
    echo "error: archive parent path is not a directory: $parent" >&2
    exit 1
  fi
}

build_only=0
notarize=0
archive_dest=""

while [ $# -gt 0 ]; do
  case "$1" in
    --build-only)
      build_only=1
      shift
      ;;
    --notarize)
      notarize=1
      shift
      ;;
    --archive)
      if [ $# -lt 2 ] || [ -z "$2" ] || [ "${2#-}" != "$2" ]; then
        usage_error "error: --archive requires a non-empty file path"
      fi
      archive_dest=$2
      shift 2
      ;;
    --archive=*)
      archive_dest=${1#--archive=}
      if [ -z "$archive_dest" ] || [ "${archive_dest#-}" != "$archive_dest" ]; then
        usage_error "error: --archive requires a non-empty file path"
      fi
      shift
      ;;
    *)
      usage_error "error: unknown argument: $1"
      ;;
  esac
done

if [ -n "$archive_dest" ]; then
  case "$archive_dest" in
    /*) ;;
    *) archive_dest="${caller_pwd%/}/$archive_dest" ;;
  esac
  validate_archive_dest "$archive_dest"
fi

cd "$repo_root"

_voice_agent_cleanup_paths=()
voice_agent_register_cleanup() {
  _voice_agent_cleanup_paths[${#_voice_agent_cleanup_paths[@]}]=$1
}
voice_agent_cleanup() {
  local p=""
  if [ "${#_voice_agent_cleanup_paths[@]}" -gt 0 ]; then
    for p in "${_voice_agent_cleanup_paths[@]}"; do
      if [ -n "$p" ]; then
        rm -rf "$p" || true
      fi
    done
  fi
}
trap voice_agent_cleanup EXIT

# Source only the trusted repository helpers.
# shellcheck source=scripts/sign-mac.sh
. "$repo_root/scripts/sign-mac.sh"
# shellcheck source=scripts/sparkle.sh
. "$repo_root/scripts/sparkle.sh"

entitlements="apps/desktop/src-tauri/Entitlements.plist"
voice_agent_sign_preflight "$notarize" "$entitlements" "$caller_pwd"
voice_agent_sparkle_preflight "$caller_pwd"

title=$(node -p "require('./apps/desktop/src-tauri/tauri.conf.json').productName")
target="/Applications/$title.app"

# Replacing a running app's bundle leaves the running copy reading files that
# have changed under it.
if [ "$build_only" -eq 0 ]; then
  if pgrep -f "$target/Contents/MacOS/" >/dev/null; then
    echo "error: $title is running; quit it, then run this again" >&2
    exit 1
  fi
fi

(cd apps/desktop && pnpm install --frozen-lockfile --prefer-offline && pnpm tauri build --bundles app)

built="apps/desktop/target/release/bundle/macos/$title.app"
[ -d "$built" ] || { echo "error: the build did not produce $built" >&2; exit 1; }

bash "$repo_root/scripts/mlx-metallib.sh" check "$built"
voice_agent_sparkle_package_app "$built"
voice_agent_sign_app "$built" "$entitlements"

if [ "$notarize" -eq 1 ]; then
  voice_agent_notarize_app "$built" "$title"
fi

if [ -n "$archive_dest" ]; then
  validate_archive_dest "$archive_dest"
  archive_dir=$(dirname "$archive_dest")
  archive_base=$(basename "$archive_dest")
  mkdir -p "$archive_dir"

  stage_dir=$(umask 077 && mktemp -d "${archive_dir%/}/.voice-agent-archive.XXXXXX")
  chmod 700 "$stage_dir"
  voice_agent_register_cleanup "$stage_dir"
  staged_zip="$stage_dir/$archive_base"

  tmp_base=${TMPDIR:-/tmp}
  tmp_base=${tmp_base%/}
  extract_dir=$(umask 077 && mktemp -d "${tmp_base}/voice-agent-extract.XXXXXX")
  chmod 700 "$extract_dir"
  voice_agent_register_cleanup "$extract_dir"

  ditto -c -k --keepParent "$built" "$staged_zip"
  [ -f "$staged_zip" ] || { echo "error: archive creation did not produce $staged_zip" >&2; exit 1; }

  ditto -x -k "$staged_zip" "$extract_dir"
  extracted_app="$extract_dir/$title.app"
  [ -d "$extracted_app" ] || { echo "error: extracted archive did not contain $title.app" >&2; exit 1; }

  codesign --verify --deep --strict "$extracted_app"
  if [ "$notarize" -eq 1 ]; then
    xcrun stapler validate "$extracted_app"
  fi

  validate_archive_dest "$archive_dest"
  mv -f "$staged_zip" "$archive_dest"
  rm -rf "$stage_dir" "$extract_dir"
  echo "archived $archive_dest"
fi

if [ "$build_only" -eq 0 ]; then
  # Copy beside the old one, then swap, so a failed copy never leaves a
  # half-installed app behind.
  rm -rf "$target.new" "$target.old"
  ditto "$built" "$target.new"
  [ -d "$target" ] && mv "$target" "$target.old"
  mv "$target.new" "$target"
  rm -rf "$target.old"
  echo "installed $target"
fi
