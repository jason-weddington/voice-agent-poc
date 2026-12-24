# Package, sign, and publish Voice Agent updates on Mac

**Use a static HTTPS appcast feed and Sparkle 2 for signed Mac bundle updates.** Sparkle 2 is an open-source, MIT-licensed macOS updater embedded inside `Voice Agent.app` (`Contents/Frameworks/Sparkle.framework`), needing no separate installation. Voice Agent has exactly one update channel, `stable`: this is a personal proof of concept, so there is no preview channel, no channel switch, and no per-channel key. Sparkle owns feed parsing, EdDSA and Apple code-signature verification, macOS installation authorization, bundle replacement, and relaunch.

This document covers packaging, signing, notarization, and publishing. The Settings Updates screen is separate work; the approved design is the mock in `docs/mockups/desktop/updates-r1.html`.

The in-app Sparkle driver is the `apps/desktop/voice-agent-updater` crate, wired into the desktop shell through the `updater_state`, `updater_act` and `updater_set_auto_check` commands and the `updater-changed` event. A build is configured only when `Info.plist` has a non-empty `SUFeedURL`, a non-empty `SUPublicEDKey` and a positive base-10 `CFBundleVersion`, and `Contents/Frameworks/Sparkle.framework` loads; every other build, and every non-macOS target, reports `unconfigured`. Automatic checks use Sparkle's own user default and daily scheduler, which is off until the user turns it on (`updater_set_auto_check` sets `SPUUpdater.automaticallyChecksForUpdates`), and a scheduled check that finds an update only moves the state to `available`. An install is refused while a conversation is live, including after Stop but before the session thread finishes, and no conversation can start while an install is reserved. Only an explicit install action replies to Sparkle's install-and-relaunch, and an ordinary Quit cancels any staged update session instead of installing it.

After Sparkle installs an update, Voice Agent waits 10 seconds before reopening itself once so macOS's `nehelper` can refresh the Local Network cache for the new binary UUID before the window appears. The first update that introduces this behavior may still require quitting and reopening Voice Agent once.

## Two kinds of build

A build with no updater configuration (a build from public source, or any local `scripts/install.sh` run without `VOICE_AGENT_UPDATE_*` keys) is ad-hoc signed by default, has no `Contents/Frameworks/Sparkle.framework`, and carries none of `SUFeedURL`, `SUPublicEDKey`, `SUVerifyUpdateBeforeExtraction`, `SURequireSignedFeed`, or a `CFBundleVersion` override. It never checks for updates and can never self-enroll from a feed response.

An updater-enabled build is requested when any `VOICE_AGENT_UPDATE_*` key is set. It must be Developer ID distribution signed and must carry a positive base-10 build number, an `https://` feed URL without credentials or whitespace, and a base64 Ed25519 public key that decodes to exactly 32 bytes. Any missing or malformed value fails before the build starts. Packaging then embeds the pinned Sparkle framework and writes `CFBundleVersion`, `SUFeedURL`, `SUPublicEDKey`, `SUVerifyUpdateBeforeExtraction=true`, and `SURequireSignedFeed=true` into `Info.plist` with `plutil`.

## Build-time configuration

`scripts/install.sh` reads signing and updater settings from `~/.config/voice-agent/signing.env` (override the path with the environment-only `VOICE_AGENT_SIGN_ENV`). The file is parsed line by line as literal `KEY=VALUE` text and is never shell-sourced; malformed lines and shell syntax are rejected. Precedence is command line, then process environment, then file. Keep the file mode 600 and out of the repository.

| Key | Meaning |
| --- | --- |
| `VOICE_AGENT_SIGN_MODE` | `adhoc` or `distribution`; updater packaging requires `distribution` |
| `VOICE_AGENT_SIGN_IDENTITY` | Developer ID Application identity to sign with |
| `VOICE_AGENT_SIGN_TEAM_ID` | Expected Team ID, checked against the signed bundle |
| `VOICE_AGENT_SIGN_KEYCHAIN` | Keychain holding the signing identity |
| `VOICE_AGENT_SIGN_KEYCHAIN_PASSWORD` | Password used to unlock that keychain |
| `VOICE_AGENT_NOTARY_KEYCHAIN` | Keychain holding the notarytool profile |
| `VOICE_AGENT_NOTARY_KEYCHAIN_PROFILE` | notarytool keychain profile name, required with `--notarize` |
| `VOICE_AGENT_UPDATE_BUILD_NUMBER` | Strictly increasing positive integer written to `CFBundleVersion` |
| `VOICE_AGENT_MODEL_MIRROR_URL` | Optional speech model mirror base URL read from the build process environment |
| `VOICE_AGENT_UPDATE_FEED_URL` | HTTPS URL of the stable appcast written to `SUFeedURL` |
| `VOICE_AGENT_UPDATE_PUBLIC_ED_KEY` | Base64 32-byte Ed25519 public key written to `SUPublicEDKey` |
| `VOICE_AGENT_SPARKLE_ARCHIVE` | Optional local Sparkle archive for offline tests; its digest must still match the pin |

Set `VOICE_AGENT_MODEL_MIRROR_URL=https://example.test/models` in the build environment to have the app try the mirror first for recognizer and word-timing downloads. Serve each file at `<sha256>/<filename>` under that base URL, using its pinned lowercase SHA-256 and original filename. The app uses the pinned internet URL if it cannot open the mirror file, and verifies the exact size and SHA-256 before installing. An unset or empty variable uses the pinned internet URLs directly.

