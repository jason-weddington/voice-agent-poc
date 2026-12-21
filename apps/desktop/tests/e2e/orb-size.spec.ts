import { expect, test, type Locator } from "@playwright/test";

async function canvasBox(canvas: Locator): Promise<{ width: number; height: number }> {
  const box = await canvas.boundingBox();
  if (!box) {
    throw new Error("orb canvas has no bounding box");
  }
  return { width: box.width, height: box.height };
}

test.describe("Orb size", () => {
  test("full screen at 1728×1117 fills the screen height", async ({ page }) => {
    await page.setViewportSize({ width: 1728, height: 1117 });
    await page.goto("/");
    await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.setFullscreen(true));
    await expect(page.locator(".app-shell")).toHaveAttribute(
      "data-fullscreen",
      "true",
    );
    const talk = page.getByRole("button", { name: "Talk" });
    await expect(talk).toBeEnabled();
    await talk.click();
    const canvas = page.locator(".orb-canvas");
    await expect(canvas).toBeVisible();
    const box = await canvasBox(canvas);
    expect(box.width).toBeGreaterThanOrEqual(1116);
    expect(box.width).toBeLessThanOrEqual(1118);
    expect(box.height).toBeGreaterThanOrEqual(1116);
    expect(box.height).toBeLessThanOrEqual(1118);
  });

  test("windowed at 668×760 keeps the base size", async ({ page }) => {
    await page.setViewportSize({ width: 668, height: 760 });
    await page.goto("/");
    await expect(page.locator(".app-shell")).toHaveAttribute(
      "data-fullscreen",
      "false",
    );
    const talk = page.getByRole("button", { name: "Talk" });
    await expect(talk).toBeEnabled();
    await talk.click();
    const canvas = page.locator(".orb-canvas");
    await expect(canvas).toBeVisible();
    const box = await canvasBox(canvas);
    expect(box.width).toBeGreaterThanOrEqual(613.56);
    expect(box.width).toBeLessThanOrEqual(615.56);
    expect(box.height).toBeGreaterThanOrEqual(613.56);
    expect(box.height).toBeLessThanOrEqual(615.56);
  });
});
