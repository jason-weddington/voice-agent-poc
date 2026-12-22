# Spoken language in Setup

The two rows above Voice describe what the app does with English speech. Both modes use one saved output language. A Japanese example makes the distinction clear. If you ask “Where is the station?”, Converse answers the question in Japanese. Translate says “駅はどこですか？” and waits for your next phrase.

## Copy and accessibility

Replace {language} with the displayed name. The accessible name matches the visible text unless specified below.

| When | Visible text | VoiceOver and interaction |
| --- | --- | --- |
| Always | Mode | Radio group named “Mode”. Use the helper line as its description. |
| First and second segments | Converse and Translate | Two radio buttons named “Converse” and “Translate”. Announce the checked state. Arrow keys change the mode. |
| Converse | Reply in | Button named “Reply in, {language}” with expanded state and listbox popup. |
| Converse helper | Speak in English. Voice Agent answers you in {language}. | Announce helper changes politely. |
| Translate | Translate into | Button named “Translate into, {language}” with expanded state and listbox popup. |
| English selected before switching to Translate | Choose a language | Button named “Translate into, Choose a language”. Open the picker with no selection. |
| Translate before choosing | Speak in English. Choose the language you want to hear. | Start button reads “Translate” and is disabled. |
| Translate after choosing | Speak in English. When you pause, you’ll hear your words in {language}. | Announce helper changes politely. |
| Picker in Converse | English, Chinese, French, German, Italian, Japanese, Korean, Portuguese, Russian, Spanish | Listbox named “Reply in”. Each option uses its displayed name and exposes selection. |
| Picker in Translate | Chinese, French, German, Italian, Japanese, Korean, Portuguese, Russian, Spanish | Listbox named “Translate into”. The first option takes focus when nothing is selected. |
| Model section | Conversation or Translation | Heading “Conversation” in Converse and “Translation” in Translate. |
| Converse with English | Talk | Button named “Talk”. |
| Converse with any other language | Talk · Replies in {language} | Use the visible button label. |
| Translate with a valid destination | Translate into {language} | Use the visible button label. |

## Behavior

- Default to Converse and English. Changing modes keeps a non-English language. When entering Translate from English, prevent starting until a destination is chosen. Dismissing the picker keeps the unfinished choice on screen. Switching back restores English. Save only a completed pair. Reset to defaults restores Converse and English through the existing confirmation. Cancel keeps the current selections.
- Arrow keys move through the open list. Enter or Space selects. Escape dismisses it without changing the selection and returns focus to the language button.
- Hide Workspace, Allow read-only workspace tools, Context file, System prompt, MCP config and MCP servers in Translate. Preserve their values, including edits, and restore them in Converse. Hidden fields cannot block translation. Translate each utterance independently without earlier turns or tools. Saving session logs is separate from using conversation history.
- Keep the Ollama model in both modes. Speech model, speaker, voice direction and flame color apply to both. Choosing a language never changes the voice. Keep the existing scrollable form and fixed action. The selected language stays visible in the action when the top rows scroll away.
- Start opens the unchanged text-free orb. Escape ends the session and returns to Setup. The mock runs the desktop app’s browser bridge. It demonstrates controls and navigation without capturing or translating speech. Reload persistence depends on browser storage.

## Visual references

Use the 668 × 760 window at 2×. See lang-default.png, lang-reply.png, lang-reply-picker.png, lang-choose.png, lang-translate.png and lang-translation-picker.png. Window controls represent native macOS chrome. Follow docs/ui-rules.md for the remaining form and orb.
