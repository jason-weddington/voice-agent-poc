#!/usr/bin/env bash
# Carry MLX's Metal library inside a Mac app that links voice-engine.
#
#   stage <binary> <stage-dir>  copy the mlx.metallib that <binary> was built
#                               with into <stage-dir>/Resources and link
#                               <stage-dir>/MacOS/mlx.metallib to it
#   check <app>                 fail unless <app> carries both
#
# The binary records the build machine's path to its library. MLX looks beside
# the binary first, so the symlink there is found before that path. The real
# file stays in Resources: codesign treats everything in Contents/MacOS as code.
set -euo pipefail

link_target="../Resources/mlx.metallib"

fail() {
  echo "error: $1" >&2
  exit 1
}

usage_error() {
  echo "usage: scripts/mlx-metallib.sh stage <binary> <stage-dir> | check <app>" >&2
  exit 2
}

stage() {
  local binary=$1 out=$2 paths
  [ -f "$binary" ] || fail "binary not found: $binary"
  paths=$(strings -a "$binary" | { LC_ALL=C grep '^/.*/mlx\.metallib$' || true; } | LC_ALL=C sort -u) ||
    fail "cannot read the strings in $binary"
  [ -n "$paths" ] || fail "$binary names no mlx.metallib path"
  case "$paths" in
    *$'\n'*) fail "$binary names more than one mlx.metallib path: ${paths//$'\n'/, }" ;;
  esac
  [ -f "$paths" ] && [ -s "$paths" ] || fail "the library $binary was built with is missing or empty: $paths"

  mkdir -p "$out/Resources" "$out/MacOS"
  rm -f "$out/Resources/mlx.metallib" "$out/MacOS/mlx.metallib"
  cp "$paths" "$out/Resources/mlx.metallib"
  ln -s "$link_target" "$out/MacOS/mlx.metallib"
  echo "staged $paths in $out"
}

check() {
  local library="$1/Contents/Resources/mlx.metallib"
  local link="$1/Contents/MacOS/mlx.metallib"
  [ -f "$library" ] && [ -s "$library" ] || fail "the app's Metal library is missing or empty: $library"
  [ -L "$link" ] && [ "$(readlink "$link")" = "$link_target" ] ||
    fail "$link must be a symlink to $link_target"
}

case "${1:-}" in
  stage)
    [ $# -eq 3 ] || usage_error
    stage "$2" "$3"
    ;;
  check)
    [ $# -eq 2 ] || usage_error
    check "$2"
    ;;
  *) usage_error ;;
esac
