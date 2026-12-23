import { expect, test, type Page } from "@playwright/test";
import { captionWords, lesson, verb, verbSentence } from "./furigana-fixture";

const first = "昨日覚えた言葉を使って、";
const second = "学校から駅までの道を友達に説明してみましょう。";

async function start(page: Page, enabled = true): Promise<void> {
  await page.goto("/");
  const talk = page.getByRole("button", { name: "Talk", exact: true });
  await expect(talk).toBeEnabled();
  if (enabled) {
    await page.getByRole("checkbox", { name: "Show captions" }).check();
  }
  await talk.click();
  await expect(page.locator(".orb-stage")).toBeAttached();
  await state(page, "speaking");
}

async function state(page: Page, value: "idle" | "speaking" | "listening" | "thinking"): Promise<void> {
  await page.evaluate((next) => window.__VOICE_AGENT_MOCK__?.emitState(next), value);
  await expect(page.locator(".orb-stage")).toHaveAttribute("data-voice-state", value);
}

async function phrase(page: Page, text: string, startsSentence: boolean): Promise<void> {
  await page.evaluate(([value, starts]) => {
    window.__VOICE_AGENT_MOCK__?.emitPhrase(value, starts);
  }, [text, startsSentence] as const);
}

test("caption switch follows Voice direction, persists and resets", async ({ page }) => {
  await page.goto("/");
  await expect(page.getByRole("button", { name: "Talk", exact: true })).toBeEnabled();
  const checkbox = page.locator("fieldset").filter({
    has: page.getByRole("heading", { name: "Voice", exact: true }),
  }).getByRole("checkbox", { name: "Show captions" });
  const followsDirection = await checkbox.evaluate((input) =>
    input.closest("label")?.previousElementSibling?.querySelector("#tts-instruct") instanceof HTMLTextAreaElement,
  );
  expect(followsDirection).toBe(true);
  await expect(checkbox).not.toBeChecked();
  await checkbox.check();
  await expect.poll(() => page.evaluate(() =>
    window.__VOICE_AGENT_MOCK__?.getSaveCalls().at(-1)?.show_captions,
  )).toBe(true);
  await page.reload();
  await expect(checkbox).toBeChecked();
  await page.getByRole("button", { name: "Reset to defaults" }).click();
  await page.getByRole("dialog").getByRole("button", { name: "Reset", exact: true }).click();
  await expect(checkbox).not.toBeChecked();
});

test("audible phrases build a sentence, then replace it and clear on Escape", async ({ page }) => {
  await start(page);
  const captions = page.locator(".caption-phrase");
  await phrase(page, first, true);
  await expect(captions).toHaveText([first]);
  await expect(captions.first()).toHaveAttribute("lang", "ja");
  await expect(captions.first()).toHaveCSS("font-family", /Hiragino Mincho ProN/);
  await phrase(page, second, false);
  await expect(captions).toHaveText([first, second]);
  await expect(captions.first()).toHaveCSS("opacity", "1");
  expect((await captions.nth(1).boundingBox())!.y).toBeGreaterThan((await captions.first().boundingBox())!.y);
  await phrase(page, "Now you try.", true);
  await expect(captions).toHaveText(["Now you try."]);
  await expect(captions.first()).not.toHaveAttribute("lang", /.+/);
  await expect(captions.first()).toHaveCSS("font-family", /Georgia/);
  await page.keyboard.press("Escape");
  await expect(captions).toHaveCount(0);
  await page.getByRole("button", { name: "Talk", exact: true }).click();
  await expect(page.locator(".captions")).toBeAttached();
  await expect(captions).toHaveCount(0);
});

for (const next of ["idle", "thinking"] as const) {
  test(`caption holds and fades when speaking changes to ${next}`, async ({ page }) => {
    await start(page);
    await page.clock.install();
    await page.clock.pauseAt(new Date(Date.now() + 1000));
    await phrase(page, first, true);
    await state(page, next);
    const area = page.locator(".captions");
    await page.clock.fastForward(1249);
    await expect(area).toHaveCSS("opacity", "1");
    await expect(area).toContainText(first);
    await page.clock.fastForward(1);
    await expect(area).toHaveClass(/fading/);
    await expect(area).toHaveCSS("transition-duration", "0.36s");
    await expect.poll(() => area.evaluate((el) => Number(getComputedStyle(el).opacity))).toBeLessThan(1);
    await expect(area).toContainText(first);
    await page.clock.fastForward(360);
    await expect(page.locator(".caption-phrase")).toHaveCount(0);
  });
}

