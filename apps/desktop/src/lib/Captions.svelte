<script lang="ts">
  import { onDestroy } from "svelte";
  import type { VoicePhrasePayload, VoiceState } from "./types";

  let { showFurigana }: { showFurigana: boolean } = $props();

  let phrases = $state<{
    id: number;
    text: string;
    lang?: "ja";
    words: VoicePhrasePayload["words"];
  }[]>([]);
  let fading = $state(false);
  let timer: ReturnType<typeof setTimeout> | undefined;
  let nextId = 0;

  export function clear(): void {
    clearTimeout(timer);
    phrases = [];
    fading = false;
  }

  export function append({ text, starts_sentence, words }: VoicePhrasePayload): void {
    clearTimeout(timer);
    fading = false;
    const lang = /[\p{Script=Hiragana}\p{Script=Katakana}\p{Script=Han}]/u.test(text)
      ? "ja"
      : undefined;
    const phrase = { id: nextId++, text, lang, words } as const;
    phrases = starts_sentence ? [phrase] : [...phrases, phrase];
  }

  export function transition(previous: VoiceState, next: VoiceState): void {
    if (next === "listening") {
      clear();
    } else if (previous === "speaking" && (next === "idle" || next === "thinking")) {
      clearTimeout(timer);
      timer = setTimeout(() => {
        if (matchMedia("(prefers-reduced-motion: reduce)").matches) {
          clear();
        } else {
          fading = true;
          timer = setTimeout(clear, 360);
        }
      }, 1250);
    }
  }

  onDestroy(() => clearTimeout(timer));
</script>

<div class="captions" class:readings={showFurigana} class:fading>
  <div class="caption-clip">
    <div class="caption-sentence">
      {#each phrases as phrase (phrase.id)}
        <div class="caption-phrase" lang={phrase.lang} dir="auto">
          {#if showFurigana && phrase.words?.length}
            {#each phrase.words as word, wordIndex (wordIndex)}
              <span class:caption-word={word.parts.some((part) => part.reading !== null)}>
                {#each word.parts as part, partIndex (partIndex)}
                  {#if part.reading !== null}<ruby>{part.text}<rt>{part.reading}</rt></ruby>
                  {:else}{part.text}{/if}
                {/each}
              </span>
            {/each}
          {:else}
            {phrase.text}
          {/if}
        </div>
      {/each}
    </div>
  </div>
</div>
