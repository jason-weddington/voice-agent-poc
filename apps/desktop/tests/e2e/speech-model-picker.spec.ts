import { expect, test, type Page } from "@playwright/test";

const CHECKPOINT = {
  name: "jason-qwen3-tts-8bit",
  path: "/Users/example/.local/share/voice-agent-poc/models/jason-qwen3-tts-8bit",
};

async function openSetup(page: Page): Promise<void> {
  await page.goto("/");
  await expect(page.locator("#tts-model")).toBeVisible();
}

async function openSpeechModelPicker(page: Page): Promise<void> {
  await page.getByRole("button", { name: "Choose speech model" }).click();
  await expect(page.locator(".picker-dialog:not(.reset-dialog)")).toBeVisible();
}

const PRESETS = ["qwen3", "qwen3-0.6b", "qwen3-1.7b"];

test.describe("speech model picker", () => {
  test("lists a local checkpoint above the presets and selects its full path", async ({
    page,
  }) => {
    await openSetup(page);
    await page.evaluate((c) => {
      window.__VOICE_AGENT_MOCK__?.setTtsCheckpoints([c]);
    }, CHECKPOINT);
    await openSpeechModelPicker(page);

    const dialog = page.locator(".picker-dialog:not(.reset-dialog)");
    await expect(dialog.locator(".choice-group")).toHaveText([
      "On this Mac",
      "Presets",
    ]);
    const row = dialog.getByRole("button", { name: CHECKPOINT.name });
    await expect(row).toBeVisible();
    for (const preset of PRESETS) {
      await expect(
        dialog.getByRole("button", { name: preset, exact: true }),
      ).toBeVisible();
    }

    await row.click();
    await expect(page.locator("#tts-model")).toHaveValue(CHECKPOINT.path);
    await expect(page.locator("#tts-model + button + .basename")).toHaveText(
      CHECKPOINT.name,
    );

    await openSpeechModelPicker(page);
    await expect(
      dialog.getByRole("button", { name: CHECKPOINT.name }),
    ).toHaveClass(/selected/);
  });

  test("shows the empty hint and every preset with no checkpoints", async ({
    page,
  }) => {
    await openSetup(page);
    await openSpeechModelPicker(page);
    const dialog = page.locator(".picker-dialog:not(.reset-dialog)");
    await expect(dialog.locator(".choice-hint")).toHaveText(
      "No checkpoints yet. Put a Qwen3-TTS checkpoint folder in ~/.local/share/voice-agent-poc/models and it appears here.",
    );
    await expect(dialog.getByRole("button", { name: /models$/ })).toHaveCount(0);
    for (const preset of PRESETS) {
      await expect(
        dialog.getByRole("button", { name: preset, exact: true }),
      ).toBeVisible();
    }
  });

  test("the Speaker picker has no group labels", async ({ page }) => {
    await openSetup(page);
    await page.getByRole("button", { name: "Choose speaker" }).click();
    await expect(page.locator(".picker-dialog .choice-group")).toHaveCount(0);
    await expect(
      page.getByRole("button", { name: "ryan", exact: true }),
    ).toBeVisible();
  });
});
