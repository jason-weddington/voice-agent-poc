import { expect, test, type Page } from "@playwright/test";

const DIALOG = ".picker-dialog:not(.reset-dialog)";
const CLOUD = [
  "glm-5.3-flash:cloud",
  "glm-5.4:cloud",
  "deepseek-v4.1-flash:1214-cloud",
  "deepseek-v4-pro:cloud",
];

async function openSetup(page: Page): Promise<void> {
  await page.goto("/");
  await expect(page.locator("#ollama-model")).toBeVisible();
}

async function openPicker(page: Page): Promise<void> {
  await page.getByRole("button", { name: "Choose Ollama model" }).click();
  await expect(page.locator(DIALOG)).toBeVisible();
  await expect(page.locator(`${DIALOG} h2`)).toHaveText("Ollama model");
}

test.use({ viewport: { width: 1440, height: 900 }, deviceScaleFactor: 2 });

test.describe("ollama model picker", () => {
  test("chooses a local model, then a cloud model", async ({ page }) => {
    await openSetup(page);
    await page.evaluate(() => {
      window.__VOICE_AGENT_MOCK__?.setOllamaModels(["llama3:8b", "gemma4:12b"]);
    });
    await openPicker(page);
    const dialog = page.locator(DIALOG);
    await expect(dialog.locator(".choice-group")).toHaveText([
      "On this Mac",
      "Ollama Cloud",
    ]);
    await expect(dialog.getByRole("button", { name: "gemma4:12b" })).toBeVisible();
    for (const name of CLOUD) {
      await expect(
        dialog.getByRole("button", { name, exact: true }),
      ).toBeVisible();
    }
    await page.screenshot({
      path: "test-results/r3-setup-picker-ollama.png",
    });

    await dialog.getByRole("button", { name: "gemma4:12b" }).click();
    await expect(page.locator("#ollama-model")).toHaveValue("gemma4:12b");

    await openPicker(page);
    await expect(
      dialog.getByRole("button", { name: "gemma4:12b" }),
    ).toHaveClass(/selected/);
    await dialog.getByRole("button", { name: "glm-5.4:cloud", exact: true }).click();
    await expect(page.locator("#ollama-model")).toHaveValue("glm-5.4:cloud");

    await openPicker(page);
    await expect(
      dialog.getByRole("button", { name: "glm-5.4:cloud", exact: true }),
    ).toHaveClass(/selected/);
  });

  test("unreachable server shows the hint, the cloud rows and accepts a typed name", async ({
    page,
  }) => {
    await openSetup(page);
    await page.evaluate(() => {
      window.__VOICE_AGENT_MOCK__?.setOllamaModels(null);
    });
    const url = await page.locator("#ollama-url").inputValue().catch(() => "");
    await openPicker(page);
    const dialog = page.locator(DIALOG);
    await expect(dialog.locator(".choice-hint")).toHaveText(
      /^Ollama isn't running at .+\.$/,
    );
    if (url) {
      await expect(dialog.locator(".choice-hint")).toContainText(url);
    }
    for (const name of CLOUD) {
      await expect(
        dialog.getByRole("button", { name, exact: true }),
      ).toBeVisible();
    }
    await dialog.getByRole("textbox").fill("my-custom:7b");
    await dialog.getByRole("button", { name: "Use value" }).click();
    await expect(page.locator("#ollama-model")).toHaveValue("my-custom:7b");
  });
});