Sparkle is pinned to release 2.10.1 from the official GitHub release, with SHA-256 `1a856d2a9edb8e628de88121d7be04cf0e2167f8641650b78fca00b14244cf27` verified on the staged bytes before extraction. The extracted layout is validated, then the framework is embedded with `ditto` and `Sparkle-LICENSE.txt` is copied into `Contents/Resources`. There is no production override of the pin.

## Entry points

`bash scripts/install.sh --build-only` builds, packages, and signs without touching `/Applications`. Add `--notarize` to submit with `notarytool`, staple, and validate. Add `--archive <zip>` to write a `ditto` archive of the final bytes, extract it, re-verify the extracted app, and move the zip into place atomically. Without `--build-only` it refuses to run while the app is running, then copies the new bundle beside `/Applications/Voice Agent.app` and swaps it in. It never launches the app.

The Tauri bundle step embeds `mlx.metallib`, the Metal library the app binary was built with, through `scripts/mlx-metallib.sh stage`, and `scripts/install.sh` refuses to sign an app without it (`scripts/mlx-metallib.sh check`).

Signing is inside-out with `--options runtime` and `--timestamp`: `Installer.xpc`, `Downloader.xpc`, `Autoupdate`, `Updater.app`, `Sparkle.framework`, then `Voice Agent.app` with `apps/desktop/src-tauri/Entitlements.plist`, which grants `com.apple.security.device.audio-input` because the hardened runtime otherwise blocks the microphone. Verification runs `codesign --verify --deep --strict --verbose=4` and a Team ID match. Notarization adds `xcrun stapler staple`, `xcrun stapler validate`, and `spctl --assess -vvv --type execute`.

`bash scripts/test-install-signing.sh` is the offline suite for `scripts/install.sh`, `scripts/sign-mac.sh`, `scripts/sparkle.sh`, and `scripts/mlx-metallib.sh` (PATH stubs, a locally built fixture Sparkle archive, no network, credentials, or GUI). It runs in `scripts/gate.sh` as `install-signing-test`.

## Hosting layout

Serve immutable versioned archives and a `no-cache` appcast over HTTPS from one base URL with a single `stable` channel directory:

- `<base>/stable/appcast.xml` is the live signed appcast that installed apps poll.
- `<base>/stable/candidate-appcast.xml` is the staged appcast used to rehearse a release before promotion.
- `<base>/stable/releases/<version>-b<build>/` holds the immutable archive and its signature for one release.

Inject the feed URL at packaging time. No private or staging feed URL belongs in shipped defaults or in the repository.

## Publisher configuration

The publisher (`scripts/publish-mac-update.sh`) reads `~/.config/voice-agent/publish.env`, overridable with `--config` or `VOICE_AGENT_PUBLISH_ENV`, using the same literal `KEY=VALUE` rules. Keep it mode 600 and out of the repository.

| Key | Meaning |
| --- | --- |
| `VOICE_AGENT_PUBLISH_TRANSPORT` | How files reach the host (for example a local directory for rehearsal, or SSH) |
| `VOICE_AGENT_PUBLISH_BASE_URL` | Public HTTPS base URL that serves `<base>/stable/...` |
| `VOICE_AGENT_PUBLISH_REMOTE_ROOT` | Directory on the host that backs the base URL |
| `VOICE_AGENT_PUBLISH_SSH_TARGET` | SSH destination when the transport is SSH |
| `VOICE_AGENT_PUBLISH_SSH_PORT` | SSH port when the transport is SSH |
| `VOICE_AGENT_PUBLISH_TEAM_ID` | Team ID the archive must be signed by |
| `VOICE_AGENT_PUBLISH_PUBLIC_ED_KEY` | Public EdDSA key the signed archive must verify against |
| `VOICE_AGENT_PUBLISH_PRIVATE_ED_KEY_FILE` | Path to the private EdDSA key file, kept outside the repository |
| `VOICE_AGENT_PUBLISH_REQUIRED_ARCH` | Architecture the app binary must contain (for example `arm64`) |
| `VOICE_AGENT_PUBLISH_MIN_MACOS` | Minimum macOS version advertised in the appcast |
| `VOICE_AGENT_PUBLISH_MAX_MACOS` | Optional maximum macOS version advertised in the appcast |
| `VOICE_AGENT_PUBLISH_LOCK_TIMEOUT_SECS` | How long to wait for the publish lock before failing |

## Publish ordering

Publishing follows a strict order:

1. Sign nested code inside-out and then the outer app.
2. Notarize and staple the bundle.
3. Archive those exact final bytes with `ditto -c -k --keepParent`.
4. EdDSA-sign the archive and the appcast with the private key.
5. Upload the immutable archive first and verify the served bytes.
6. Only then atomically advance the signed `stable/appcast.xml`, keeping the previous archive available.

Build numbers are strictly monotonic. Never use commit counts, hashes, or timestamps to decide precedence, and reject reuse of a version or a non-increasing build number against the current head, including racing publishers. An older feed cannot downgrade an installed build.

Sparkle's own Apple code-signing check (bundle ID `com.jasonweddington.voice-agent`, expected Team ID, Apple chain, nested code, build number, architecture, and minimum macOS version) must pass before an update is executed or replaces the app.

## Trust starts at installation

Ad-hoc builds and builds without an embedded feed URL and public key cannot enroll from a feed response. Install the first updater-enabled package manually from a trusted source and verify its Developer ID, bundle ID, and notarization.

Before a real promotion, rehearse the exact signed and notarized archive from the candidate appcast on a separate Mac account, confirm the served digest, nested signatures, and staple, then promote those identical bytes.

Keep every hostname, URL, SSH target, signing identity, Team ID, and key out of tracked files. Tests and examples use `example.test` placeholders and keys generated at run time.
