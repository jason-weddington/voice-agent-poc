import { expect, test } from "@playwright/test";
import { captionWords, lesson } from "./furigana-fixture";

for (const [width, height] of [[668, 760], [400, 500], [1728, 1117]]) {
  test(`WebKit keeps the newest three complete lines at ${width} × ${height}`, async ({ page }) => {
    await page.setViewportSize({ width, height });
    await page.goto("/");
    const talk = page.getByRole("button", { name: "Talk", exact: true });
    await expect(talk).toBeEnabled();
    await page.getByRole("checkbox", { name: "Show captions" }).check();
    await talk.click();
    const area = page.locator(".captions");
    await expect(area).toBeAttached();
    await page.evaluate((fullscreen) => {
      window.__VOICE_AGENT_MOCK__?.setFullscreen(fullscreen);
      window.__VOICE_AGENT_MOCK__?.emitState("speaking");
    }, width === 1728);
    const fontSize = await area.evaluate((el) => getComputedStyle(el).fontSize);
    await page.evaluate(() => {
      const mock = window.__VOICE_AGENT_MOCK__;
      mock?.emitPhrase("Earlier words,", true);
      mock?.emitPhrase("学校から駅までの道を友達に説明してみましょう。".repeat(5), false);
      mock?.emitPhrase("then you try.", false);
    });
    await expect(page.locator(".caption-phrase")).toHaveCount(3);
    await expect(area).toHaveCSS("font-size", fontSize);
    const metrics = await page.locator(".caption-clip").evaluate((clip) => {
      const bounds = clip.getBoundingClientRect();
      const lines = Array.from(clip.querySelectorAll(".caption-phrase")).flatMap((phrase) => {
        const range = document.createRange();
        range.selectNodeContents(phrase);
        return Array.from(range.getClientRects());
      });
      return lines.map(({ top, bottom }) => ({
        inside: top >= bounds.top && bottom <= bounds.bottom,
        intersects: bottom > bounds.top && top < bounds.bottom,
      }));
    });
    expect(metrics.length).toBeGreaterThan(3);
    expect(metrics.slice(-3)).toEqual(Array.from({ length: 3 }, () => ({ inside: true, intersects: true })));
    expect(metrics.slice(0, -3).every((line) => !line.intersects)).toBe(true);
  });
}

for (const [width, height] of [[668, 760], [400, 500], [1728, 1117]]) {
  for (const warning of [false, true]) {
    test(`WebKit fits three ruby lines at ${width} × ${height}, warning ${warning}`, async ({ page }) => {
      await page.setViewportSize({ width, height });
      await page.goto("/");
      const talk = page.getByRole("button", { name: "Talk", exact: true });
      await expect(talk).toBeEnabled();
      await page.getByRole("checkbox", { name: "Show captions" }).check();
      await page.getByRole("checkbox", { name: "Show furigana" }).check();
      await talk.click();
      const area = page.locator(".captions.readings");
      await expect(area).toBeAttached();
      await page.evaluate(({ fullscreen, warning }) => {
        const mock = window.__VOICE_AGENT_MOCK__;
        mock?.setFullscreen(fullscreen);
        mock?.emitState("speaking");
        if (warning) mock?.emitMcpUnavailable(["tutor"]);
      }, { fullscreen: width === 1728, warning });
      for (const [index, words] of lesson.entries()) {
        await captionWords(page, words, index === 0);
      }
      await expect(area.locator("rt")).toHaveCount(9);
      const bounds = (await area.boundingBox())!;
      const orb = (await page.locator(".orb-canvas").boundingBox())!;
      expect(orb.y + orb.height).toBeLessThanOrEqual(bounds.y + 0.1);
      if (warning) {
        const notice = (await page.getByRole("alert").boundingBox())!;
        expect(bounds.y + bounds.height).toBeLessThan(notice.y);
        expect(notice.y + notice.height).toBeLessThan(height);
      }
      const clips = await area.locator(".caption-clip").evaluate((clip) => {
        const bounds = clip.getBoundingClientRect();
        const walker = document.createTreeWalker(clip, NodeFilter.SHOW_TEXT);
        const rects = Array.from(clip.querySelectorAll("rt"), (rt) => rt.getBoundingClientRect());
        for (let node = walker.nextNode(); node; node = walker.nextNode()) {
          if (!node.textContent?.trim()) continue;
          const range = document.createRange();
          range.selectNodeContents(node);
          rects.push(...range.getClientRects());
        }
        return rects
          .filter(({ left, right, top, bottom }) =>
            left < bounds.left - 0.1 || right > bounds.right + 0.1 ||
            top < bounds.top - 0.1 || bottom > bounds.bottom + 0.1)
          .map(({ left, right, top, bottom }) => ({ left, right, top, bottom, clip: bounds.toJSON() }));
      });
      expect(clips).toEqual([]);
    });
  }
}
