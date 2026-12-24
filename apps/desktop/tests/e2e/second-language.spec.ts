import { mkdirSync, readFileSync } from "node:fs";
import path from "node:path";
import AxeBuilder from "@axe-core/playwright";
import { expect, test, type Page } from "@playwright/test";

const TEST_RESULTS_DIR = path.resolve(process.cwd(), "test-results");
const DOWNLOAD = "Download speech recognition (2.19 GB)";
const RETRY = "Retry download (2.19 GB)";
const LANGUAGES = [
  "English",
  "Chinese",
  "French",
  "German",
  "Italian",
  "Japanese",
  "Korean",
  "Portuguese",
  "Russian",
  "Spanish",
];

async function openSetup(page: Page): Promise<void> {
  await page.goto("/");
  await expect(page.locator("#tts-model")).toBeVisible();
  await expect(page.getByRole("button", { name: "Talk" })).toBeEnabled();
}

const second = (page: Page) => page.locator("#second-language");
const secondList = (page: Page) => page.getByRole("listbox", { name: "Second language" });
const helper = (page: Page) => page.locator("#language-helper");
const footer = (page: Page) => page.locator(".setup-footer");
const footerButton = (page: Page, name: string) =>
  footer(page).getByRole("button", { name, exact: true });
const chooseMode = (page: Page, name: "Converse" | "Translate") =>
  page.getByRole("radiogroup", { name: "Mode" }).getByText(name, { exact: true }).click();

async function choose(page: Page, picker: string, name: string): Promise<void> {
  await page.locator(picker).click();
  await page.locator(`${picker}-list`).getByRole("option", { name, exact: true }).click();
}

const chooseSecond = (page: Page, name: string) => choose(page, "#second-language", name);
const chooseInput = (page: Page, name: string) => choose(page, "#input-language", name);
const chooseOutput = (page: Page, name: string) => choose(page, "#output-language", name);

function saves(page: Page) {
  return page.evaluate(() => window.__VOICE_AGENT_MOCK__?.getSaveCalls() ?? []);
}

async function lastSave(page: Page) {
  return (await saves(page)).at(-1);
}

async function expectSaved(page: Page, value: string | null): Promise<void> {
  await expect.poll(async () => (await lastSave(page))?.second_input_language).toBe(value);
}

function startCalls(page: Page) {
  return page.evaluate(() => window.__VOICE_AGENT_MOCK__?.getStartCalls() ?? []);
}

function finish(page: Page, outcome: "installed" | "failed") {
  return page.evaluate(
    (result) => window.__VOICE_AGENT_MOCK__?.finishRecognizerDownload(result),
    outcome,
  );
}

async function expectNoAxeViolations(page: Page): Promise<void> {
  const results = await new AxeBuilder({ page }).analyze();
  expect(results.violations).toEqual([]);
}

