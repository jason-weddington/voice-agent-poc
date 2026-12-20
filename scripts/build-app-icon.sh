#!/usr/bin/env bash
# Regenerate the committed app icon outputs in apps/desktop/src-tauri/icons/
# from the approved sources in docs/mockups/desktop/app-icon/. macOS only.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
src="$root/docs/mockups/desktop/app-icon"
out="$root/apps/desktop/src-tauri/icons"

die() { echo "build-app-icon: $*" >&2; exit 1; }

for tool in xcrun iconutil; do
  command -v "$tool" >/dev/null 2>&1 || die "required tool '$tool' not found (macOS with Xcode command line tools needed)"
done

for f in icon-16.png icon-32.png icon-64.png icon-128.png icon-256.png icon-512.png icon-1024.png \
  voice-agent.icon/icon.json voice-agent.icon/Assets/artwork.png; do
  [ -f "$src/$f" ] || die "missing source file: $src/$f"
done

mkdir -p "$out"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# Tauri images: unscaled copies of the approved exports.
cp "$src/icon-32.png" "$out/32x32.png"
cp "$src/icon-128.png" "$out/128x128.png"
cp "$src/icon-256.png" "$out/128x128@2x.png"
cp "$src/icon-512.png" "$out/icon.png"

# icon.icns: iconset of the approved images (16 and 32 are the hand-tuned small sizes).
set_dir="$work/icon.iconset"
mkdir "$set_dir"
cp "$src/icon-16.png" "$set_dir/icon_16x16.png"
cp "$src/icon-32.png" "$set_dir/icon_16x16@2x.png"
cp "$src/icon-32.png" "$set_dir/icon_32x32.png"
cp "$src/icon-64.png" "$set_dir/icon_32x32@2x.png"
cp "$src/icon-128.png" "$set_dir/icon_128x128.png"
cp "$src/icon-256.png" "$set_dir/icon_128x128@2x.png"
cp "$src/icon-256.png" "$set_dir/icon_256x256.png"
cp "$src/icon-512.png" "$set_dir/icon_256x256@2x.png"
cp "$src/icon-512.png" "$set_dir/icon_512x512.png"
cp "$src/icon-1024.png" "$set_dir/icon_512x512@2x.png"
iconutil -c icns "$set_dir" -o "$out/icon.icns"

# Assets.car: compile the Icon Composer file (absolute path; actool rejects relative ones).
car_dir="$work/car"
mkdir "$car_dir"
xcrun actool --compile "$car_dir" --platform macosx --minimum-deployment-target 26.0 \
  --app-icon voice-agent --output-partial-info-plist "$car_dir/partial.plist" \
  "$src/voice-agent.icon" >/dev/null
[ -f "$car_dir/Assets.car" ] || die "actool did not produce Assets.car"
cp "$car_dir/Assets.car" "$out/Assets.car"

echo "build-app-icon: wrote icons to $out"
