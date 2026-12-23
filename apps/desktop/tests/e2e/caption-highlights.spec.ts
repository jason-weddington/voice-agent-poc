import { expect, test, type Page } from "@playwright/test";
import { captionWords, verbSentence } from "./furigana-fixture";

test.use({ viewport: { width: 668, height: 760 }, deviceScaleFactor: 2 });

const highlightLabel = "Highlight words as they’re spoken";
const talk = (page: Page) => page.getByRole("button", { name: "Talk", exact: true });
const captions = (page: Page) => page.getByRole("checkbox", { name: "Show captions" });
const highlight = (page: Page) => page.getByRole("checkbox", { name: highlightLabel });

async function setup(page: Page): Promise<void> {
  await page.goto("/");
  await expect(talk(page)).toBeEnabled();
  await captions(page).check();
  await highlight(page).check();
}

async function speak(page: Page): Promise<void> {
  await talk(page).click();
  await expect(page.locator(".orb-stage")).toBeAttached();
  await page.evaluate(() => {
    const mock = window.__VOICE_AGENT_MOCK__;
    mock?.emitState("speaking");
    mock?.emitLevel("speaker", 0.08);
  });
}

test("highlight switch follows captions, persists while hidden, and resets", async ({ page }) => {
  await setup(page);
  await expect(highlight(page).locator("xpath=../preceding-sibling::*[1]")).toHaveText("Show captions");
  await expect(highlight(page).locator("xpath=../following-sibling::*[1]")).toHaveText("Show furigana");
  await captions(page).uncheck();
  await expect(highlight(page)).toHaveCount(0);
  await expect.poll(() => page.evaluate(() =>
    window.__VOICE_AGENT_MOCK__?.getSaveCalls().at(-1),
  )).toMatchObject({ show_captions: false, highlight_spoken_words: true });
  await page.reload();
  await captions(page).check();
  await expect(highlight(page)).toBeChecked();
  await page.getByRole("button", { name: "Reset to defaults" }).click();
  await page.getByRole("dialog").getByRole("button", { name: "Reset", exact: true }).click();
  await captions(page).check();
  await expect(highlight(page)).not.toBeChecked();
});

test("recognizer comes first, then word timing can cancel, fail, and retry", async ({ page }) => {
  await page.goto("/");
  await expect(talk(page)).toBeEnabled();
  await page.evaluate(() => {
    window.__VOICE_AGENT_MOCK__?.setRecognizerSize("Japanese", 2_190_000_000);
    window.__VOICE_AGENT_MOCK__?.setAlignerSize(1_840_000_000);
  });
  await page.getByRole("button", { name: "Add language" }).click();
  await page.getByRole("option", { name: "Japanese" }).click();
  await captions(page).check();
  await highlight(page).check();
  const checks = () => page.evaluate(() => window.__VOICE_AGENT_MOCK__?.getAlignerCalls());
  expect(await checks()).toMatchObject({ checks: 0, downloads: 0 });
  await page.getByRole("button", { name: /Download speech recognition/ }).click();
  await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.finishRecognizerDownload("installed"));
  const download = page.getByRole("button", { name: "Download word timing (1.84 GB)" });
  await expect(page.getByText("Voice Agent needs a one-time download to highlight words as they’re spoken.")).toBeVisible();
  await download.click();
  await expect(page.getByText("Downloading word timing…")).toBeVisible();
  await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.emitAlignerProgress(42));
  await expect(page.getByRole("progressbar")).toHaveAttribute("value", "42");
  await page.getByRole("button", { name: "Cancel", exact: true }).click();
  await download.click();
  await page.evaluate(() => {
    const mock = window.__VOICE_AGENT_MOCK__;
    mock?.setAlignerSize(12_000_000);
    mock?.finishAlignerDownload("failed");
  });
  await expect(page.getByRole("alert")).toHaveText("Couldn’t download word timing. Try again.");
  await page.getByRole("button", { name: "Retry download (0.01 GB)" }).click();
  await highlight(page).uncheck();
  await expect(page.getByRole("button", { name: /^Talk/ })).toBeEnabled();
  await expect.poll(checks).toMatchObject({ cancellations: 2 });
});

