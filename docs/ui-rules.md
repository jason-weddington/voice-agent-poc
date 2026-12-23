# Voice Agent desktop

## Setup

Use the approved r2 layout in `docs/mockups/desktop/app-r2.html` and the corresponding `r2-*.png` captures. It puts Voice first, shows the checkpoint name at rest and its path on edit, and groups extra settings under Advanced. The personal checkpoint and speaker illustrate one configuration. Use the engine’s defaults for a fresh installation.

Reset to defaults sits on the Advanced row and follows `docs/mockups/desktop/setup-r3.html` with the `r3-setup-reset-rest.png`, `r3-setup-reset-confirm.png` and `r3-setup-reset-done.png` captures.

Use Scriber’s Carbon palette. The window background is #090b0e, controls #141619, text #eaebed, muted text #abaeb1, dividers #242729 and control outlines #494e54. Use Instrument Sans at 14 px, semibold headings at 16 px and Commit Mono at 13 px for values. Give inputs a 1 px border, 3 px corners and 36 px height.

Reserve a 52 px draggable top band for native macOS traffic lights. Use 26 px side insets, a 132 px label column, an 8 px gutter and 13 px row gaps. Stack labels above fields at 510 px and below. Scroll the fields independently of the single full-width Talk button, 44 px high with #b07e40 fill, #bd8a4c hover and #16120b text.

Show captions follows Voice direction in Setup → Voice. It starts off, is saved across launches and turns off with Reset to defaults. Show furigana appears directly below it while captions are on. It starts off, is saved across launches and when captions are hidden, and turns off with Reset to defaults. Earlier Setup captures predate these switches.

## Updates

Use the approved r1 mock in `docs/mockups/desktop/updates-r1.html`. Setup → Advanced ends with an Updates fieldset immediately after Session, with Installed, Channel and Last checked rows (96 px label column), one message, the daily-check switch, a 190 px action button and Release notes. Copy, button labels and the alert-or-status role per state come from the mock’s states table; the product name is Voice Agent. A build without an update feed (the mock’s “public” state) shows the version only, Channel None, “Updates aren’t available for this build.”, the switch off and disabled, and a disabled Check for updates now. A restart refused during a live conversation (the “blocked” state) shows “Can’t update during a conversation. Press Escape to end it, then try again.” as an alert and keeps Restart and update available. Reserve the message at 40 px (80 px at 530 px and below) and keep the Release notes slot when there are no notes so no state shifts the layout. Talk is disabled while the app is restarting to install.

Mode, I speak and Reply in or Translate into sit above Voice. Follow `docs/mockups/desktop/language.md`, `language.html` and the `spoken-*.png` captures for the language choices, start button labels, first-use speech recognition download and VoiceOver names. The model section is headed Conversation or Translation. Translate hides Workspace, Allow read-only workspace tools, Context file, System prompt, MCP config and MCP servers, and keeps their values for Converse.

In Converse the I speak row holds two controls, the first language and `+ Add language`, which becomes the second language once chosen; follow `docs/mockups/desktop/bilingual.md` for its lists, helper, start button label and pair download texts. Translate hides the second control and keeps its value.

Pause length sits below the language helper, in both Converse and Translate. It is a segmented control like Mode, with Normal (the default) and Longer above the helper “Longer gives you time to think, but replies start a little later.” Follow the Pause length parts of `docs/mockups/desktop/bilingual.md`. A stored pause that is neither choice leaves both unchecked and is kept until one is picked.

In Setup → Conversation, follow `docs/mockups/desktop/provider.md` and `provider.html` for the provider controls, the Claude model and effort, Keychain actions and inline startup errors. Translate uses the Ollama controls. Reset to defaults keeps the saved Anthropic key.

## Conversation

Talk replaces the form with the centered orb on #000000. Retain only native window chrome. Full screen removes the band, insets and chrome. Escape ends the conversation, stops playback and returns to setup with edits intact. The mock’s desktop surround, traffic-light replicas, sample paths, audio and playback shortcuts are preview aids.

