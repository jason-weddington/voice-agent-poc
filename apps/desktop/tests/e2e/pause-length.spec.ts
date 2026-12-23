import { mkdirSync, readFileSync } from "node:fs";
import path from "node:path";
import AxeBuilder from "@axe-core/playwright";
import { expect, test, type Page } from "@playwright/test";

const TEST_RESULTS_DIR = path.resolve(process.cwd(), "test-results");
const HELP = "Longer gives you time to think, but replies start a little later.";

async function openSetup(page: Page): Promise<void> {
  await page.goto("/");
  await expect(page.locator("#tts-model")).toBeVisible();
  await expect(page.getByRole("button", { name: "Talk" })).toBeEnabled();
}

async function storePause(page: Page, pauseMs: number): Promise<void> {
  await page.addInitScript((value) => {
    localStorage.setItem(
      "voice-agent-mock-settings",
      JSON.stringify({ end_of_turn_pause_ms: value }),
    );
  }, pauseMs);
}

const group = (page: Page) => page.getByRole("radiogroup", { name: "Pause length" });
const radio = (page: Page, name: "Normal" | "Longer") =>
  group(page).getByRole("radio", { name, exact: true });
// The radio inputs are visually replaced by their labels, as in the Mode row.
const choose = (page: Page, name: "Normal" | "Longer") =>
  group(page).getByText(name, { exact: true }).click();
const chooseMode = (page: Page, name: "Converse" | "Translate") =>
  page.getByRole("radiogroup", { name: "Mode" }).getByText(name, { exact: true }).click();

async function chooseJapanese(page: Page): Promise<void> {
  await page.locator("#output-language").click();
  await page.getByRole("option", { name: "Japanese", exact: true }).click();
}

function lastSave(page: Page) {
  return page.evaluate(() => window.__VOICE_AGENT_MOCK__?.getSaveCalls().at(-1));
}

test.describe("Pause length", () => {
  const pageErrors: string[] = [];
  test.beforeEach(({ page }) => {
    pageErrors.length = 0;
    page.on("pageerror", (error) => pageErrors.push(error.message));
  });
  test.afterEach(() => {
    expect(pageErrors).toEqual([]);
  });

  test("a new install offers Normal and Longer with Normal chosen", async ({ page }) => {
    await openSetup(page);
    const radios = group(page).getByRole("radio");
    await expect(radios).toHaveCount(2);
    await expect(radios.nth(0)).toHaveAccessibleName("Normal");
    await expect(radios.nth(1)).toHaveAccessibleName("Longer");
    await expect(radio(page, "Normal")).toBeChecked();
    await expect(group(page)).toHaveAccessibleDescription(HELP);
    await expect(page.getByText(HELP)).toBeVisible();
    const results = await new AxeBuilder({ page }).analyze();
    expect(results.violations).toEqual([]);
  });

  test("the choice stays when Mode changes", async ({ page }) => {
    await openSetup(page);
    await chooseJapanese(page);
    await choose(page, "Longer");
    for (const mode of ["Translate", "Converse"] as const) {
      await chooseMode(page, mode);
      await expect(group(page)).toBeVisible();
      await expect(radio(page, "Longer")).toBeChecked();
    }
  });

  test("Longer is saved, survives a reload and starts the conversation", async ({
    page,
  }) => {
    await openSetup(page);
    await choose(page, "Longer");
    await expect.poll(async () => (await lastSave(page))?.end_of_turn_pause_ms).toBe(1000);

    await page.reload();
    await expect(radio(page, "Longer")).toBeChecked();
    await page.getByRole("button", { name: "Talk" }).click();
    await expect(page.locator(".orb-stage")).toBeVisible();
    const calls = await page.evaluate(
      () => window.__VOICE_AGENT_MOCK__?.getStartCalls() ?? [],
    );
    expect(calls.map((call) => call.end_of_turn_pause_ms)).toEqual([1000]);
  });

  test("Reset returns to Normal", async ({ page }) => {
    await openSetup(page);
    await choose(page, "Longer");
    await expect.poll(async () => (await lastSave(page))?.end_of_turn_pause_ms).toBe(1000);

    await page.getByRole("button", { name: "Reset to defaults" }).click();
    await page.getByRole("button", { name: "Reset", exact: true }).click();
    await expect(radio(page, "Normal")).toBeChecked();
    await expect.poll(async () => (await lastSave(page))?.end_of_turn_pause_ms).toBe(288);
  });

  test("a stored value that is neither choice is kept", async ({ page }) => {
    await storePause(page, 640);
    await openSetup(page);
    await expect(radio(page, "Normal")).not.toBeChecked();
    await expect(radio(page, "Longer")).not.toBeChecked();

    await page.locator("#tts-model").fill("my-finetune");
    await expect.poll(async () => (await lastSave(page))?.tts_model).toBe("my-finetune");
    expect((await lastSave(page))?.end_of_turn_pause_ms).toBe(640);
  });

  test("choosing Normal replaces a stored value", async ({ page }) => {
    await storePause(page, 640);
    await openSetup(page);
    await choose(page, "Normal");
    await expect(radio(page, "Normal")).toBeChecked();
    await expect.poll(async () => (await lastSave(page))?.end_of_turn_pause_ms).toBe(288);
  });

  test("writes the bilingual captures at 668x760 and 2x", async ({ browser }) => {
    // 2x screenshots under software rendering can outlast the default limit.
    test.slow();
    mkdirSync(TEST_RESULTS_DIR, { recursive: true });
    const context = await browser.newContext({
      viewport: { width: 668, height: 760 },
      deviceScaleFactor: 2,
    });
    const page = await context.newPage();
    page.on("pageerror", (error) => pageErrors.push(error.message));
    await openSetup(page);
    await page.evaluate(() => document.fonts.ready);
    const shoot = async (name: string): Promise<void> => {
      await page.evaluate(() => (document.activeElement as HTMLElement | null)?.blur());
      await page.mouse.move(0, 0);
      const dest = path.join(TEST_RESULTS_DIR, `bilingual-${name}.png`);
      await page.screenshot({ path: dest, fullPage: false });
      const png = readFileSync(dest);
      expect({ width: png.readUInt32BE(16), height: png.readUInt32BE(20) }).toEqual({
        width: 1336,
        height: 1520,
      });
    };

    await shoot("default");
    await chooseJapanese(page);
    await chooseMode(page, "Translate");
    await choose(page, "Longer");
    await expect(
      page.getByRole("button", { name: "Translate English into Japanese", exact: true }),
    ).toBeVisible();
    await shoot("translate");
    await context.close();
  });
});
