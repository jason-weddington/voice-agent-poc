import type { Page } from "@playwright/test";
import type { VoicePhraseWord } from "../../src/lib/types";

const word = (text: string, reading: string | null = null, ending = ""): VoicePhraseWord => ({
  parts: ending ? [{ text, reading }, { text: ending, reading: null }] : [{ text, reading }],
});

export const lesson = [
  [word("昨日", "きのう"), word("覚", "おぼ", "えた"), word("言葉", "ことば", "を"), word("使", "つか", "って、")],
  [word("学校", "がっこう"), word("から"), word("駅", "えき"), word("までの"), word("道", "みち", "を")],
  [word("友達", "ともだち", "に"), word("説明", "せつめい"), word("してみましょう。")],
];

export const verb = [word("覚", "おぼ", "えます")];

export const verbSentence = [
  word("私", "わたし", "は"), word("新", "あたら", "しい"), word("言葉", "ことば", "を"),
  ...verb, word("。"),
];

export async function captionWords(page: Page, words: VoicePhraseWord[], starts = true): Promise<void> {
  const text = words.flatMap((item) => item.parts.map((part) => part.text)).join("");
  await page.evaluate(([text, starts, words]) => {
    window.__VOICE_AGENT_MOCK__?.emitPhrase(text, starts, words);
  }, [text, starts, words] as const);
}
