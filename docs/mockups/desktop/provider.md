# Choosing who answers

The app offers Ollama and Claude under Provider. Keep the saved model ID for each provider when switching. The two suggested Claude IDs are shortcuts. Accept another nonempty model ID as typed so a new model can be used without updating the app. The selected name is configuration. “Low” is the initial effort. Voice and speech recognition remain separate.

## Voice Agent

In Setup → Conversation, keep Ollama as the default. The preview starts scrolled to Claude so the new controls are visible. Claude replaces Ollama model and Thinking with Claude model, Effort and Anthropic API key. Hide the Ollama URL and context window in Advanced while Claude is selected. Translate keeps the existing Ollama controls, even if Converse uses Claude. Switching back restores the Converse choice.

## Key handling and exact copy

| State | Display and controls |
| --- | --- |
| Provider | Ollama, Claude |
| Claude model | Type a model ID, Choose… |
| Suggestions | claude-sonnet-5-6, claude-opus-5-6 |
| Effort | Low, Medium, High, Max |
| No key | Anthropic API key · Paste API key · Saves directly to this Mac’s Keychain. |
| Saved | ✓ Saved in Keychain · Replace… · Remove… |
| Replace confirmation | Replace the Anthropic API key? The key on your clipboard will replace the saved key in this Mac’s Keychain. Cancel, Paste and replace |
| Removing | Remove the Anthropic API key? You’ll need to paste a key again to use Claude on this Mac. Cancel, Remove key |
| Refused at startup | Anthropic rejected the API key. Replace it or switch to Ollama. |
| Unknown model at startup | Anthropic doesn’t recognize this model ID. Check it or choose another. |

Use one Paste API key button with no text field. Only read the clipboard on Paste API key or Paste and replace. Save directly to Keychain and show the saved state on success. Never display the key or a fragment. Cancel and failed replacements retain the old key. If the clipboard is empty, show “Copy your Anthropic API key, then try again.” Removing requires explicit confirmation. Switching providers or resetting preferences does not remove the saved key.

When Claude lacks a usable key, disable starting a Claude conversation. If Anthropic refuses the key at startup, return to the provider section, announce the error by the key, and preserve the other settings. If Anthropic doesn’t know the model ID, do the same with the error by the model ID, in the same style; this state has no capture. Do not treat a connection problem as a rejected key. Do not silently change providers.

## Preview

The controls above each window simulate startup refusals and saved states. Paste uses sample data only. No real clipboard, Keychain, account or model request is involved.
