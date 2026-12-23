import { expect, test, type Page } from "@playwright/test";

test.describe.configure({ timeout: 90_000 });
test.use({ viewport: { width: 668, height: 760 }, deviceScaleFactor: 2 });

const talk = (page: Page) => page.getByRole("button", { name: "Talk", exact: true });
const provider = (page: Page, name: string) =>
  page.getByRole("radiogroup", { name: "Provider" }).getByText(name, { exact: true });
const saved = (page: Page) => page.getByText("Saved in Keychain", { exact: false });
const paste = (page: Page) => page.getByRole("button", { name: "Paste API key" });
const button = (page: Page, name: string) => page.getByRole("button", { name, exact: true });

async function openSetup(page: Page): Promise<void> {
  await page.goto("/");
  await expect(talk(page)).toBeEnabled();
}

async function capture(page: Page, state: string): Promise<void> {
  await page.locator(state === "translate" ? "#translation-heading" : "#conversation-heading")
    .evaluate((heading) => heading.scrollIntoView({ block: "start" }));
  await page.evaluate(() => document.fonts.ready.then(() => undefined));
  await page.screenshot({ path: `test-results/provider-${state}.png` });
}

test("paste, recover from a refused key, restart and remove", async ({ page }) => {
  await openSetup(page);
  await capture(page, "ollama");
  await provider(page, "Claude").click();
  await expect(talk(page)).toBeDisabled();
  await capture(page, "empty");

  await paste(page).click();
  await expect(page.getByRole("alert")).toHaveText("Copy your Anthropic API key, then try again.");
  await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.setClipboardKey("  sample key\n"));
  await paste(page).click();
  await expect(saved(page)).toBeVisible();
  await capture(page, "saved");

  await talk(page).click();
  await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.emitEnded("Provider refused", "auth_refused"));
  await expect(page.getByRole("alert")).toHaveText(
    "Anthropic rejected the API key. Replace it or switch to Ollama.",
  );
  await expect(talk(page)).toBeDisabled();
  await capture(page, "refused");

  await button(page, "Replace…").click();
  await capture(page, "replace");
  await button(page, "Cancel").click();
  await expect(saved(page)).toBeVisible();
  await expect(talk(page)).toBeDisabled();

  await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.setKeychainWriteFailure(true));
  await button(page, "Replace…").click();
  await button(page, "Paste and replace").click();
  await expect(page.getByText("Could not access the Anthropic API key in Keychain.")).toBeVisible();
  await expect(saved(page)).toBeVisible();
  await expect(talk(page)).toBeDisabled();

  await page.evaluate(() => {
    window.__VOICE_AGENT_MOCK__?.setKeychainWriteFailure(false);
    window.__VOICE_AGENT_MOCK__?.setClipboardKey("replacement sample");
  });
  await button(page, "Replace…").click();
  await button(page, "Paste and replace").click();
  await talk(page).click();
  await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.emitEnded("Provider refused", "auth_refused"));
  await expect(page.getByRole("alert")).toHaveText(
    "Anthropic rejected the API key. Replace it or switch to Ollama.",
  );
  await button(page, "Remove…").click();
  await button(page, "Remove key").click();
  await expect(paste(page)).toBeVisible();
  await expect(page.getByRole("alert")).toHaveCount(0);
  await expect(talk(page)).toBeDisabled();
  const calls = await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.getStartCalls());
  expect(calls).toHaveLength(2);
  expect(calls?.every((settings) => settings.provider === "claude")).toBe(true);
});

test("keep model IDs and Keychain status across provider, mode and reset changes", async ({ page }) => {
  await openSetup(page);
  await page.getByRole("textbox", { name: "Ollama model" }).fill("local:custom");
  await provider(page, "Claude").click();
  await button(page, "Choose Claude model").click();
  await button(page, "claude-opus-5-6").click();
  const model = page.getByRole("textbox", { name: "Claude model" });
  await expect(model).toHaveValue("claude-opus-5-6");
  await model.fill("  next-claude  ");
  await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.setClipboardKey("sample key"));
  await paste(page).click();
  await talk(page).click();
  await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.emitEnded("Model missing", "unknown_model"));
  await expect(page.getByRole("alert")).toHaveText(
    "Anthropic doesn’t recognize this model ID. Check it or choose another.",
  );
  expect(await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.getStartCalls()[0]?.claude_model))
    .toBe("  next-claude  ");

  await provider(page, "Ollama").click();
  await expect(page.getByRole("textbox", { name: "Ollama model" })).toHaveValue("local:custom");
  await provider(page, "Claude").click();
  await expect(model).toHaveValue("  next-claude  ");
  await page.locator("#output-language").click();
  await page.getByRole("option", { name: "Japanese", exact: true }).click();
  await page.getByText("Translate", { exact: true }).click();
  await expect(model).toHaveCount(0);
  await expect(page.getByRole("textbox", { name: "Ollama model" })).toHaveValue("local:custom");
  await capture(page, "translate");
  await page.getByText("Converse", { exact: true }).click();
  await expect(model).toHaveValue("  next-claude  ");
  await button(page, "Reset to defaults").click();
  await button(page, "Reset").click();
  await provider(page, "Claude").click();
  await expect(saved(page)).toBeVisible();
  await expect(model).toHaveValue("claude-sonnet-5-6");
});

for (const value of ["unfinished", "-1", "4294967296"]) {
  test(`hidden Ollama context-window draft "${value}" does not block Claude`, async ({ page }) => {
    await openSetup(page);
    await page.getByText("Advanced", { exact: true }).click();
    const context = page.getByRole("textbox", { name: "Context window" });
    await context.fill(value);
    await provider(page, "Claude").click();
    await expect(context).toHaveCount(0);
    await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.setClipboardKey("sample key"));
    await paste(page).click();
    await talk(page).click();
    await expect.poll(() => page.evaluate(
      () => window.__VOICE_AGENT_MOCK__?.getStartCalls().length,
    )).toBe(1);
    expect(await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.getStartCalls()[0]?.num_ctx)).toBeNull();
    await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.emitState("idle"));
    await page.keyboard.press("Escape");
    await provider(page, "Ollama").click();
    await expect(context).toHaveValue(value);
  });
}
