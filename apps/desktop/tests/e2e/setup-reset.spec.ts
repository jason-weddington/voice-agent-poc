import { mkdirSync, readFileSync } from "node:fs";
import path from "node:path";
import { expect, test, type Page } from "@playwright/test";

const TEST_RESULTS_DIR = path.resolve(process.cwd(), "test-results");

async function openSetup(page: Page): Promise<void> {
  await page.goto("/");
  await expect(page.locator("#tts-model")).toBeVisible();
  await expect(page.getByRole("button", { name: "Talk" })).toBeEnabled();
}

function saveCount(page: Page): Promise<number> {
  return page.evaluate(
    () => window.__VOICE_AGENT_MOCK__?.getSaveCalls().length ?? 0,
  );
}

async function defaultTtsModel(page: Page): Promise<string> {
  return page.evaluate(
    () => window.__VOICE_AGENT_MOCK__?.getDefaultSettings().tts_model ?? "",
  );
}

async function customise(page: Page): Promise<void> {
  await page.locator("#tts-model").fill("my-finetune");
  await page.locator("summary", { hasText: "Advanced" }).click();
  await page.getByLabel("System prompt", { exact: true }).fill("Be brief.");
  await page.locator("summary", { hasText: "Advanced" }).click();
  await page.getByText("Ember", { exact: true }).click();
  await expect.poll(() => saveCount(page)).toBeGreaterThan(0);
}

test.describe("Reset to defaults", () => {
  test("cancel keeps values, confirm restores defaults, reload keeps them, an edit clears the status", async ({
    page,
  }) => {
    await openSetup(page);
    const defaultModel = await defaultTtsModel(page);
    await customise(page);
    await page.waitForTimeout(700);
    const savesBefore = await saveCount(page);
    const reset = page.getByRole("button", { name: "Reset to defaults" });
    const advanced = page.locator("details");

    // Visible with Advanced closed, and clicking it does not toggle Advanced.
    await expect(advanced).not.toHaveAttribute("open", "");
    await expect(reset).toBeVisible();
    await reset.click();
    await expect(advanced).not.toHaveAttribute("open", "");

    const dialog = page.getByRole("dialog", { name: "Reset Setup to defaults?" });
    await expect(dialog).toBeVisible();
    await expect(dialog).toContainText(
      "Every Setup field, including Advanced, goes back to how Voice Agent shipped. Your speech model, system prompt and other changes will be cleared. Update settings stay as they are.",
    );
    await expect(dialog.getByRole("button", { name: "Cancel" })).toBeFocused();

    // Cancel and Escape change nothing.
    await dialog.getByRole("button", { name: "Cancel" }).click();
    await expect(dialog).toBeHidden();
    await reset.click();
    await page.keyboard.press("Escape");
    await expect(dialog).toBeHidden();
    await page.waitForTimeout(700);
    expect(await saveCount(page)).toBe(savesBefore);
    await expect(page.locator("#tts-model")).toHaveValue("my-finetune");
    await expect(page.getByRole("radio", { name: /ember/i })).toBeChecked();

    // Confirm, with Advanced open this time: it stays open.
    await page.locator("summary", { hasText: "Advanced" }).click();
    await expect(advanced).toHaveAttribute("open", "");
    await reset.click();
    await dialog.getByRole("button", { name: "Reset" }).click();
    await expect(dialog).toBeHidden();
    await expect(advanced).toHaveAttribute("open", "");
    await expect(page.locator("#tts-model")).toHaveValue(defaultModel);
    await expect(page.getByLabel("System prompt", { exact: true })).toHaveValue("");
    await expect(page.getByRole("radio", { name: /indigo/i })).toBeChecked();
    await expect(page.getByRole("status").filter({ hasText: "Restored the default settings." })).toBeVisible();
    await expect(reset).toBeFocused();

    // Saved at once (no debounce wait) and nothing stale is saved afterwards.
    const last = await page.evaluate(() => {
      const calls = window.__VOICE_AGENT_MOCK__?.getSaveCalls() ?? [];
      return calls[calls.length - 1];
    });
    expect(last?.tts_model).toBe(defaultModel);
    const savesAfter = await saveCount(page);
    await page.waitForTimeout(900);
    expect(await saveCount(page)).toBe(savesAfter);
    expect(
      await page.evaluate(() => {
        const mock = window.__VOICE_AGENT_MOCK__;
        return [mock?.getUpdaterAutoCheckCalls().length, mock?.getUpdaterActCalls().length];
      }),
    ).toEqual([0, 0]);

    await page.reload();
    await expect(page.locator("#tts-model")).toHaveValue(defaultModel);
    await expect(page.getByRole("radio", { name: /indigo/i })).toBeChecked();

    // The status clears on the next edit.
    await page.getByRole("button", { name: "Reset to defaults" }).click();
    await page.getByRole("button", { name: "Reset", exact: true }).click();
    const status = page.getByRole("status").filter({ hasText: "Restored the default settings." });
    await expect(status).toBeVisible();
    await page.locator("#ollama-model").fill("other-model");
    await expect(status).toHaveCount(0);
  });

  test("writes the r3-setup-reset captures at 668x760 and 2x", async ({ browser }) => {
    mkdirSync(TEST_RESULTS_DIR, { recursive: true });
    const context = await browser.newContext({
      viewport: { width: 668, height: 760 },
      deviceScaleFactor: 2,
    });
    const page = await context.newPage();
    await openSetup(page);
    await page.locator("#tts-model").fill("jason-qwen3-tts-8bit");
    await page.locator("#tts-voice").fill("jason");
    await page.locator("#tts-instruct").fill("Warm and unhurried, a little wry");
    await page.getByText("Ember", { exact: true }).click();
    await page.mouse.move(0, 0);
    const shoot = async (name: string): Promise<void> => {
      const dest = path.join(TEST_RESULTS_DIR, `r3-setup-reset-${name}.png`);
      await page.screenshot({ path: dest, fullPage: false });
      const png = readFileSync(dest);
      expect({ width: png.readUInt32BE(16), height: png.readUInt32BE(20) }).toEqual({
        width: 1336,
        height: 1520,
      });
    };
    await page.evaluate(() => (document.activeElement as HTMLElement | null)?.blur());
    await shoot("rest");
    await page.getByRole("button", { name: "Reset to defaults" }).click();
    await shoot("confirm");
    await page.getByRole("button", { name: "Reset", exact: true }).click();
    await page.mouse.move(0, 0);
    await shoot("done");
    await context.close();
  });
});
