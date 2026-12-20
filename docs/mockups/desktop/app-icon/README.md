# Voice Agent app icon (approved r1, direction A · Live Orb)

Approved by Jason on 2026-12-19 (artifact `art_01a29091-5bdb-7317-a6b1-b78a34769762`, direction A chosen in decision `dcs_01a290af-3e1d-7429-8153-9dab8aa3137f`). The full approval mock, with all three directions shown in the Dock, in Finder and at small sizes, is `../app-icon-r1.html`; direction A is the approved one.

The artwork is a frame of the app's own Solar Orb shader (`apps/desktop/src/lib/orb.ts`, indigo, idle state) on a black plate with a faint navy glow.

## Files

- `icon-1024.png` is the master: the macOS icon grid, with an 824 px rounded-square body (corner radius 185.4 px) centred on a 1024 px canvas, a drop shadow and a thin top-edge light rim.
- `icon-512.png`, `icon-256.png`, `icon-128.png` and `icon-64.png` are high-quality downsamples of the master.
- `icon-32.png` and `icon-16.png` are drawn separately for small sizes (softer, brighter, larger orb, darker centre). Use them as they are; do not regenerate them by scaling the master.
- `voice-agent.icon` is the Icon Composer file for macOS 26: a solid black fill and one full-bleed, opaque artwork layer. The system applies the icon shape and its glass edge.

## Building it into the app

On macOS 26, an app that ships only an `.icns` is drawn about 1 px smaller per edge in the Dock than an app that ships `Assets.car` with `CFBundleIconName` (KB kb-06216). Compile the `.icon` on a Mac:

```sh
xcrun actool --compile <out> --platform macosx --minimum-deployment-target 26.0 \
  --app-icon voice-agent --output-partial-info-plist <out>/partial.plist \
  "$PWD/docs/mockups/desktop/app-icon/voice-agent.icon"
```

Pass the `.icon` as an absolute path; `actool` reports a relative path as missing. The command writes `Assets.car`, a `voice-agent.icns` and a partial plist that sets `CFBundleIconFile` and `CFBundleIconName` to `voice-agent`. Ship `Assets.car` through Tauri's `bundle.macOS.files`, set `CFBundleIconName` in `src-tauri/Info.plist`, and keep an `.icns` built from the PNGs here as the `CFBundleIconFile` fallback.

`Assets.car` is rendered from the single full-bleed layer, so on macOS 26 the system draws the 16 and 32 px sizes from that layer. The hand-tuned `icon-16.png` and `icon-32.png` are used only where the `.icns` fallback is drawn.

`scripts/build-app-icon.sh` regenerates the committed outputs in `apps/desktop/src-tauri/icons/` (the Tauri PNGs, `icon.icns` and `Assets.car`) from these sources; rerun it and commit the result whenever these sources change.