Use `solar.html` r4 for motion. Idle drifts and sheds wisps. Listening gently lifts them. Thinking contracts the cloud by about 30% with a fine tremor. Speaking follows audible playback with a 90 ms rise and 180 ms release, reserving strong flares for sustained emphasis. Interruption follows the audio fade back to listening. Keep the irregular gas silhouette without a bright rim or eye. The older `orb-r2.png` and `voice-r2.png` are concept art. Follow the motion study for the final edge and omit its review bar.

When Show captions is on, show audible agent phrases beneath the orb as described in `docs/mockups/desktop/captions.md` and demonstrated in `docs/mockups/desktop/captions.html`. Use ordinary wrapping in WebKit and keep the newest three complete lines visible.

With Show furigana on, follow `docs/mockups/desktop/furigana.md` and `furigana.html`. Render the engine’s hiragana above the corresponding kanji in ruby. Keep three lines of space, including for English captions, scale readings with the caption type and let the orb yield space before text or readings clip.

When an MCP server fails during Converse startup, show one dismissible warning below any captions, following `docs/mockups/desktop/mcp-notice.md` and `docs/mockups/desktop/mcp-notice.html`.

## Visual comparison

Compare the 668 × 760 CSS pixel, 2× captures in `apps/desktop/test-results/` named `caption-highlights-{indigo,violet,jade,ember}.png` with the same names in `docs/mockups/desktop/`. Compare `caption-highlights-furigana.png` with `docs/mockups/desktop/furigana-verb.png` for the active word and its reading. Compare `caption-highlights-setup.png` with `docs/mockups/desktop/furigana-setup.png` for the three caption switches.

Compare the 2× captures in `apps/desktop/test-results/` with `docs/mockups/desktop/furigana-setup.png`, `furigana-lines.png`, `furigana-verb.png`, `furigana-window.png`, `furigana-warning.png` and `furigana-window-warning.png`. The first group uses the 668 × 760 window except for the two narrow window states.

Compare the built `test-results/provider-ollama.png`, `provider-empty.png`, `provider-saved.png`, `provider-refused.png`, `provider-replace.png` and `provider-translate.png` with the matching references in `docs/mockups/desktop/` at 668 × 760 CSS pixels and 2×.

Compare `apps/desktop/test-results/mcp-one-dark.png`, `mcp-many-dark.png`, and `mcp-narrow.png` with the files of the same names in `docs/mockups/desktop/`.

Compare `apps/desktop/test-results/captions-lines.png` with `docs/mockups/desktop/captions-lines.png` at 668 × 760 CSS pixels and 2×.

The PNG captures use a 1440 × 900 CSS pixel viewport at 2×, cropped to the window. For r2 compare `-setup.png`, `-expanded.png` at the top, `-advanced.png` at the bottom, `-conversation.png` and `-fullscreen.png`. Pair each applicable reference with the built capture and list differences. Compare orb framing, background and motion over a turn because the individual wisps vary randomly. For the Updates section compare each built `test-results/r1-updates-<state>.png` with `docs/mockups/desktop/r1-updates-<state>.png` for the 18 states idle, checking, current, available, notes, downloading, unknown, verifying, ready, restarting, blocked, checkError, network, downloadError, verifyError, installError, reopen and public. They are 668 × 760 CSS pixels at 2×, scrolled to the bottom of Advanced. The reference shows native window chrome that the built capture omits. For spoken input compare each built state with the matching `docs/mockups/desktop/spoken-<state>.png` at 668 × 760 CSS pixels and 2×. The states are default, picker, needed, progress, retry, english, japanese, target, incomplete, translate and reverse. The `spoken-*.png` references predate the Pause length row and do not show it. The `spoken-*.png` references also do not show the `+ Add language` button. For the second spoken language and Pause length compare these built captures with the files of the same names in `docs/mockups/desktop/`, at 668 × 760 CSS pixels and 2×: `test-results/bilingual-default.png` (Converse, English, Normal), `test-results/bilingual-picker.png` (the add list open), `test-results/bilingual-offer.png` (English and Japanese, replies in Japanese, Longer, download needed), `test-results/bilingual-progress.png` (the download at 24%), `test-results/bilingual-pair.png` (the download finished), `test-results/bilingual-remove.png` (the second list open) and `test-results/bilingual-translate.png` (Translate, English into Japanese, Longer). The earlier `lang-*.png` captures show the English-only input design.
