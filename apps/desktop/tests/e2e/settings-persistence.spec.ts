import { expect, test, type Page } from "@playwright/test";

async function openSetup(page: Page): Promise<void> {
  await page.goto("/");
  await expect(page.locator("#tts-model")).toBeVisible();
  await expect(page.getByRole("button", { name: "Talk" })).toBeEnabled();
}

async function saveCount(page: Page): Promise<number> {
  return page.evaluate(
    () => window.__VOICE_AGENT_MOCK__?.getSaveCalls().length ?? 0,
  );
}

test.describe("settings persistence", () => {
  test("speech model, system prompt, an Advanced field and flame colour survive a reload", async ({
    page,
  }) => {
    await openSetup(page);
    await page.locator("#tts-model").fill("my-finetune");
    await page.locator("summary", { hasText: "Advanced" }).click();
    await page.getByLabel("System prompt", { exact: true }).fill("Be brief.");
    await page.getByLabel("Context window", { exact: true }).fill("8192");
    await page.getByText("Ember", { exact: true }).click();

    await expect
      .poll(() =>
        page.evaluate(() => ({
          settings: window.__VOICE_AGENT_MOCK__?.getSaveCalls().at(-1),
          flameColor: localStorage.getItem("voice-agent.flame-color"),
        })),
      )
      .toMatchObject({
        settings: {
          tts_model: "my-finetune",
          system_prompt: "Be brief.",
          num_ctx: 8192,
        },
        flameColor: "ember",
      });
    expect(
      await page.evaluate(
        () => window.__VOICE_AGENT_MOCK__?.getStartCalls().length ?? 0,
      ),
    ).toBe(0);

    await page.reload();
    await expect(page.locator("#tts-model")).toHaveValue(
      "my-finetune",
    );
    await page.locator("summary", { hasText: "Advanced" }).click();
    await expect(page.getByLabel("System prompt", { exact: true })).toHaveValue(
      "Be brief.",
    );
    await expect(page.getByLabel("Context window", { exact: true })).toHaveValue(
      "8192",
    );
    await expect(page.getByRole("radio", { name: /ember/i })).toBeChecked();
  });

  test("no save is recorded before or right after hydration, and a fresh context shows stock defaults", async ({
    page,
    browser,
  }) => {
    await openSetup(page);
    await page.waitForTimeout(1000);
    expect(await saveCount(page)).toBe(0);

    await page.locator("#tts-model").fill("changed");
    await expect.poll(() => saveCount(page)).toBeGreaterThan(0);

    const fresh = await browser.newContext();
    const freshPage = await fresh.newPage();
    await openSetup(freshPage);
    await expect(
      freshPage.locator("#tts-model"),
    ).not.toHaveValue("changed");
    await expect(
      freshPage.locator("#tts-model"),
    ).toHaveValue(
      await freshPage.evaluate(
        () => window.__VOICE_AGENT_MOCK__?.getDefaultSettings().tts_model ?? "",
      ),
    );
    await fresh.close();
  });

  test("a stored end-of-turn pause survives an edit in Setup", async ({
    page,
  }) => {
    await page.addInitScript(() => {
      localStorage.setItem(
        "voice-agent-mock-settings",
        JSON.stringify({ end_of_turn_pause_ms: 1000 }),
      );
    });
    await openSetup(page);
    await page.locator("#tts-model").fill("my-finetune");

    await expect.poll(() => saveCount(page)).toBeGreaterThan(0);
    const last = await page.evaluate(() =>
      window.__VOICE_AGENT_MOCK__?.getSaveCalls().at(-1),
    );
    expect(last?.tts_model).toBe("my-finetune");
    expect(last?.end_of_turn_pause_ms).toBe(1000);
  });

  test("an invalid draft is not saved", async ({ page }) => {
    await openSetup(page);
    await page.locator("summary", { hasText: "Advanced" }).click();
    await page.getByLabel("Context window", { exact: true }).fill("8192");
    await expect.poll(() => saveCount(page)).toBeGreaterThan(0);
    const before = await saveCount(page);

    await page.getByLabel("Context window", { exact: true }).fill("32.5");
    await page.waitForTimeout(1000);
    expect(await saveCount(page)).toBe(before);

    await page.reload();
    await page.locator("summary", { hasText: "Advanced" }).click();
    await expect(page.getByLabel("Context window", { exact: true })).toHaveValue(
      "8192",
    );
  });
});
