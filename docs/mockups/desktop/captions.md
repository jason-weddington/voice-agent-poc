# Centered captions under the orb

This preview uses the centered typography from A. The first Japanese sentence builds across three lines. This repository copy uses the original timing and amplitude data without embedded audio. The toolbar, looping and synthetic voices are preview aids.

## Setup

Show captions is a checkbox under Voice direction in Setup → Voice, styled like the existing switches. Start with it off in the app. Remember the choice for future sessions and turn it off with Reset to defaults. The preview starts with it on. No style selector.

## Playback

- Show only the words the agent speaks. Each phrase appears as playback reaches it, with a 200 ms fade into focus. Do not display queued speech. Keep earlier phrases in the same sentence visible at full brightness. Start a fresh block when the next sentence begins.
- Center each line on the orb’s axis. In a 668 × 760 window, use 26 px Hiragino Mincho ProN for Japanese and Georgia for English, soft white on black, with 1.6 line spacing and a 20 em measure. Reserve three lines beneath the orb. Grow the text downward from a fixed first line. Wrap longer phrases with balanced lines, respecting Japanese line breaks. The sample uses an explicit break opportunity to keep 友達 together. For longer sentences, let the oldest lines leave as new phrases arrive. Keep the three most recent lines visible without shrinking the type or scrolling back.
- Scale the same treatment for full screen. Keep any connection warning below the captions with its own dismiss button. Turning captions off restores the existing orb area.
- At the end of the reply, hold the final text for 1.25 seconds, then fade over 360 ms. An interruption clears the text within 100 ms and discards pending phrases from that reply. No captions while the student speaks. Escape ends the session and clears the text. Respect Reduce Motion by making transitions immediate.
- The preview uses the app renderer with stock speech timing and simulated state changes. It never captures microphone input.