test.describe("Second spoken language", () => {
  const pageErrors: string[] = [];
  test.beforeEach(({ page }) => {
    pageErrors.length = 0;
    page.on("pageerror", (error) => pageErrors.push(error.message));
  });
  test.afterEach(() => {
    expect(pageErrors).toEqual([]);
  });

  test("the add list offers the other languages and Escape changes nothing", async ({
    page,
  }) => {
    await openSetup(page);
    await expect(second(page)).toHaveText("+ Add language");
    await expect(second(page)).toHaveAccessibleName("Add language");
    await second(page).click();
    await expect(secondList(page).getByRole("option")).toHaveText(
      LANGUAGES.filter((name) => name !== "English"),
    );
    await expect(secondList(page).getByRole("option").first()).toBeFocused();
    await expectNoAxeViolations(page);
    await page.keyboard.press("Escape");
    await expect(secondList(page)).toBeHidden();
    await expect(second(page)).toBeFocused();
    await expect(second(page)).toHaveText("+ Add language");
  });

  test("add, change and remove are saved and survive a reload", async ({ page }) => {
    await openSetup(page);
    await chooseOutput(page, "French");
    await chooseSecond(page, "German");
    await expect(second(page)).toHaveText("German");
    await expect(second(page)).toHaveAccessibleName("Second language, German");
    await expect(helper(page)).toHaveText(
      "Use English or German each turn. Voice Agent replies in French.",
    );
    await expectSaved(page, "German");
    await page.reload();
    await expect(second(page)).toHaveText("German");

    await chooseSecond(page, "Italian");
    await expectSaved(page, "Italian");
    await page.reload();
    await expect(second(page)).toHaveText("Italian");

    await second(page).click();
    const options = secondList(page).getByRole("option");
    await expect(options).toHaveText(
      ["Remove second language", ...LANGUAGES].map((name) => new RegExp(name)),
    );
    const italian = secondList(page).getByRole("option", { name: "Italian" });
    await expect(italian).toHaveAttribute("aria-selected", "true");
    await expect(italian).toBeFocused();
    await expectNoAxeViolations(page);
    await page.keyboard.press("Home");
    await expect(options.first()).toBeFocused();
    await page.keyboard.press("r");
    await expect(secondList(page).getByRole("option", { name: "Russian" })).toBeFocused();
    await options.first().click();
    await expect(second(page)).toHaveText("+ Add language");
    await expect(second(page)).toBeFocused();
    await expect(page.locator("#output-language")).toHaveText("French");
    await expectSaved(page, null);
    await page.reload();
    await expect(second(page)).toHaveText("+ Add language");
    await expect(page.locator("#output-language")).toHaveText("French");
  });

  for (const field of ["first", "second"] as const) {
    test(`choosing the other spoken language in the ${field} list swaps the pair`, async ({
      page,
    }) => {
      await openSetup(page);
      await chooseSecond(page, "Japanese");
      await chooseOutput(page, "French");

      const picker = field === "first" ? "#input-language" : "#second-language";
      await page.locator(picker).click();
      const list = page.locator(`${picker}-list`);
      const options = field === "first" ? LANGUAGES : ["Remove second language", ...LANGUAGES];
      await expect(list.getByRole("option")).toHaveCount(options.length);
      for (const name of options) {
        await expect(list.getByRole("option", { name, exact: true })).toBeVisible();
      }
      const otherLanguage = field === "first" ? "Japanese" : "English";
      await list.getByRole("option", { name: otherLanguage, exact: true }).click();

      await expect(page.locator("#input-language")).toHaveText("Japanese");
      await expect(second(page)).toHaveText("English");
      await expect(page.locator("#output-language")).toHaveText("French");
      await expect(helper(page)).toHaveText(
        "Use Japanese or English each turn. Voice Agent replies in French.",
      );
      await expect.poll(() => lastSave(page)).toMatchObject({
        input_language: "Japanese",
        second_input_language: "English",
        output_language: "French",
      });
    });
  }

  test("two languages start with the reply language on the button", async ({ page }) => {
    await openSetup(page);
    await page.evaluate(() => {
      for (const name of ["Chinese", "Japanese", "Korean"] as const) {
        window.__VOICE_AGENT_MOCK__?.setRecognizerSize(name, null);
      }
    });
    await chooseSecond(page, "Spanish");
    await expectNoAxeViolations(page);
    // The reply language equals the first language and is still named.
    const talk = footerButton(page, "Talk · Replies in English");
    await expect(talk).toHaveText("Talk · Replies in English");
    await talk.click();
    await expect(page.locator(".orb-stage")).toBeVisible();
    expect(await startCalls(page)).toEqual([
      expect.objectContaining({
        input_language: "English",
        second_input_language: "Spanish",
      }),
    ]);
  });

  test("a pair downloads, then shows the start button without starting", async ({ page }) => {
    await openSetup(page);
    // Neither language needs a download alone.
    await chooseInput(page, "Spanish");
    await expect(footerButton(page, "Talk in Spanish · Replies in English")).toBeEnabled();
    await chooseInput(page, "English");
    await chooseSecond(page, "Spanish");
    await expect(footer(page).getByRole("status")).toHaveText(
      "Voice Agent needs a one-time download to understand English and Spanish.",
    );
    await footerButton(page, DOWNLOAD).click();
    await expect(footer(page).getByRole("status")).toHaveText(
      "Downloading English and Spanish speech recognition…",
    );
    await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.emitRecognizerProgress(24));
    await expect(footer(page).getByText("24%", { exact: true })).toBeVisible();
    await expect(
      page.getByRole("progressbar", {
        name: "English and Spanish speech recognition download",
      }),
    ).toHaveAttribute("value", "24");
    await expect(footerButton(page, "Cancel")).toBeFocused();
    await expectNoAxeViolations(page);

    await finish(page, "failed");
    await expect(footer(page).getByRole("alert")).toHaveText(
      "Couldn’t download English and Spanish speech recognition. Try again.",
    );
    await footerButton(page, RETRY).click();
    await finish(page, "installed");
    await expect(footerButton(page, "Talk · Replies in English")).toBeFocused();
    expect(await startCalls(page)).toEqual([]);
    expect(
      await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.getRecognizerDownloadCalls()),
    ).toEqual([
      ["English", "Spanish"],
      ["English", "Spanish"],
    ]);
  });

  test("Translate uses the first language only and Converse restores the second", async ({
    page,
  }) => {
    await openSetup(page);
    await chooseSecond(page, "Spanish");
    await chooseOutput(page, "Japanese");
    await expect(footerButton(page, DOWNLOAD)).toBeVisible();
    await chooseMode(page, "Translate");
    await expect(second(page)).toHaveCount(0);
    await expect(footerButton(page, "Translate English into Japanese")).toBeEnabled();
    await expectSaved(page, "Spanish");
    await chooseMode(page, "Converse");
    await expect(second(page)).toHaveText("Spanish");
  });

  test("choosing the hidden second language first clears it", async ({ page }) => {
    await openSetup(page);
    await chooseSecond(page, "Spanish");
    await chooseOutput(page, "French");
    await expectSaved(page, "Spanish");
    await chooseMode(page, "Translate");
    await chooseInput(page, "Spanish");
    await expect.poll(async () => (await lastSave(page))?.input_language).toBe("Spanish");
    await chooseMode(page, "Converse");
    await expect(second(page)).toHaveText("+ Add language");
    await expectSaved(page, null);
    for (const save of await saves(page)) {
      expect(save.second_input_language).not.toBe(save.input_language);
    }
  });

  test("an unfinished translation saves the last complete choice together", async ({
    page,
  }) => {
    await openSetup(page);
    await chooseSecond(page, "Spanish");
    await chooseOutput(page, "French");
    await chooseMode(page, "Translate");
    await expect.poll(async () => (await lastSave(page))?.mode).toBe("translate");
    // French into French has no destination; the list that opens is dismissed.
    await chooseInput(page, "French");
    await expect(page.getByRole("listbox", { name: "Translate into" })).toBeVisible();
    await page.keyboard.press("Escape");
    await page.locator("#tts-model").fill("my-finetune");
    await expect.poll(async () => (await lastSave(page))?.tts_model).toBe("my-finetune");
    expect(await lastSave(page)).toMatchObject({
      mode: "translate",
      input_language: "English",
      second_input_language: "Spanish",
      output_language: "French",
    });
  });

  test("Reset removes the second language", async ({ page }) => {
    await openSetup(page);
    await chooseSecond(page, "Spanish");
    await expectSaved(page, "Spanish");
    await page.getByRole("button", { name: "Reset to defaults" }).click();
    await page.getByRole("button", { name: "Reset", exact: true }).click();
    await expect(second(page)).toHaveText("+ Add language");
    await expectSaved(page, null);
  });

  test("at 480 px the two buttons share a row below the label", async ({ page }) => {
    await page.setViewportSize({ width: 480, height: 760 });
    await openSetup(page);
    const label = await page.locator('label[for="input-language"]').boundingBox();
    const first = await page.locator("#input-language").boundingBox();
    const other = await second(page).boundingBox();
    expect(label && first && other).toBeTruthy();
    expect(other?.y).toBe(first?.y);
    expect(first?.y).toBeGreaterThanOrEqual((label?.y ?? 0) + (label?.height ?? 0));
    expect(other?.x).toBeGreaterThan((first?.x ?? 0) + (first?.width ?? 0));
    const overflow = await page.evaluate(
      () => document.documentElement.scrollWidth - document.documentElement.clientWidth,
    );
    expect(overflow).toBe(0);
    await chooseMode(page, "Translate");
    await page.keyboard.press("Escape");
    const only = await page.locator("#input-language").boundingBox();
    expect(only?.width).toBeGreaterThan((first?.width ?? 0) * 1.9);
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
    const shoot = async (name: string, keepFocus = false): Promise<void> => {
      if (!keepFocus) {
        await page.evaluate(() => (document.activeElement as HTMLElement | null)?.blur());
      }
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
    await second(page).click();
    await shoot("picker", true);
    await page.keyboard.press("Escape");

    await chooseSecond(page, "Japanese");
    await chooseOutput(page, "Japanese");
    await page
      .getByRole("radiogroup", { name: "Pause length" })
      .getByText("Longer", { exact: true })
      .click();
    await expect(footerButton(page, DOWNLOAD)).toBeVisible();
    await shoot("offer");
    await footerButton(page, DOWNLOAD).click();
    await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.emitRecognizerProgress(24));
    await expect(footer(page).getByText("24%", { exact: true })).toBeVisible();
    await shoot("progress");
    await finish(page, "installed");
    await expect(footerButton(page, "Talk · Replies in Japanese")).toBeVisible();
    await shoot("pair");
    await page.locator("#input-language").click();
    await shoot("first-picker", true);
    await page.keyboard.press("Escape");
    await second(page).click();
    await shoot("remove", true);
    await page.keyboard.press("Escape");

    await chooseMode(page, "Translate");
    await expect(footerButton(page, "Translate English into Japanese")).toBeVisible();
    await shoot("translate");
    await chooseMode(page, "Converse");
    await chooseInput(page, "Japanese");
    await shoot("swapped");
    await context.close();
  });
});
