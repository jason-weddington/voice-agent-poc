import AxeBuilder from "@axe-core/playwright";
import { expect, test, type Page } from "@playwright/test";

const talk = (page: Page) => page.getByRole("button", { name: "Talk", exact: true });
const notice = (page: Page) => page.locator(".startup-notice");
const dismiss = (page: Page) => page.getByRole("button", { name: "Dismiss connection warning" });

async function state(page: Page, next: "listening" | "thinking" | "speaking"): Promise<void> {
  await page.evaluate((value) => window.__VOICE_AGENT_MOCK__?.emitState(value), next);
  await expect(page.locator(".orb-stage")).toHaveAttribute("data-voice-state", next);
}

async function warn(page: Page, servers: string[]): Promise<void> {
  await page.evaluate((names) => window.__VOICE_AGENT_MOCK__?.emitMcpUnavailable(names), servers);
}

async function start(page: Page, captions = false): Promise<void> {
  await page.goto("/");
  if (captions) {
    await page.getByRole("checkbox", { name: "Show captions" }).check();
  }
  await talk(page).click();
  await expect(page.locator(".orb-stage")).toBeAttached();
  await state(page, "listening");
}

test("announce a failure, dismiss it by keyboard, and keep talking", async ({ page }) => {
  await page.goto("/");
  await expect(talk(page)).toBeEnabled();
  await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.setStartupMcpUnavailable(["tutor"]));
  await talk(page).click();
  const focused = await page.evaluateHandle(() => document.activeElement);
  await state(page, "listening");
  const alert = notice(page).getByRole("alert");
  await expect(alert).toHaveAttribute("aria-atomic", "true");
  await expect(alert).toHaveText("Couldn’t connect to the tutor MCP server. Check MCP servers in Setup → Advanced.");
  const orb = await page.locator(".orb-canvas").boundingBox();
  expect(await focused.evaluate((el) => document.activeElement === el)).toBe(true);
  expect((await new AxeBuilder({ page }).analyze()).violations).toEqual([]);
  await page.keyboard.press("Tab");
  await expect(dismiss(page)).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(notice(page)).toHaveCount(0);
  expect(await page.locator(".orb-canvas").boundingBox()).toEqual(orb);
  await warn(page, ["late"]);
  await state(page, "thinking");
  await state(page, "speaking");
  await state(page, "listening");
  await expect(notice(page)).toHaveCount(0);
  await page.keyboard.press("Escape");
  await talk(page).click();
  await expect(page.locator(".orb-stage")).toBeAttached();
  await expect(notice(page)).toHaveCount(0);
  await warn(page, ["dictionary", "tutor+v2"]);
  await expect(notice(page)).toContainText("Couldn’t connect to the dictionary and tutor+v2 MCP servers.");
  await page.keyboard.press("Escape");
  await talk(page).click();
  await expect(page.locator(".orb-stage")).toBeAttached();
  await warn(page, [" "]);
  await expect(notice(page)).toContainText("Couldn’t connect to an MCP server.");
  await page.keyboard.press("Tab");
  await expect(dismiss(page)).toBeFocused();
  await page.keyboard.press("Space");
  await expect(notice(page)).toHaveCount(0);
  await page.keyboard.press("Escape");
  await expect(talk(page)).toBeEnabled();
});

test("full screen keeps a scrollable warning below audible captions", async ({ page }) => {
  await page.setViewportSize({ width: 400, height: 494 });
  await start(page, true);
  await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.setFullscreen(true));
  await expect(page.locator(".app-shell")).toHaveAttribute("data-fullscreen", "true");
  await state(page, "speaking");
  await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.emitPhrase("Now you try.", true));
  await expect(page.locator(".captions")).toContainText("Now you try.");
  await warn(page, ["<em>literal</em>", ...Array.from({ length: 60 }, (_, i) => `test-server-${i}`)]);
  await expect(notice(page)).toContainText("<em>literal</em>");
  await expect(notice(page).locator("em")).toHaveCount(0);
  const text = notice(page).locator(".notice-text");
  expect(await text.evaluate((el) => el.scrollHeight > el.clientHeight)).toBe(true);
  await text.evaluate((el) => { el.scrollTop = el.scrollHeight; });
  expect(await text.evaluate((el) => el.scrollTop)).toBeGreaterThan(0);
  const captions = (await page.locator(".captions").boundingBox())!;
  const warning = (await notice(page).boundingBox())!;
  expect(warning.y).toBeGreaterThanOrEqual(captions.y + captions.height);
  expect(warning.x).toBe(16);
  expect(warning.y + warning.height).toBeCloseTo(494 - 16, 0);
  await dismiss(page).click();
  await expect(notice(page)).toHaveCount(0);
});

test("Translate ignores the MCP event", async ({ page }) => {
  await page.goto("/");
  await page.getByRole("radio", { name: "Translate", exact: true }).check();
  await page.getByRole("option", { name: "Japanese", exact: true }).click();
  await page.getByRole("button", { name: "Translate English into Japanese", exact: true }).click();
  await expect(page.locator(".orb-stage")).toBeAttached();
  await warn(page, ["tutor"]);
  await expect(notice(page)).toHaveCount(0);
});

test.describe("warning captures", () => {
  test.use({ deviceScaleFactor: 2 });
  for (const [file, width, height, names] of [
    ["mcp-one-dark", 668, 760, ["tutor"]],
    ["mcp-many-dark", 668, 760, ["tutor", "dictionary", "calendar"]],
    ["mcp-narrow", 400, 494, ["tutor", "dictionary", "calendar"]],
  ] as const) {
    test(file, async ({ page }) => {
      await page.setViewportSize({ width, height });
      await start(page);
      await warn(page, [...names]);
      const list = names.length === 1 ? "tutor MCP server" : "tutor, dictionary, and calendar MCP servers";
      await expect(notice(page)).toContainText(`Couldn’t connect to the ${list}.`);
      await page.screenshot({ path: `test-results/${file}.png` });
    });
  }
});
