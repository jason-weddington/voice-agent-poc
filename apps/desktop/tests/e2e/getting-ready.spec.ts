import { expect, test, type Page } from "@playwright/test";

async function pressTalk(page: Page): Promise<void> {
  await page.goto("/");
  const talk = page.getByRole("button", { name: "Talk" });
  await expect(talk).toBeEnabled();
  await talk.click();
}

test.describe("Getting ready orb", () => {
  test("shows Getting ready while starting and Voice conversation once ready", async ({
    page,
  }) => {
    await pressTalk(page);
    const stage = page.locator(".orb-stage");
    const canvas = page.locator(".orb-canvas");
    await expect(stage).toHaveAttribute("data-voice-state", "starting");
    await expect(canvas).toHaveAttribute("aria-label", "Getting ready");

    await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.emitState("idle"));
    await expect(stage).toHaveAttribute("data-voice-state", "idle");
    await expect(canvas).toHaveAttribute("aria-label", "Voice conversation");
  });

  test("a startup failure fades the orb, then returns to Setup with the error and Talk focused", async ({
    page,
  }) => {
    await pressTalk(page);
    await expect(page.locator(".orb-stage")).toHaveAttribute(
      "data-voice-state",
      "starting",
    );
    await page.evaluate(() =>
      window.__VOICE_AGENT_MOCK__?.emitEnded("microphone unavailable"),
    );
    const talk = page.getByRole("button", { name: "Talk" });
    await expect(talk).toBeVisible();
    await expect(talk).toBeFocused();
    await expect(page.getByRole("alert")).toContainText(
      "microphone unavailable",
    );
  });

  test("Escape while starting returns to Setup without an error", async ({
    page,
  }) => {
    await pressTalk(page);
    await expect(page.locator(".orb-stage")).toHaveAttribute(
      "data-voice-state",
      "starting",
    );
    await page.keyboard.press("Escape");
    const talk = page.getByRole("button", { name: "Talk" });
    await expect(talk).toBeEnabled();
    await expect(page.getByRole("alert")).toHaveCount(0);
    expect(
      await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.getStopCount()),
    ).toBe(1);
  });
});
