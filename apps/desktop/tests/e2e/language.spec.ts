import { mkdirSync, readFileSync } from "node:fs";
import path from "node:path";
import AxeBuilder from "@axe-core/playwright";
import { expect, test, type Page } from "@playwright/test";

const TEST_RESULTS_DIR = path.resolve(process.cwd(), "test-results");

const TRANSLATE_LANGUAGES = [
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
const REPLY_LANGUAGES = ["English", ...TRANSLATE_LANGUAGES];

const HIDDEN_IN_TRANSLATE = [
  "#workspace",
  "#tools",
  "#context-file",
  "#system-prompt",
  "#mcp-config",
  "#mcp",
];

async function openSetup(page: Page): Promise<void> {
  await page.goto("/");
  await expect(page.locator("#tts-model")).toBeVisible();
  await expect(page.getByRole("button", { name: "Talk" })).toBeEnabled();
}

const modeRadio = (page: Page, name: "Converse" | "Translate") =>
  page.getByRole("radiogroup", { name: "Mode" }).getByRole("radio", { name });
const languageButton = (page: Page) => page.locator("#output-language");
const startButton = (page: Page) => page.locator(".setup-footer button");
const option = (page: Page, name: string) =>
  page.getByRole("option", { name, exact: true });

async function chooseLanguage(page: Page, name: string): Promise<void> {
  if (!(await page.getByRole("listbox").isVisible())) {
    await languageButton(page).click();
  }
  await option(page, name).click();
  await expect(page.getByRole("listbox")).toBeHidden();
}

function saveCalls(page: Page) {
  return page.evaluate(() => window.__VOICE_AGENT_MOCK__?.getSaveCalls() ?? []);
}

async function lastSave(page: Page) {
  const calls = await saveCalls(page);
  return calls[calls.length - 1];
}

function startCalls(page: Page) {
  return page.evaluate(() => window.__VOICE_AGENT_MOCK__?.getStartCalls() ?? []);
}

async function expectRows(
  page: Page,
  expected: {
    title: string;
    language: string;
    helper: string;
    section: string;
  },
): Promise<void> {
  const group = page.getByRole("radiogroup", { name: "Mode" });
  await expect(group).toHaveAccessibleDescription(expected.helper);
  await expect(group.getByRole("radio")).toHaveCount(2);
  await expect(page.locator("#mode-label")).toHaveText("Mode");
  const button = page.getByRole("button", {
    name: `${expected.title}, ${expected.language}`,
    exact: true,
  });
  await expect(button).toHaveText(expected.language);
  await expect(button).toHaveAttribute("aria-haspopup", "listbox");
  await expect(button).toHaveAttribute("aria-expanded", "false");
  await expect(page.locator('label[for="output-language"]')).toHaveText(expected.title);
  await expect(page.locator("#language-helper")).toHaveText(expected.helper);
  await expect(page.locator("#language-helper")).toHaveAttribute("aria-live", "polite");
  await expect(
    page.getByRole("heading", { level: 2, name: expected.section, exact: true }),
  ).toBeVisible();
}

async function expectNoAxeViolations(page: Page): Promise<void> {
  const results = await new AxeBuilder({ page }).analyze();
  expect(results.violations).toEqual([]);
}

test.describe("Spoken language", () => {
  const pageErrors: string[] = [];
  test.beforeEach(({ page }) => {
    pageErrors.length = 0;
    page.on("pageerror", (error) => pageErrors.push(error.message));
  });
  test.afterEach(() => {
    expect(pageErrors).toEqual([]);
  });

  test("names, text and axe checks in each state", async ({ page }) => {
    await openSetup(page);
    await expectRows(page, {
      title: "Reply in",
      language: "English",
      helper: "Speak in English. Voice Agent answers you in English.",
      section: "Conversation",
    });
    await expect(modeRadio(page, "Converse")).toBeChecked();
    await expectNoAxeViolations(page);

    await languageButton(page).click();
    await expect(languageButton(page)).toHaveAttribute("aria-expanded", "true");
    const replyList = page.getByRole("listbox", { name: "Reply in" });
    await expect(replyList.getByRole("option")).toHaveText(
      REPLY_LANGUAGES.map((name) => new RegExp(`${name}$`)),
    );
    for (const [index, name] of REPLY_LANGUAGES.entries()) {
      await expect(replyList.getByRole("option").nth(index)).toHaveAccessibleName(name);
    }
    await expect(option(page, "English")).toHaveAttribute("aria-selected", "true");
    await expectNoAxeViolations(page);
    // A second click on the button closes the list instead of reopening it.
    await languageButton(page).click();
    await expect(replyList).toBeHidden();
    await expect(languageButton(page)).toHaveAttribute("aria-expanded", "false");
    // A click elsewhere dismisses it too.
    await languageButton(page).click();
    await page.locator("#mode-label").click();
    await expect(replyList).toBeHidden();
    await expect(languageButton(page)).toHaveAttribute("aria-expanded", "false");

    await modeRadio(page, "Translate").check();
    const translateList = page.getByRole("listbox", { name: "Translate into" });
    await expect(translateList.getByRole("option")).toHaveText(
      TRANSLATE_LANGUAGES.map((name) => new RegExp(`${name}$`)),
    );
    await expect(translateList.locator('[aria-selected="true"]')).toHaveCount(0);
    await expect(option(page, "Chinese")).toBeFocused();
    await expectNoAxeViolations(page);
    await page.keyboard.press("Escape");
    await expectRows(page, {
      title: "Translate into",
      language: "Choose a language",
      helper: "Speak in English. Choose the language you want to hear.",
      section: "Translation",
    });
    await expectNoAxeViolations(page);

    await chooseLanguage(page, "Japanese");
    await expectRows(page, {
      title: "Translate into",
      language: "Japanese",
      helper: "Speak in English. When you pause, you’ll hear your words in Japanese.",
      section: "Translation",
    });
    await expectNoAxeViolations(page);
  });

  test("keyboard: arrows move, Enter and Space select, Escape keeps the selection", async ({
    page,
  }) => {
    await openSetup(page);
    await modeRadio(page, "Converse").focus();
    await page.keyboard.press("ArrowRight");
    await expect(modeRadio(page, "Translate")).toBeChecked();
    await expect(option(page, "Chinese")).toBeFocused();
    await page.keyboard.press("Escape");
    await expect(languageButton(page)).toBeFocused();
    await modeRadio(page, "Translate").focus();
    await page.keyboard.press("ArrowLeft");
    await expect(modeRadio(page, "Converse")).toBeChecked();

    await languageButton(page).focus();
    await page.keyboard.press("Enter");
    await expect(option(page, "English")).toBeFocused();
    await page.keyboard.press("ArrowDown");
    await expect(option(page, "Chinese")).toBeFocused();
    await page.keyboard.press("ArrowDown");
    await expect(option(page, "French")).toBeFocused();
    await page.keyboard.press("ArrowUp");
    await expect(option(page, "Chinese")).toBeFocused();
    await page.keyboard.press("End");
    await expect(option(page, "Spanish")).toBeFocused();
    await page.keyboard.press("ArrowDown");
    await expect(option(page, "English")).toBeFocused();
    await page.keyboard.press("j");
    await expect(option(page, "Japanese")).toBeFocused();
    await page.keyboard.press("Enter");
    await expect(page.getByRole("listbox")).toBeHidden();
    await expect(languageButton(page)).toHaveText("Japanese");
    await expect(languageButton(page)).toBeFocused();

    await page.keyboard.press("Space");
    await expect(option(page, "Japanese")).toBeFocused();
    await page.keyboard.press("ArrowDown");
    await page.keyboard.press("Space");
    await expect(page.getByRole("listbox")).toBeHidden();
    await expect(languageButton(page)).toHaveText("Korean");
    await expect(languageButton(page)).toBeFocused();

    await page.keyboard.press("Enter");
    await page.keyboard.press("ArrowDown");
    await page.keyboard.press("Escape");
    await expect(page.getByRole("listbox")).toBeHidden();
    await expect(languageButton(page)).toHaveText("Korean");
    await expect(languageButton(page)).toBeFocused();
  });

  test("an unfinished choice is never saved and other edits still are", async ({ page }) => {
    await openSetup(page);
    await modeRadio(page, "Translate").check();
    await page.keyboard.press("Escape");
    await expect(languageButton(page)).toHaveText("Choose a language");
    await expect(startButton(page)).toHaveText("Translate");
    await expect(startButton(page)).toBeDisabled();
    // Implicit submission from a field must not start a session either.
    await page.locator("#tts-model").fill("my-finetune");
    await page.locator("#tts-model").press("Enter");

    await expect.poll(async () => (await lastSave(page))?.tts_model).toBe("my-finetune");
    for (const call of await saveCalls(page)) {
      expect(call.mode === "translate" && call.output_language === "English").toBe(false);
    }
    expect(await startCalls(page)).toHaveLength(0);

    await modeRadio(page, "Converse").check();
    await expect(page.getByRole("listbox")).toBeHidden();
    await expect(
      page.getByRole("button", { name: "Reply in, English", exact: true }),
    ).toBeVisible();

    await modeRadio(page, "Translate").check();
    await page.keyboard.press("Escape");
    await page.reload();
    await expect(modeRadio(page, "Converse")).toBeChecked();
    await expect(languageButton(page)).toHaveText("English");
    await expect(page.locator("#tts-model")).toHaveValue("my-finetune");
  });

  test("start labels, persistence and reset", async ({ page }) => {
    await openSetup(page);
    await expect(startButton(page)).toHaveText("Talk");
    await chooseLanguage(page, "French");
    await expect(startButton(page)).toHaveText("Talk · Replies in French");
    await modeRadio(page, "Translate").check();
    // A chosen language carries over, so nothing needs picking.
    await expect(page.getByRole("listbox")).toBeHidden();
    await expect(startButton(page)).toHaveText("Translate into French");
    await expect(startButton(page)).toBeEnabled();
    await expect
      .poll(async () => {
        const save = await lastSave(page);
        return [save?.mode, save?.output_language];
      })
      .toEqual(["translate", "French"]);

    await page.reload();
    await expect(modeRadio(page, "Translate")).toBeChecked();
    await expect(languageButton(page)).toHaveText("French");
    await expect(startButton(page)).toHaveText("Translate into French");

    await page.getByRole("button", { name: "Reset to defaults" }).click();
    await page.getByRole("button", { name: "Cancel" }).click();
    await expect(languageButton(page)).toHaveText("French");
    await page.getByRole("button", { name: "Reset to defaults" }).click();
    await page.getByRole("button", { name: "Reset", exact: true }).click();
    await expect(modeRadio(page, "Converse")).toBeChecked();
    await expect(languageButton(page)).toHaveText("English");
    await expect(startButton(page)).toHaveText("Talk");
    const save = await lastSave(page);
    expect([save?.mode, save?.output_language]).toEqual(["converse", "English"]);
  });

  test("Translate removes the conversation fields and keeps their values", async ({ page }) => {
    await openSetup(page);
    await page.locator("summary", { hasText: "Advanced" }).click();
    await page.locator("#workspace").fill("~/project");
    await page.locator("#context-file").fill("~/project/NOTES.md");
    await page.locator("#system-prompt").fill("Be brief.");
    await page.locator("#mcp-config").fill("~/mcp.json");
    await page.locator("#mcp").fill("docs=https://example.com/mcp");
    await page.getByText("Allow read-only workspace tools").click();

    await chooseLanguage(page, "German");
    await modeRadio(page, "Translate").check();
    for (const selector of HIDDEN_IN_TRANSLATE) {
      await expect(page.locator(selector)).toHaveCount(0);
    }
    await expect(page.getByText("Allow read-only workspace tools")).toHaveCount(0);
    for (const selector of ["#ollama-model", "#num-ctx", "#ollama-url", "#vocab"]) {
      await expect(page.locator(selector)).toBeVisible();
    }

    await modeRadio(page, "Converse").check();
    await expect(page.locator("#workspace")).toHaveValue("~/project");
    await expect(page.locator("#tools")).not.toBeChecked();
    await expect(page.locator("#context-file")).toHaveValue("~/project/NOTES.md");
    await expect(page.locator("#system-prompt")).toHaveValue("Be brief.");
    await expect(page.locator("#mcp-config")).toHaveValue("~/mcp.json");
    await expect(page.locator("#mcp")).toHaveValue("docs=https://example.com/mcp");
  });

  test("malformed MCP servers cannot block translation", async ({ page }) => {
    const servers = [{ name: "docs", url: "https://example.com/mcp" }];
    await openSetup(page);
    await page.locator("summary", { hasText: "Advanced" }).click();
    await page.locator("#mcp").fill("docs=https://example.com/mcp");
    await expect.poll(async () => (await lastSave(page))?.mcp_servers).toEqual(servers);
    await page.locator("#mcp").fill("not a server");

    await modeRadio(page, "Translate").check();
    await chooseLanguage(page, "Japanese");
    await expect
      .poll(async () => {
        const save = await lastSave(page);
        return [save?.mode, save?.output_language, save?.mcp_servers];
      })
      .toEqual(["translate", "Japanese", servers]);

    await startButton(page).click();
    await expect.poll(async () => (await startCalls(page)).length).toBe(1);
    expect((await startCalls(page))[0]?.mcp_servers).toEqual(servers);
  });

  test("journey: reply in Japanese and start", async ({ page }) => {
    await openSetup(page);
    await languageButton(page).click();
    await option(page, "Japanese").click();
    await page.getByRole("button", { name: "Talk · Replies in Japanese" }).click();
    await expect(page.locator(".orb-stage")).toBeVisible();
    const calls = await startCalls(page);
    expect(calls).toHaveLength(1);
    expect([calls[0]?.mode, calls[0]?.output_language]).toEqual(["converse", "Japanese"]);
  });

  test("journey: translate into Japanese and start", async ({ page }) => {
    await openSetup(page);
    await page.getByText("Translate", { exact: true }).click();
    await option(page, "Japanese").click();
    await page.getByRole("button", { name: "Translate into Japanese", exact: true }).click();
    await expect(page.locator(".orb-stage")).toBeVisible();
    const calls = await startCalls(page);
    expect(calls).toHaveLength(1);
    expect([calls[0]?.mode, calls[0]?.output_language]).toEqual(["translate", "Japanese"]);
  });

  test("writes the lang captures at 668x760 and 2x", async ({ browser }) => {
    // Six 2x screenshots under software rendering take longer than the default limit.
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
      await page.mouse.move(0, 0);
      const dest = path.join(TEST_RESULTS_DIR, `lang-${name}.png`);
      await page.screenshot({ path: dest, fullPage: false });
      const png = readFileSync(dest);
      expect({ width: png.readUInt32BE(16), height: png.readUInt32BE(20) }).toEqual({
        width: 1336,
        height: 1520,
      });
    };
    const blur = () =>
      page.evaluate(() => (document.activeElement as HTMLElement | null)?.blur());

    await shoot("default");
    await languageButton(page).click();
    await shoot("reply-picker");
    await option(page, "Japanese").click();
    await blur();
    await shoot("reply");

    // The unfinished choice starts from English, with the picker it opens.
    await chooseLanguage(page, "English");
    await page.getByText("Translate", { exact: true }).click();
    await expect(option(page, "Chinese")).toBeFocused();
    await shoot("choose");
    await option(page, "Japanese").click();
    await blur();
    await shoot("translate");
    await languageButton(page).click();
    await shoot("translation-picker");
    await context.close();
  });
});
