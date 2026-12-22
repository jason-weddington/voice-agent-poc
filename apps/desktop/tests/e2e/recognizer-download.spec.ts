import AxeBuilder from "@axe-core/playwright";
import { expect, test, type Page } from "@playwright/test";

const OFFER = "Voice Agent needs a one-time download to understand Japanese.";
const FAILURE = "Couldn’t download Japanese speech recognition. Try again.";
const DOWNLOAD = "Download speech recognition (2.19 GB)";
const RETRY = "Retry download (2.19 GB)";

async function openSetup(page: Page): Promise<void> {
  await page.goto("/");
  await expect(page.locator("#tts-model")).toBeVisible();
  await expect(page.getByRole("button", { name: "Talk" })).toBeEnabled();
}

const footer = (page: Page) => page.locator(".setup-footer");
const footerButton = (page: Page, name: string) =>
  footer(page).getByRole("button", { name, exact: true });

async function chooseInput(page: Page, name: string): Promise<void> {
  await page.locator("#input-language").click();
  await page.getByRole("option", { name, exact: true }).click();
}

function downloadCalls(page: Page) {
  return page.evaluate(
    () => window.__VOICE_AGENT_MOCK__?.getRecognizerDownloadCalls() ?? [],
  );
}

function cancelCount(page: Page) {
  return page.evaluate(() => window.__VOICE_AGENT_MOCK__?.getRecognizerCancelCount() ?? 0);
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

async function expectTransfer(page: Page): Promise<void> {
  await expect(footer(page).getByRole("status")).toHaveText(
    "Downloading Japanese speech recognition…",
  );
  await expect(footerButton(page, "Cancel")).toBeFocused();
}

test.describe("Speech recognition download", () => {
  const pageErrors: string[] = [];
  test.beforeEach(({ page }) => {
    pageErrors.length = 0;
    page.on("pageerror", (error) => pageErrors.push(error.message));
  });
  test.afterEach(() => {
    expect(pageErrors).toEqual([]);
  });

  test("journey: download, cancel, fail and retry", async ({ page }) => {
    await openSetup(page);
    await chooseInput(page, "Japanese");
    await expect(footer(page).getByRole("status")).toHaveText(OFFER);
    await expectNoAxeViolations(page);

    await footerButton(page, DOWNLOAD).click();
    await expectTransfer(page);
    await expectNoAxeViolations(page);
    await footerButton(page, "Cancel").click();
    await expect(footerButton(page, DOWNLOAD)).toBeFocused();
    await expect(footer(page).getByRole("status")).toHaveText(OFFER);
    expect(await cancelCount(page)).toBe(1);

    await footerButton(page, DOWNLOAD).click();
    await expectTransfer(page);
    await finish(page, "failed");
    await expect(footer(page).getByRole("alert")).toHaveText(FAILURE);
    await expect(footerButton(page, RETRY)).toBeFocused();
    await expectNoAxeViolations(page);

    await footerButton(page, RETRY).click();
    await expectTransfer(page);
    await finish(page, "installed");
    await expect(footerButton(page, "Talk in Japanese · Replies in English")).toBeFocused();
    await expect(footer(page).getByRole("status")).toHaveCount(0);
    await expect(page.locator(".setup-fields")).not.toHaveAttribute("inert");
    expect(await downloadCalls(page)).toEqual(["Japanese", "Japanese", "Japanese"]);
  });

  test("nothing downloads until the button, which shows the size the bridge reports", async ({
    page,
  }) => {
    await openSetup(page);
    await chooseInput(page, "Japanese");
    await expect(footerButton(page, DOWNLOAD)).toBeVisible();
    expect(await downloadCalls(page)).toEqual([]);

    await page.evaluate(() =>
      window.__VOICE_AGENT_MOCK__?.setRecognizerSize("French", 739_508_576),
    );
    await chooseInput(page, "French");
    await expect(footerButton(page, "Download speech recognition (0.74 GB)")).toBeVisible();

    // French replies make a translation from French incomplete, so there is nothing to offer.
    await page.locator("#output-language").click();
    await page.getByRole("option", { name: "French", exact: true }).click();
    await page.getByText("Translate", { exact: true }).click();
    await page.keyboard.press("Escape");
    await expect(footerButton(page, "Translate")).toBeDisabled();
    await expect(footer(page).getByRole("button")).toHaveCount(1);
    await expect(footer(page).getByRole("status")).toHaveCount(0);
    expect(await downloadCalls(page)).toEqual([]);
  });

  test("a transfer leaves the form visible but inert and reports progress", async ({ page }) => {
    await openSetup(page);
    await chooseInput(page, "Japanese");
    await footerButton(page, DOWNLOAD).click();
    await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.emitRecognizerProgress(20));

    const fields = page.locator(".setup-fields");
    await expect(fields).toBeVisible();
    await expect(fields).toHaveAttribute("inert");
    const bar = page.getByRole("progressbar", { name: "Japanese speech recognition download" });
    await expect(bar).toHaveAttribute("value", "20");
    await expect(bar).toHaveAttribute("max", "100");
    const percent = footer(page).getByText("20%", { exact: true });
    await expect(percent).toBeVisible();
    await expect(percent).toHaveAttribute("aria-hidden", "true");
    await expect(page.locator("[role=status], [role=alert], [aria-live]").filter({ hasText: "20%" }))
      .toHaveCount(0);
  });

  test("the start button waits for a check and ignores a late answer", async ({ page }) => {
    await openSetup(page);
    await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.holdRecognizerChecks(true));
    await chooseInput(page, "Japanese");
    await expect(footerButton(page, "Talk in Japanese · Replies in English")).toBeDisabled();
    await chooseInput(page, "French");
    const french = footerButton(page, "Talk in French · Replies in English");
    await expect(french).toBeDisabled();
    await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.releaseRecognizerChecks("French"));
    await expect(french).toBeEnabled();
    // The missing Japanese recognizer answers last.
    await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.releaseRecognizerChecks("Japanese"));
    await expect(french).toBeEnabled();
    await expect(footer(page).getByRole("button")).toHaveCount(1);
    await expect(footer(page).getByRole("status")).toHaveCount(0);
  });
});
