import { expect, test, type Locator } from "@playwright/test";

function horizontalRect(locator: Locator) {
  return locator.evaluate((element) => {
    const { left, right, width } = element.getBoundingClientRect();
    return { left, right, width };
  });
}

const layouts = [
  { width: 1728, height: 1117, fullscreen: true, left: 164, formWidth: 1400, padding: 0, label: 140 },
  { width: 1280, height: 800, fullscreen: true, left: 48, formWidth: 1184, padding: 0, label: 140 },
  { width: 1452, height: 900, fullscreen: false, left: 0, formWidth: 1452, padding: 26, label: 140 },
  { width: 668, height: 760, fullscreen: false, left: 0, formWidth: 668, padding: 26, label: 140 },
  { width: 480, height: 760, fullscreen: false, left: 0, formWidth: 480, padding: 16, label: 0 },
];

for (const layout of layouts) {
  const { width, height, fullscreen, left, formWidth, padding, label } = layout;
  test(`Setup widths at ${width}x${height} ${fullscreen ? "full screen" : "windowed"}`, async ({
    page,
  }) => {
    await page.setViewportSize({ width, height });
    await page.goto("/");
    await expect(page.locator("#tts-model")).toBeVisible();
    await page.evaluate((value) => window.__VOICE_AGENT_MOCK__?.setFullscreen(value), fullscreen);
    await expect(page.locator(".app-shell")).toHaveAttribute("data-fullscreen", String(fullscreen));
    await page.locator("summary", { hasText: "Advanced" }).click();

    const right = left + formWidth;
    await expect(horizontalRect(page.locator(".setup-form"))).resolves.toEqual({
      left,
      right,
      width: formWidth,
    });

    const talk = page.locator(".setup-footer").getByRole("button", { name: "Talk", exact: true });
    await expect(horizontalRect(talk)).resolves.toEqual({
      left: left + padding,
      right: right - padding,
      width: formWidth - 2 * padding,
    });

    const scrollbar = await page.locator(".setup-fields").evaluate(
      (fields) => fields.getBoundingClientRect().width - fields.clientWidth,
    );
    for (const selector of ["#system-prompt", "#mcp", ".field-row > .levels", ".swatches"]) {
      const controls = page.locator(selector);
      await expect(controls.first()).toBeVisible();
      for (const control of await controls.all()) {
        const box = await horizontalRect(control);
        expect(box.left, selector).toBeCloseTo(left + padding + label, 0);
        expect(box.right, selector).toBeCloseTo(right - padding - scrollbar, 0);
        expect(box.width, selector).toBeCloseTo(formWidth - 2 * padding - label - scrollbar, 0);
      }
    }
  });
}