test("Translate skips word timing and ignores word events", async ({ page }) => {
  await page.goto("/");
  await page.getByRole("radio", { name: "Translate", exact: true }).check();
  await page.getByRole("option", { name: "Japanese", exact: true }).click();
  await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.setAlignerSize(1_840_000_000));
  await captions(page).check();
  await highlight(page).check();
  await page.getByRole("button", { name: "Translate English into Japanese", exact: true }).click();
  await expect(page.locator(".orb-stage")).toBeAttached();
  await page.evaluate(() => {
    const mock = window.__VOICE_AGENT_MOCK__;
    mock?.emitState("speaking");
    mock?.emitPhrase("駅はどこですか。", true);
    mock?.emitWord(0, 1);
  });
  await expect(page.locator(".caption-phrase")).toHaveText("駅はどこですか。");
  await expect(page.locator(".active-word")).toHaveCount(0);
  expect(await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.getAlignerCalls()))
    .toMatchObject({ checks: 0, downloads: 0 });
});

for (const [flame, color, start, end, spoken] of [
  ["Indigo", "rgb(134, 220, 255)", 0, 2, "私は"],
  ["Violet", "rgb(239, 174, 255)", 5, 8, "言葉を"],
  ["Jade", "rgb(131, 245, 188)", 5, 12, "言葉を覚えます"],
  ["Ember", "rgb(255, 193, 122)", 0, 2, "私は"],
] as const) {
  test(`spoken word uses ${flame} and clears at reply completion`, async ({ page }) => {
    await setup(page);
    await page.getByRole("radio", { name: flame, exact: true }).check();
    await speak(page);
    await page.evaluate(() => {
      const mock = window.__VOICE_AGENT_MOCK__;
      mock?.emitPhrase("私は新しい言葉を覚えます。", true);
    });
    await expect(page.locator(".active-word")).toHaveCount(0);
    await page.evaluate(([start, end]) => window.__VOICE_AGENT_MOCK__?.emitWord(start, end), [start, end]);
    const active = page.locator(".active-word");
    await expect(active).toHaveText(spoken);
    await expect(active).toHaveCSS("transition-duration", "0.045s");
    const outgoing = await active.elementHandle();
    await expect(active).toHaveCSS("color", color);
    await expect(active).not.toHaveCSS("text-shadow", "none");
    await expect(page.locator(".caption-phrase")).toHaveCSS("opacity", "1");
    await page.screenshot({ path: `test-results/caption-highlights-${flame.toLowerCase()}.png` });
    await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.emitWord(2, 5));
    await expect(active).toHaveText("新しい");
    expect(await outgoing?.evaluate((node) => ({
      connected: node.isConnected,
      text: node.textContent,
      duration: getComputedStyle(node).transitionDuration,
    }))).toEqual({ connected: true, text: spoken, duration: "0.125s, 0.125s" });
    await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.emitState("idle"));
    await expect(active).toHaveCount(0);
  });
}

test("ruby takes the whole word’s tint with no glow or reduced-motion transition", async ({ page }) => {
  await page.emulateMedia({ reducedMotion: "reduce" });
  await setup(page);
  await page.getByRole("checkbox", { name: "Show furigana" }).check();
  await speak(page);
  await captionWords(page, verbSentence);
  await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.emitWord(9, 10));
  const active = page.locator(".active-word");
  await expect(active.getByText("おぼ", { exact: true })).toHaveCSS("color", "rgb(134, 220, 255)");
  await expect(active.locator("rt")).toHaveCSS("text-shadow", "none");
  await expect(active).toHaveCSS("transition-duration", "0s");
  await page.screenshot({ path: "test-results/caption-highlights-furigana.png" });
  await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.emitState("listening"));
  await expect(active).toHaveCount(0);
});


test("captures Setup with all three caption switches on", async ({ page }) => {
  await setup(page);
  const furigana = page.getByRole("checkbox", { name: "Show furigana" });
  await furigana.check();
  await furigana.scrollIntoViewIfNeeded();
  await expect(talk(page)).toBeEnabled();
  await page.screenshot({ path: "test-results/caption-highlights-setup.png" });
});
