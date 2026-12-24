import { expect, test, type Page } from "@playwright/test";

async function openSetup(page: Page, width: number, height: number, fullscreen: boolean) {
  await page.setViewportSize({ width, height });
  await page.goto("/");
  await expect(page.locator("#tts-model")).toBeVisible();
  if (fullscreen) {
    await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.setFullscreen(true));
    await expect(page.locator(".app-shell")).toHaveAttribute("data-fullscreen", "true");
  }
  const advanced = page.locator("details.advanced, details").first();
  if (!(await advanced.evaluate((d) => (d as HTMLDetailsElement).open))) {
    await page.locator("summary", { hasText: "Advanced" }).click();
  }
}

type Overflow = { id: string; left: number; right: number; clipLeft: number; clipRight: number };

async function ringOverflows(page: Page): Promise<{ checked: number; bad: Overflow[] }> {
  const count = await page.evaluate(
    () =>
      document.querySelectorAll(
        ".setup-fields input, .setup-fields textarea, .setup-fields button, .setup-fields summary",
      ).length,
  );
  const bad: Overflow[] = [];
  let checked = 0;
  for (let i = 0; i < count; i++) {
    const r = await page.evaluate((i) => {
      const el = document.querySelectorAll<HTMLElement>(
        ".setup-fields input, .setup-fields textarea, .setup-fields button, .setup-fields summary",
      )[i];
      if (!el || (el as HTMLInputElement).disabled) return null;
      const fields = document.querySelector(".setup-fields") as HTMLElement;
      el.focus();
      const ringEl = (el.closest(".levels label, .swatches label") as HTMLElement | null) ?? el;
      const box = ringEl.getBoundingClientRect();
      if (box.width === 0) return null;
      const cs = getComputedStyle(ringEl);
      const grow =
        cs.outlineStyle === "none"
          ? 0
          : parseFloat(cs.outlineWidth) + parseFloat(cs.outlineOffset);
      const f = fields.getBoundingClientRect();
      const clipLeft = f.left + fields.clientLeft;
      return {
        id: el.id || el.textContent?.trim().slice(0, 20) || el.tagName,
        left: box.left - Math.max(grow, 0),
        right: box.right + Math.max(grow, 0),
        clipLeft,
        clipRight: clipLeft + fields.clientWidth,
      };
    }, i);
    if (!r) continue;
    checked++;
    if (r.left < r.clipLeft - 0.01 || r.right > r.clipRight + 0.01) bad.push(r);
  }
  return { checked, bad };
}

const configs = [
  { name: "full screen 1440x900", w: 1440, h: 900, fs: true },
  { name: "windowed 668x760", w: 668, h: 760, fs: false },
  { name: "windowed 480x760", w: 480, h: 760, fs: false },
];

test.describe("Setup focus rings", () => {
  for (const c of configs) {
    test(`every control's ring stays inside the clip: ${c.name}`, async ({ page }) => {
      await openSetup(page, c.w, c.h, c.fs);
      const { checked, bad } = await ringOverflows(page);
      expect(checked).toBeGreaterThan(5);
      expect(bad).toEqual([]);
    });
  }

  test("#ollama-model shows a whole ring in full screen", async ({ page }) => {
    await openSetup(page, 1440, 900, true);
    const field = page.locator("#ollama-model");
    await field.focus();
    expect(await field.evaluate((e) => e.matches(":focus-visible"))).toBe(true);
    await page.screenshot({ path: "test-results/focus-ring-fullscreen-ollama.png" });
    const m = await field.evaluate((e) => {
      const cs = getComputedStyle(e);
      const f = document.querySelector(".setup-fields") as HTMLElement;
      const fr = f.getBoundingClientRect();
      return {
        ring: e.getBoundingClientRect().right + parseFloat(cs.outlineWidth) + parseFloat(cs.outlineOffset),
        clip: fr.left + f.clientLeft + f.clientWidth,
      };
    });
    expect(m.ring).toBeLessThanOrEqual(m.clip + 0.01);
  });

  test("field positions and widths are unchanged", async ({ page }) => {
    const expected = {
      full: { ollama: { left: 188, width: 1116.421875 }, tts: { left: 188, width: 1116.421875 } },
      win: { ollama: { left: 166, width: 388.421875 }, tts: { left: 166, width: 388.421875 } },
    };
    const rect = (id: string) =>
      page.locator(id).evaluate((e) => {
        const r = e.getBoundingClientRect();
        return { left: r.left, width: r.width };
      });
    await openSetup(page, 1440, 900, true);
    const fullOllama = await rect("#ollama-model");
    const ft = await rect("#tts-model");
    expect(Math.abs(fullOllama.left - expected.full.ollama.left)).toBeLessThanOrEqual(0.5);
    expect(Math.abs(fullOllama.width - expected.full.ollama.width)).toBeLessThanOrEqual(0.5);
    await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.setFullscreen(false));
    await page.setViewportSize({ width: 668, height: 760 });
    const wo = await rect("#ollama-model");
    const wt = await rect("#tts-model");
    expect(Math.abs(wo.left - expected.win.ollama.left)).toBeLessThanOrEqual(0.5);
    expect(Math.abs(wo.width - expected.win.ollama.width)).toBeLessThanOrEqual(0.5);
    expect(Math.abs(ft.left - expected.full.tts.left)).toBeLessThanOrEqual(0.5);
    expect(Math.abs(ft.width - expected.full.tts.width)).toBeLessThanOrEqual(0.5);
    expect(Math.abs(wt.left - expected.win.tts.left)).toBeLessThanOrEqual(0.5);
    expect(Math.abs(wt.width - expected.win.tts.width)).toBeLessThanOrEqual(0.5);
  });
});
