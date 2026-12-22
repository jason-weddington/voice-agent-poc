# Voice Agent · Spoken input and output

Setup starts with Mode, I speak and one output picker above Voice. Default to Converse, English input and English replies. If you ask a question in Japanese, Converse answers it in the reply language. Translate speaks the question itself in the destination language after you pause. The orb stays text-free.

## Language choices

Use the same list for input and replies, in this order. English, Chinese, French, German, Italian, Japanese, Korean, Portuguese, Russian, Spanish. Translate offers the same list minus the current input. A Japanese speaker can therefore translate into English.

- Keep both choices independent. Changing I speak keeps the output when valid. Changing the output never changes the input, voice or speech recognition download. Selecting Translate keeps the current output unless it matches the input.
- When the languages match in Translate, keep the selected input, show an empty destination and open the destination list with focus on the first available option. Never select a replacement automatically. Escape closes the list and leaves Translate disabled. If the user changes input again, reuse the previous output when valid. Returning to Converse restores the previous output even when it matches the input.
- Persist completed choices across sessions. An unfinished translation cannot replace a valid saved combination. Reset to defaults restores Converse and English for both languages through the existing confirmation. Keep downloaded files.
- Translate hides Workspace, Allow read-only workspace tools, Context file, System prompt, MCP config and MCP servers. Keep their values and restore them in Converse. Hidden values cannot block translation. Each phrase stands alone, with no tools or earlier turns. Keep the Ollama model, voice, speaker, voice direction and flame color available in either mode.
- Use the existing Setup layout and keyboard navigation. The fields scroll above the fixed footer. Start opens the same orb in both modes. Escape ends the session and restores Setup. No automatic detection or two-way translation.

## Exact copy and VoiceOver

Substitute the displayed language names for {input} and {output}. Use the visible label as the accessible name unless specified below. Use the existing menu checkmark for the selected language. Expose the expanded state and associated listbox. Arrow keys move focus, Enter or Space selects, Escape dismisses and returns focus to the trigger.

| When | Visible text | Accessible name or behavior |
| --- | --- | --- |
| Always | Mode | Radio group named “Mode” with radio buttons “Converse” and “Translate”. Announce checked state. |
| Input | I speak | “I speak, {input}” opens “I speak”. |
| Converse | Reply in | “Reply in, {output}” opens “Reply in”. |
| Translate | Translate into | “Translate into, {output}” opens “Translate into”. |
| Missing destination | Choose a language | “Translate into, Choose a language”. No selected option. |
| Converse helper | Speak in {input}. Voice Agent answers you in {output}. | Announce helper changes politely. |
| Translate helper | Speak in {input}. When you pause, you’ll hear your words in {output}. | Announce helper changes politely. |
| Missing destination helper | Choose a language other than {input}. | Announce politely. |
| Model section | Conversation or Translation | Use “Conversation” for Converse and “Translation” for Translate. |
| Both English in Converse | Talk | Start button. |
| Same non-English language in Converse | Talk in {input} | Start button. |
| English input, different reply | Talk · Replies in {output} | Start button. |
| Other input, different reply | Talk in {input} · Replies in {output} | Start button. |
| Complete translation | Translate {input} into {output} | Start button. |
| Missing destination | Translate | Disabled until a different language is selected. |

## First use

Voice Agent chooses speech recognition from the input language. There is no model picker for recognition. Speech model under Voice continues to mean the voice used to speak aloud. With the existing English recognizer installed, only Chinese, Japanese and Korean need another download. Reuse files already installed for the selected recognizer. The preview uses 2.19 GB for the larger candidate. Show the actual required size for the chosen download.

Show the missing destination first. Once the pair is valid, replace the start action in the fixed footer if recognition files are missing. Selection alone never downloads anything. Only the download button starts the transfer. Keep Setup visible during transfer with Cancel available and the other form controls inactive. Cancel returns to the offer. A successful download restores the normal start button and moves focus there. The microphone stays off until the user starts.

| When | Visible text | Accessible name or behavior |
| --- | --- | --- |
| Missing files | Voice Agent needs a one-time download to understand {input}. | Polite status. |
| Offer | Download speech recognition ({size}) | Button, including size. |
| In progress | Downloading {input} speech recognition… | Status. Label the progress bar “{input} speech recognition download”. Expose the percentage as its value. |
| Progress | {percent}% | Keep the numeric text out of the live region. |
| During transfer | Cancel | Button. Return focus to the download button on cancel. |
| Failure | Couldn’t download {input} speech recognition. Try again. | Alert. |
| Retry | Retry download ({size}) | Button. |

## References

The interactive HTML runs the real Setup screen from 9d1fe92 with a simulated download and browser bridge. Preview, Fail next download and Reset downloads are review controls outside the window. No audio is captured. Use the spoken-*.png captures at 668 × 760 CSS pixels, 2×. Follow docs/ui-rules.md for unchanged controls.
