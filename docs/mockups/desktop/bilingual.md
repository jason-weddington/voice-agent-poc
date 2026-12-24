# Bilingual practice and longer pauses

Use the existing Setup form and language picker. In Converse the two controls on the I speak row share the existing value column. Keep the first language and reply language independent. Both spoken languages must be distinct. Adding a second language allows a change between turns. The user still chooses one reply language.

| State | Visible copy | Accessible name or behavior |
| --- | --- | --- |
| Converse, single language | + Add language | Add language. Listbox named “Second language” excludes the first language. Escape leaves the choice unchanged. |
| Converse, two languages | {second} | Second language, {second}. Both pickers list all ten languages. Choosing the other picker’s language swaps the pair and keeps the reply language. |
| Second picker with a choice | Remove second language | First option. Restore the single-language row and keep the reply language. |
| Two languages | Use {first} or {second} each turn. Voice Agent replies in {output}. | Polite description for the language controls. |
| Start with two languages | Talk · Replies in {output} | Same accessible name. Use the existing recognition download flow first if required. |
| Both modes | Pause length | Radio group. Normal is selected by default. Longer lets the speaker pause longer before a turn ends. |
| Pause choices | Normal and Longer | Expose each label and checked state. |
| Pause helper | Longer gives you time to think, but replies start a little later. | Group description. |

Translate uses the first input only. Hide the second picker and preserve its value for Converse unless changing the first language would duplicate it. Keep the current Translate rule for a matching input and output. Save valid choices with the other settings. Reset restores one input, English, English replies, Converse and Normal. The orb stays unchanged.

Normal waits about 0.3 seconds. Longer waits 1 second. The timing applies after a pause in either mode.

When both inputs are selected, use the shared multilingual recognizer even for two languages that work individually without it. If missing, show “Voice Agent needs a one-time download to understand {first} and {second}.” The action reads “Download speech recognition (2.19 GB)”. During transfer show “Downloading {first} and {second} speech recognition…” with the existing percentage, progress bar and Cancel action. Completion restores the start button without opening the microphone. Reuse the existing download if installed.

The mock simulates the download once per browser session. Its browser bridge simulates the conversation screen and captures no audio. The 2× images show a 668 × 760 window. The desktop surround and traffic lights represent macOS chrome.
