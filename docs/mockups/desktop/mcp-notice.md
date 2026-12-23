# Unavailable MCP servers at startup

Show one dismissible warning at the bottom of the live conversation when one or more configured MCP servers fail to connect at startup. The orb remains centered at its current size and continues responding. Show the warning in full screen too. Keep healthy sessions and Translate unchanged.

| Situation | Exact copy |
| --- | --- |
| One failure | Couldn’t connect to the tutor MCP server. |
| Several failures | Couldn’t connect to the tutor, dictionary, and calendar MCP servers. |
| Final line | Check **MCP servers** in Setup → Advanced. |
| Close icon, accessible name | Dismiss connection warning |

Use the failed servers’ safe display names in place of the examples. Render as plain text. Use only the name field, never the configured line, address, response body, exception text or token. If no safe name is available, use “Couldn’t connect to an MCP server.” Keep all names readable by wrapping long text. Allow the message body to scroll for unusually long lists. Keep the close button in reach.

Reuse the existing orb alert colors and shape. Center the overlay 24 px from the bottom, up to 520 px wide with 26 px side insets. At widths up to 510 px use 16 px insets and bottom spacing. Use Instrument Sans, 15 px semibold headline and 14 px body, both on 20 px lines. Keep the black canvas in both themes. The light palette in the preview is the light counterpart of the Carbon alert.

Announce the combined message once as an alert. Leave focus where it is. Tab reaches the close button. Clicking it or activating it with the keyboard dismisses the warning for this session only. No timeout, retry or automatic restart. Escape still ends the session. The next session reflects its own connection results. No new controls in Setup.

The toolbar outside the window simulates connection outcomes, themes and full screen. It is for review only. The mock uses the desktop orb and simulated listening. It makes no connections and does not access a microphone.
