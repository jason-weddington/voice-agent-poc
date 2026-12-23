<script lang="ts">
  import { onDestroy } from "svelte";
  import type { FlameColor } from "./orb";
  import type { VoicePhrasePayload, VoiceState, VoiceWordPayload } from "./types";

  let { showFurigana, flameColor, highlightEnabled }: {
    showFurigana: boolean;
    flameColor: FlameColor;
    highlightEnabled: boolean;
  } = $props();

  interface CaptionPhrase {
    id: number;
    text: string;
    lang?: "ja";
    timedRanges: VoiceWordPayload[];
    words: { parts: NonNullable<VoicePhrasePayload["words"]>[number]["parts"]; start: number; end: number }[] | undefined;
  }

  let phrases = $state<CaptionPhrase[]>([]);
  let highlight = $state<VoiceWordPayload | null>(null);

  export function highlightWord(word: VoiceWordPayload): void {
    const phrase = phrases.at(-1);
    if (highlightEnabled && phrase && word &&
      Number.isInteger(word.start) && Number.isInteger(word.end) &&
      word.start >= 0 && word.end > word.start && word.end <= phrase.text.length) {
      if (!showFurigana || !phrase.words?.length) {
        const before = phrase.timedRanges.filter((range) => range.end <= word.start);
        const after = phrase.timedRanges.filter((range) => range.start >= word.end);
        phrase.timedRanges = [...before, word, ...after];
      }
      highlight = word;
    }
  }

  let fading = $state(false);
  let timer: ReturnType<typeof setTimeout> | undefined;
  let nextId = 0;

  export function clear(): void {
    clearTimeout(timer);
    phrases = [];
    highlight = null;
    fading = false;
  }

  export function append({ text, starts_sentence, words }: VoicePhrasePayload): void {
    clearTimeout(timer);
    fading = false;
    const lang = /[\p{Script=Hiragana}\p{Script=Katakana}\p{Script=Han}]/u.test(text)
      ? "ja"
      : undefined;
    highlight = null;
    let offset = 0;
    const positionedWords = words?.map(({ parts }) => {
      const start = offset;
      for (const part of parts) offset += part.text.length;
      return { parts, start, end: offset };
    });
    const phrase: CaptionPhrase = { id: nextId++, text, lang, words: positionedWords, timedRanges: [] };
    phrases = starts_sentence ? [phrase] : [...phrases, phrase];
  }

  export function transition(previous: VoiceState, next: VoiceState): void {
    if (next !== "speaking") highlight = null;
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

<div class="captions" data-flame={flameColor} class:readings={showFurigana} class:fading>
  <div class="caption-clip">
    <div class="caption-sentence">
      {#each phrases as phrase (phrase.id)}
        {@const active = highlightEnabled && phrase.id === phrases.at(-1)?.id ? highlight : null}
        <div class="caption-phrase" class:lit={active !== null} lang={phrase.lang} dir="auto">
          {#if showFurigana && phrase.words?.length}
            {#each phrase.words as word, wordIndex (wordIndex)}
              <span
                class:caption-word={word.parts.some((part) => part.reading !== null)}
                class:timed-word={highlightEnabled}
                class:active-word={active !== null && word.start < active.end && word.end > active.start}
              >
                {#each word.parts as part, partIndex (partIndex)}
                  {#if part.reading !== null}<ruby>{part.text}<rt>{part.reading}</rt></ruby>
                  {:else}{part.text}{/if}
                {/each}
              </span>
            {/each}
          {:else if highlightEnabled && phrase.timedRanges.length}
            {#each phrase.timedRanges as range, index (`${range.start}:${range.end}`)}{phrase.text.slice(phrase.timedRanges[index - 1]?.end ?? 0, range.start)}<span class="timed-word" class:active-word={active?.start === range.start && active.end === range.end}>{phrase.text.slice(range.start, range.end)}</span>{/each}{phrase.text.slice(phrase.timedRanges.at(-1)?.end)}
          {:else}
            {phrase.text}
          {/if}
        </div>
      {/each}
    </div>
  </div>
</div>