for (const elapsed of [500, 1350]) {
  test(`new phrase cancels the reply fade at ${elapsed} ms`, async ({ page }) => {
    await start(page);
    await page.clock.install();
    await page.clock.pauseAt(new Date(Date.now() + 1000));
    await phrase(page, first, true);
    await state(page, "idle");
    await page.clock.fastForward(elapsed);
    const area = page.locator(".captions");
    if (elapsed >= 1250) {
      await expect(area).toHaveClass(/fading/);
    } else {
      await expect(area).not.toHaveClass(/fading/);
    }
    await phrase(page, second, false);
    await expect(page.locator(".captions")).toHaveCSS("opacity", "1");
    await page.clock.fastForward(1610);
    await expect(page.locator(".caption-phrase")).toHaveText([first, second]);
  });
}

for (const fromHold of [false, true]) {
  test(`Listening clears captions immediately ${fromHold ? "during hold" : "during playback"}`, async ({ page }) => {
    await start(page);
    await page.clock.install();
    await page.clock.pauseAt(new Date(Date.now() + 1000));
    await phrase(page, first, true);
    if (fromHold) {
      await state(page, "idle");
      await page.clock.fastForward(500);
    }
    await state(page, "listening");
    await expect(page.locator(".caption-phrase")).toHaveCount(0);
  });
}

test("reduced motion removes caption animations and transitions", async ({ page }) => {
  await page.emulateMedia({ reducedMotion: "reduce" });
  await start(page);
  await phrase(page, first, true);
  await expect(page.locator(".caption-phrase")).toHaveCSS("animation-name", "none");
  await expect(page.locator(".captions")).toHaveCSS("transition-duration", "0s");
});

test("caption elements are absent when the setting is off", async ({ page }) => {
  await start(page, false);
  await phrase(page, first, true);
  await expect(page.locator(".captions")).toHaveCount(0);
});

test("full screen scales captions and keeps them below the orb", async ({ page }) => {
  await page.setViewportSize({ width: 1728, height: 1117 });
  await start(page);
  await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.setFullscreen(true));
  await expect(page.locator(".app-shell")).toHaveAttribute("data-fullscreen", "true");
  const area = page.locator(".captions");
  const font = await area.evaluate((el) => parseFloat(getComputedStyle(el).fontSize));
  expect(font).toBeGreaterThanOrEqual(40);
  expect(font).toBeLessThanOrEqual(42);
  const orb = (await page.locator(".orb-canvas").boundingBox())!;
  expect(orb.y + orb.height).toBeLessThanOrEqual((await area.boundingBox())!.y + 0.1);
});

test.describe("window capture", () => {
  test.use({ viewport: { width: 668, height: 760 }, deviceScaleFactor: 2 });

  test("caption layout and speaking capture match the reference size", async ({ page }) => {
    await start(page);
    await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.emitLevel("speaker", 0.08));
    await phrase(page, first, true);
    await phrase(page, second, false);
    const orb = (await page.locator(".orb-canvas").boundingBox())!;
    const caption = (await page.locator(".captions").boundingBox())!;
    for (const [actual, expected] of [
      [orb.width, 577.6], [orb.height, 577.6], [caption.width, 616],
      [caption.height, 136], [caption.x, 26], [caption.y, 608],
    ]) {
      expect(Math.abs(actual - expected)).toBeLessThanOrEqual(2);
    }
    await expect(page.locator(".caption-phrase").last()).toHaveCSS("opacity", "1");
    await page.screenshot({ path: "test-results/captions-lines.png" });
  });
});

