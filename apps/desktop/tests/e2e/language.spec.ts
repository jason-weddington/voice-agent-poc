import { mkdirSync, readFileSync } from "node:fs";
import path from "node:path";
import AxeBuilder from "@axe-core/playwright";
import { expect, test, type Page } from "@playwright/test";

const TEST_RESULTS_DIR = path.resolve(process.cwd(), "test-results");

const TRANSLATE_FROM_ENGLISH = [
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
const LANGUAGES = ["English", ...TRANSLATE_FROM_ENGLISH];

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
const inputButton = (page: Page) => page.locator("#input-language");
const startButton = (page: Page) => page.locator(".setup-footer button");
// Only the open list is in the accessibility tree, so an option name is unique.
const option = (page: Page, name: string) =>
  page.getByRole("option", { name, exact: true });

async function chooseLanguage(page: Page, name: string): Promise<void> {
  if (!(await page.getByRole("listbox").isVisible())) {
    await languageButton(page).click();
  }
  await option(page, name).click();
  await expect(page.getByRole("listbox")).toBeHidden();
}

async function chooseInput(page: Page, name: string): Promise<void> {
  await inputButton(page).click();
  await option(page, name).click();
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
    input: string;
    title: string;
    output: string;
    helper: string;
    section: string;
  },
): Promise<void> {
  const group = page.getByRole("radiogroup", { name: "Mode" });
  await expect(group).toHaveAccessibleDescription(expected.helper);
  await expect(group.getByRole("radio")).toHaveCount(2);
  await expect(page.locator("#mode-label")).toHaveText("Mode");
  for (const [id, title, value] of [
    ["input-language", "I speak", expected.input],
    ["output-language", expected.title, expected.output],
  ] as const) {
    const button = page.getByRole("button", { name: `${title}, ${value}`, exact: true });
    await expect(button).toHaveAttribute("id", id);
    await expect(button).toHaveText(value);
    await expect(button).toHaveAttribute("aria-haspopup", "listbox");
    await expect(button).toHaveAttribute("aria-expanded", "false");
    await expect(button).toHaveAttribute("aria-controls", `${id}-list`);
    await expect(page.locator(`label[for="${id}"]`)).toHaveText(title);
  }
  await expect(page.locator("#language-helper")).toHaveText(expected.helper);
  await expect(page.locator("#language-helper")).toHaveAttribute("aria-live", "polite");
  await expect(
    page.getByRole("heading", { level: 2, name: expected.section, exact: true }),
  ).toBeVisible();
}

