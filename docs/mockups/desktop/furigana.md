# Furigana in spoken captions

In Setup → Voice, show “Show furigana” immediately below “Highlight words as they’re spoken” when “Show captions” is checked. Use the existing checkbox styling. Both options depend on captions and work independently. Turning captions off hides both controls and preserves their choices. Reset to defaults clears them. The demo starts with all three on for comparison.

Render the engine’s supplied hiragana as HTML ruby above the corresponding kanji spans. Leave kana endings, punctuation and non-Japanese text unmarked. If a reading is unavailable, keep the original text. Keep annotations out of speech synthesis. For 覚えます, the ruby base is 覚 and the reading is おぼ. The entire verb highlights together, including its reading. The reading inherits the active word’s flame tint without the glow so small marks stay clear.

Use the approved centered multiline captions. At 668 × 760 the base type is 26 px, readings are 13 px Hiragino Sans, line height is 1.99 and the caption area is 164 px high. Keep space for three lines while enabled, even during an English phrase. A connection warning occupies its own space below the captions. Scale the text and readings together in full screen. No word or reading should jump when the highlight moves.

The toolbar outside the app is for review only. The sample readings and word groups are hand-authored. The repository copy uses measured timestamps and levels without audio.

## Fitting the window

Use normal wrapping (`text-wrap: wrap`) with explicit phrase breaks. WebKit balances the first part of a line before a forced break differently and can leave 道を on a fourth row. Keep each short annotated unit together. Reserve at least the measured height of the rendered lines including ruby. Let the orb yield space before any words or readings are clipped. If a sentence needs more than three lines, advance the visible lines with playback, retaining the active word. Recheck on resize, toggling readings and displaying a warning. Verify in WebKit as well as Chromium.