test("furigana is saved, hidden with captions off, and cleared by reset", async ({ page }) => {
  await page.goto("/");
  await expect(page.getByRole("button", { name: "Talk", exact: true })).toBeEnabled();
  const captions = page.getByRole("checkbox", { name: "Show captions" });
  const furigana = page.getByRole("checkbox", { name: "Show furigana" });
  await expect(furigana).toHaveCount(0);
  await captions.check();
  await expect(furigana).not.toBeChecked();
  await furigana.check();
  await captions.uncheck();
  await expect(furigana).toHaveCount(0);
  await expect.poll(() => page.evaluate(() => window.__VOICE_AGENT_MOCK__?.getSaveCalls().at(-1)))
    .toMatchObject({ show_captions: false, show_furigana: true });
  await page.reload();
  await expect(page.getByRole("button", { name: "Talk", exact: true })).toBeEnabled();
  await expect(furigana).toHaveCount(0);
  await captions.check();
  await expect(furigana).toBeChecked();
  await page.getByRole("button", { name: "Reset to defaults" }).click();
  await page.getByRole("dialog").getByRole("button", { name: "Reset", exact: true }).click();
  await expect(captions).not.toBeChecked();
  await captions.check();
  await expect(furigana).not.toBeChecked();
});

test("furigana renders just the supplied readings and falls back to plain text", async ({ page }) => {
  await start(page);
  const area = page.locator(".captions");
  const caption = area.locator(".caption-phrase");
  await captionWords(page, verb);
  await expect(area).not.toHaveClass(/readings/);
  await expect(caption).toHaveText("覚えます");
  await expect(caption.locator("ruby")).toHaveCount(0);

  await page.keyboard.press("Escape");
  await page.getByRole("checkbox", { name: "Show furigana" }).check();
  await page.getByRole("button", { name: "Talk", exact: true }).click();
  await expect(area).toHaveClass(/readings/);
  await state(page, "speaking");
  await captionWords(page, [
    { parts: [{ text: "Say ", reading: null }] }, ...verb, { parts: [{ text: "。", reading: null }] },
  ]);
  await expect(caption.locator("ruby")).toHaveCount(1);
  await expect(caption.locator("ruby")).toHaveText("覚おぼ");
  await expect(caption.locator("rt")).toHaveText("おぼ");
  expect(await caption.textContent()).toBe("Say 覚おぼえます。");
  await phrase(page, "未登録の漢字。", true);
  await expect(caption).toHaveText("未登録の漢字。");
  await expect(caption.locator("ruby")).toHaveCount(0);
  const reservedHeight = (await area.boundingBox())!.height;
  await phrase(page, "Now you try.", true);
  await expect(caption).toHaveText("Now you try.");
  expect((await area.boundingBox())!.height).toBe(reservedHeight);
});

for (const [name, width, height, warning] of [
  ["setup", 668, 760, false], ["lines", 668, 760, false],
  ["verb", 668, 760, false], ["warning", 668, 760, true],
  ["window", 419, 720, false], ["window-warning", 419, 720, true],
] as const) {
  test.describe(`furigana ${name} capture`, () => {
    test.use({ viewport: { width, height }, deviceScaleFactor: 2 });

    test("captures the approved state", async ({ page }) => {
      await page.goto("/");
      const talk = page.getByRole("button", { name: "Talk", exact: true });
      await expect(talk).toBeEnabled();
      await page.getByRole("checkbox", { name: "Show captions" }).check();
      const furigana = page.getByRole("checkbox", { name: "Show furigana" });
      await furigana.check();
      if (name === "setup") {
        await furigana.scrollIntoViewIfNeeded();
      } else {
        await talk.click();
        await expect(page.locator(".captions")).toHaveClass(/readings/);
        if (width === 668) {
          const height = (await page.locator(".captions").boundingBox())!.height;
          expect(height).toBeCloseTo(164, 0);
        }
        await state(page, "speaking");
        await page.evaluate((warning) => {
          const mock = window.__VOICE_AGENT_MOCK__;
          mock?.emitLevel("speaker", 0.08);
          if (warning) mock?.emitMcpUnavailable(["tutor"]);
        }, warning);
        for (const [index, words] of (name === "verb" ? [verbSentence] : lesson).entries()) {
          await captionWords(page, words, index === 0);
        }
        await expect(page.locator(".caption-phrase").last()).toHaveCSS("opacity", "1");
      }
      await page.screenshot({ path: `test-results/furigana-${name}.png` });
    });
  });
}