/** Opens a picker, checks its title, order and selected option, and closes it again. */
async function expectList(
  page: Page,
  id: "input-language" | "output-language",
  title: string,
  names: string[],
  selected: string | null,
): Promise<void> {
  const button = page.locator(`#${id}`);
  await button.click();
  await expect(button).toHaveAttribute("aria-expanded", "true");
  const list = page.getByRole("listbox", { name: title, exact: true });
  await expect(list.getByRole("option")).toHaveCount(names.length);
  for (const [index, name] of names.entries()) {
    await expect(list.getByRole("option").nth(index)).toHaveAccessibleName(name);
  }
  await expect(list.locator('[aria-selected="true"]')).toHaveCount(selected === null ? 0 : 1);
  if (selected !== null) {
    await expect(option(page, selected)).toHaveAttribute("aria-selected", "true");
    await expect(option(page, selected)).toContainText("✓");
  }
  await expectNoAxeViolations(page);
  await page.keyboard.press("Escape");
  await expect(list).toBeHidden();
  await expect(button).toBeFocused();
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

  test("names, text, lists and axe checks in each state", async ({ page }) => {
    await openSetup(page);
    await expectRows(page, {
      input: "English",
      title: "Reply in",
      output: "English",
      helper: "Speak in English. Voice Agent answers you in English.",
      section: "Conversation",
    });
    await expect(modeRadio(page, "Converse")).toBeChecked();
    await expectNoAxeViolations(page);
    await expectList(page, "input-language", "I speak", LANGUAGES, "English");
    await expectList(page, "output-language", "Reply in", LANGUAGES, "English");
    // A second click on the button closes the list, and so does a click elsewhere.
    await languageButton(page).click();
    await languageButton(page).click();
    await expect(page.getByRole("listbox")).toBeHidden();
    await languageButton(page).click();
    await page.locator("#mode-label").click();
    await expect(page.getByRole("listbox")).toBeHidden();
    await expect(languageButton(page)).toHaveAttribute("aria-expanded", "false");

    await modeRadio(page, "Translate").check();
    await expect(option(page, "Chinese")).toBeFocused();
    await page.keyboard.press("Escape");
    await expectRows(page, {
      input: "English",
      title: "Translate into",
      output: "Choose a language",
      helper: "Choose a language other than English.",
      section: "Translation",
    });
    await expectList(page, "output-language", "Translate into", TRANSLATE_FROM_ENGLISH, null);
    await expectList(page, "input-language", "I speak", LANGUAGES, "English");
    await expectNoAxeViolations(page);

    await chooseLanguage(page, "Japanese");
    await expectRows(page, {
      input: "English",
      title: "Translate into",
      output: "Japanese",
      helper: "Speak in English. When you pause, you’ll hear your words in Japanese.",
      section: "Translation",
    });
    await expectList(page, "output-language", "Translate into", TRANSLATE_FROM_ENGLISH, "Japanese");

    await chooseInput(page, "French");
    await expectList(
      page,
      "output-language",
      "Translate into",
      LANGUAGES.filter((name) => name !== "French"),
      "Japanese",
    );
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
      expect(call.mode === "translate" && call.output_language === call.input_language).toBe(
        false,
      );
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

  test("the start button names the choice for each row of the table", async ({ page }) => {
    await openSetup(page);
    await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.setRecognizerSize("Japanese", null));
    await expect(startButton(page)).toHaveText("Talk");
    await chooseLanguage(page, "Japanese");
    await expect(startButton(page)).toHaveText("Talk · Replies in Japanese");
    await chooseInput(page, "Japanese");
    await expect(startButton(page)).toHaveText("Talk in Japanese");
    await chooseLanguage(page, "English");
    await expect(startButton(page)).toHaveText("Talk in Japanese · Replies in English");
    await modeRadio(page, "Translate").check();
    await expect(page.getByRole("listbox")).toBeHidden();
    await expect(startButton(page)).toHaveText("Translate Japanese into English");
    await expect(startButton(page)).toBeEnabled();
    await chooseInput(page, "English");
    await expect(option(page, "Chinese")).toBeFocused();
    await page.keyboard.press("Escape");
    await expect(startButton(page)).toHaveText("Translate");
    await expect(startButton(page)).toBeDisabled();
  });

  test("the input language survives a reload and Reset restores English", async ({ page }) => {
    await openSetup(page);
    await chooseInput(page, "German");
    await chooseLanguage(page, "French");
    await modeRadio(page, "Translate").check();
    // A chosen language carries over, so nothing needs picking.
    await expect(page.getByRole("listbox")).toBeHidden();
    await expect
      .poll(async () => {
        const save = await lastSave(page);
        return [save?.mode, save?.input_language, save?.output_language];
      })
      .toEqual(["translate", "German", "French"]);

    await page.reload();
    await expect(modeRadio(page, "Translate")).toBeChecked();
    await expect(inputButton(page)).toHaveText("German");
    await expect(languageButton(page)).toHaveText("French");
    await expect(startButton(page)).toHaveText("Translate German into French");

    await page.getByRole("button", { name: "Reset to defaults" }).click();
    await page.getByRole("button", { name: "Cancel" }).click();
    await expect(inputButton(page)).toHaveText("German");
    await page.getByRole("button", { name: "Reset to defaults" }).click();
    await page.getByRole("button", { name: "Reset", exact: true }).click();
    await expect(modeRadio(page, "Converse")).toBeChecked();
    await expect(inputButton(page)).toHaveText("English");
    await expect(languageButton(page)).toHaveText("English");
    await expect(startButton(page)).toHaveText("Talk");
    const save = await lastSave(page);
    expect([save?.mode, save?.input_language, save?.output_language]).toEqual([
      "converse",
      "English",
      "English",
    ]);
  });

  test("an unfinished translation keeps the saved one while other edits are saved", async ({
    page,
  }) => {
    await openSetup(page);
    await chooseLanguage(page, "Japanese");
    await modeRadio(page, "Translate").check();
    await expect.poll(async () => (await lastSave(page))?.mode).toBe("translate");

    await chooseInput(page, "Japanese");
    await page.keyboard.press("Escape");
    await expect(languageButton(page)).toHaveText("Choose a language");
    await page.locator("#tts-model").fill("my-finetune");
    await expect.poll(async () => (await lastSave(page))?.tts_model).toBe("my-finetune");

    await page.reload();
    await expect(modeRadio(page, "Translate")).toBeChecked();
    await expect(inputButton(page)).toHaveText("English");
    await expect(languageButton(page)).toHaveText("Japanese");
    await expect(page.locator("#tts-model")).toHaveValue("my-finetune");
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

  test("journey: speak Japanese and get English replies", async ({ page }) => {
    await openSetup(page);
    await chooseInput(page, "Japanese");
    await page.getByRole("button", { name: "Download speech recognition (2.19 GB)" }).click();
    await page.evaluate(() =>
      window.__VOICE_AGENT_MOCK__?.finishRecognizerDownload("installed"),
    );
    await page.getByRole("button", { name: "Talk in Japanese · Replies in English" }).click();
    await expect(page.locator(".orb-stage")).toBeVisible();
    const calls = await startCalls(page);
    expect(calls).toHaveLength(1);
    expect([calls[0]?.mode, calls[0]?.input_language, calls[0]?.output_language]).toEqual([
      "converse",
      "Japanese",
      "English",
    ]);
  });

  test("journey: translate Japanese into English", async ({ page }) => {
    await openSetup(page);
    await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.setRecognizerSize("Japanese", null));
    await chooseInput(page, "Japanese");
    // English replies would equal nothing to translate from, so English stays chosen.
    await page.getByText("Translate", { exact: true }).click();
    await expect(page.getByRole("listbox")).toBeHidden();
    await page
      .getByRole("button", { name: "Translate Japanese into English", exact: true })
      .click();
    await expect(page.locator(".orb-stage")).toBeVisible();
    const calls = await startCalls(page);
    expect(calls).toHaveLength(1);
    expect([calls[0]?.mode, calls[0]?.input_language, calls[0]?.output_language]).toEqual([
      "translate",
      "Japanese",
      "English",
    ]);
  });

  test("journey: resolve a language clash", async ({ page }) => {
    await openSetup(page);
    await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.setRecognizerSize("Japanese", null));
    await chooseLanguage(page, "Japanese");
    await page.getByText("Translate", { exact: true }).click();
    await expect(startButton(page)).toHaveText("Translate English into Japanese");

    await chooseInput(page, "Japanese");
    const list = page.getByRole("listbox", { name: "Translate into" });
    await expect(list).toBeVisible();
    await expect(option(page, "English")).toBeFocused();
    await expect(list.locator('[aria-selected="true"]')).toHaveCount(0);
    await page.keyboard.press("Escape");
    await expect(languageButton(page)).toHaveText("Choose a language");
    await expect(startButton(page)).toBeDisabled();

    await chooseInput(page, "French");
    await expect(page.getByRole("listbox")).toBeHidden();
    await expect(languageButton(page)).toHaveText("Japanese");
    await expect(startButton(page)).toHaveText("Translate French into Japanese");

    await chooseInput(page, "Japanese");
    await page.keyboard.press("Escape");
    await page.getByText("Converse", { exact: true }).click();
    await expect(languageButton(page)).toHaveText("Japanese");
    await expect(startButton(page)).toHaveText("Talk in Japanese");
  });

  test("writes the spoken captures at 668x760 and 2x", async ({ browser }) => {
    // Eleven 2x screenshots under software rendering take longer than the default limit.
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
      const dest = path.join(TEST_RESULTS_DIR, `spoken-${name}.png`);
      await page.screenshot({ path: dest, fullPage: false });
      const png = readFileSync(dest);
      expect({ width: png.readUInt32BE(16), height: png.readUInt32BE(20) }).toEqual({
        width: 1336,
        height: 1520,
      });
    };
    const blur = () =>
      page.evaluate(() => (document.activeElement as HTMLElement | null)?.blur());
    const footerButton = (name: string) => page.getByRole("button", { name, exact: true });

    await shoot("default");
    await inputButton(page).click();
    await shoot("picker");
    await option(page, "Japanese").click();
    await blur();
    await expect(footerButton("Download speech recognition (2.19 GB)")).toBeVisible();
    await shoot("needed");

    await footerButton("Download speech recognition (2.19 GB)").click();
    await expect(footerButton("Cancel")).toBeFocused();
    await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.emitRecognizerProgress(20));
    await expect(page.getByRole("progressbar")).toHaveAttribute("value", "20");
    await blur();
    await shoot("progress");
    await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.finishRecognizerDownload("failed"));
    await expect(footerButton("Retry download (2.19 GB)")).toBeFocused();
    await blur();
    await shoot("retry");

    await footerButton("Retry download (2.19 GB)").click();
    await expect(footerButton("Cancel")).toBeFocused();
    await page.evaluate(() =>
      window.__VOICE_AGENT_MOCK__?.finishRecognizerDownload("installed"),
    );
    await expect(footerButton("Talk in Japanese · Replies in English")).toBeFocused();
    await blur();
    await shoot("english");

    await chooseLanguage(page, "Japanese");
    await blur();
    await shoot("japanese");
    await page.getByText("Translate", { exact: true }).click();
    await expect(option(page, "English")).toBeFocused();
    await shoot("target");
    await page.keyboard.press("Escape");
    await shoot("incomplete");
    await page.keyboard.press("Enter");
    await expect(option(page, "English")).toBeFocused();
    await page.keyboard.press("Enter");
    await expect(footerButton("Translate Japanese into English")).toBeVisible();
    await shoot("translate");

    await chooseInput(page, "English");
    await option(page, "Japanese").click();
    await blur();
    await expect(footerButton("Translate English into Japanese")).toBeVisible();
    await shoot("reverse");
    await context.close();
  });
});
