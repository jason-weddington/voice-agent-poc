import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { inflateSync } from "node:zlib";
import AxeBuilder from "@axe-core/playwright";
import { expect, test, type Page } from "@playwright/test";

const TEST_RESULTS_DIR = path.resolve(process.cwd(), "test-results");

interface DecodedPng {
  width: number;
  height: number;
  bitDepth: number;
  colorType: number;
  pixels: Uint8Array;
}

function readPngDimensions(buffer: Buffer): { width: number; height: number } {
  const sig = buffer.subarray(0, 8);
  expect(sig.equals(Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]))).toBe(true);
  const width = buffer.readUInt32BE(16);
  const height = buffer.readUInt32BE(20);
  return { width, height };
}

function pngFilter4Predictor(a: number, b: number, c: number): number {
  const p = a + b - c;
  const pa = Math.abs(p - a);
  const pb = Math.abs(p - b);
  const pc = Math.abs(p - c);
  if (pa <= pb && pa <= pc) {
    return a;
  }
  if (pb <= pc) {
    return b;
  }
  return c;
}

function decodePng(buffer: Buffer): DecodedPng {
  const { width, height } = readPngDimensions(buffer);
  const bitDepth = buffer.readUInt8(24);
  const colorType = buffer.readUInt8(25);
  const channels = colorType === 6 ? 4 : colorType === 2 ? 3 : 0;
  if (bitDepth !== 8 || channels === 0) {
    throw new Error(
      `Unsupported PNG format for pixel inspection: bitDepth=${bitDepth}, colorType=${colorType}`,
    );
  }

  const idatChunks: Buffer[] = [];
  let offset = 8;
  while (offset < buffer.length) {
    const length = buffer.readUInt32BE(offset);
    const type = buffer.subarray(offset + 4, offset + 8).toString("ascii");
    const data = buffer.subarray(offset + 8, offset + 8 + length);
    if (type === "IDAT") {
      idatChunks.push(data);
    } else if (type === "IEND") {
      break;
    }
    offset += 12 + length;
  }

  const raw = inflateSync(Buffer.concat(idatChunks));
  const stride = width * channels;
  const pixels = new Uint8Array(height * stride);
  let src = 0;

  for (let y = 0; y < height; y++) {
    const filter = raw[src++];
    const rowStart = y * stride;
    const prevRowStart = (y - 1) * stride;

    for (let x = 0; x < stride; x++) {
      const value = raw[src++];
      const a = x >= channels ? pixels[rowStart + x - channels] : 0;
      const b = y > 0 ? pixels[prevRowStart + x] : 0;
      const c = y > 0 && x >= channels ? pixels[prevRowStart + x - channels] : 0;
      let recon = value;
      if (filter === 1) {
        recon = (value + a) & 0xff;
      } else if (filter === 2) {
        recon = (value + b) & 0xff;
      } else if (filter === 3) {
        recon = (value + ((a + b) >> 1)) & 0xff;
      } else if (filter === 4) {
        recon = (value + pngFilter4Predictor(a, b, c)) & 0xff;
      }
      pixels[rowStart + x] = recon;
    }
  }

  return { width, height, bitDepth, colorType, pixels };
}

function attachErrorCollectors(page: Page): {
  pageErrors: string[];
  consoleErrors: string[];
  fontFailures: string[];
  consoleMessages: string[];
} {
  const pageErrors: string[] = [];
  const consoleErrors: string[] = [];
  const fontFailures: string[] = [];
  const consoleMessages: string[] = [];

  page.on("pageerror", (err) => {
    pageErrors.push(err.message);
  });
  page.on("console", (msg) => {
    const text = msg.text();
    consoleMessages.push(text);
    if (msg.type() === "error") {
      consoleErrors.push(text);
    }
  });
  page.on("response", (response) => {
    if (response.url().includes("/fonts/") && response.url().endsWith(".woff2")) {
      if (!response.ok()) {
        fontFailures.push(`${response.status()} ${response.url()}`);
      }
    }
  });
  page.on("requestfailed", (request) => {
    if (request.url().includes("/fonts/") && request.url().endsWith(".woff2")) {
      fontFailures.push(`FAILED ${request.url()}`);
    }
  });

  return { pageErrors, consoleErrors, fontFailures, consoleMessages };
}

async function assertFontsLoaded(page: Page): Promise<void> {
  const result = await page.evaluate(async () => {
    await document.fonts.ready;
    return {
      instrumentSans: document.fonts.check('14px "Instrument Sans"'),
      commitMono: document.fonts.check('13px "Commit Mono"'),
    };
  });
  expect(result.instrumentSans).toBe(true);
  expect(result.commitMono).toBe(true);
}

test.describe("desktop r2 Setup and WebGL2 Solar Orb (r4)", () => {
  // Software-rendered WebGL is slow when many workers share a loaded host.
  test.describe.configure({ timeout: 120_000 });

  test("Setup form hydration, pickers, basename display, switches, validation, rejection, and axe", async ({
    page,
  }) => {
    const errors = attachErrorCollectors(page);
    await page.setViewportSize({ width: 668, height: 678 });
    await page.goto("/");

    const talkBtn = page.getByRole("button", { name: "Talk" });
    await expect(talkBtn).toBeEnabled();
    await assertFontsLoaded(page);

    const form = page.locator("form");
    // Stock defaults hydrated
    const ttsModelInput = form.getByLabel("Speech model", { exact: true });
    await expect(ttsModelInput).toHaveValue(
      "mlx-community/Qwen3-TTS-12Hz-1.7B-CustomVoice-8bit",
    );
    await expect(form.getByLabel("Ollama model", { exact: true })).toHaveValue(
      "qwen4:35b-a3b-dflash2-nvfp4",
    );
    await expect(
      form.getByRole("radio", { name: "Off", exact: true }),
    ).toBeChecked();

    // Verify r2 typography and Thinking segment line-height match app-r2.html
    const textareaStyles = await form.evaluate((el) => {
      const names = ["tts-instruct", "system-prompt", "mcp"];
      return names.map((name) => {
        const node = el.querySelector(`textarea[name="${name}"]`);
        if (!node) {
          throw new Error(`Missing textarea[name="${name}"]`);
        }
        const style = getComputedStyle(node);
        return { name, fontFamily: style.fontFamily, fontSize: style.fontSize };
      });
    });
    for (const style of textareaStyles) {
      expect(style.fontFamily).toContain("Instrument Sans");
      expect(style.fontSize).toBe("14px");
    }
    const thinkingLineHeight = await form
      .locator(".levels label")
      .first()
      .evaluate((el) => getComputedStyle(el).lineHeight);
    expect(thinkingLineHeight).toBe("32px");

    // Axe accessibility check on Setup
    const axeResults = await new AxeBuilder({ page }).analyze();
    expect(axeResults.violations).toEqual([]);

    // Preset dialogs for tts_model and tts_voice (no automatic re-sync)
    await form.getByRole("button", { name: "Choose speaker" }).click();
    const dialog = page.getByRole("dialog");
    await expect(dialog).toBeVisible();
    await expect(dialog.getByRole("button", { name: "ryan" })).toBeVisible();
    await expect(dialog.getByRole("button", { name: "uncle_fu" })).toBeVisible();
    await expect(dialog.getByRole("button", { name: "af_heart" })).toHaveCount(0);
    await dialog.getByRole("button", { name: "uncle_fu" }).click();
    await expect(dialog).toBeHidden();
    await expect(form.getByLabel("Speaker", { exact: true })).toHaveValue(
      "uncle_fu",
    );

    await form.getByRole("button", { name: "Choose speech model" }).click();
    await expect(dialog).toBeVisible();
    for (const preset of ["qwen3", "qwen3-0.6b", "qwen3-1.7b"]) {
      await expect(dialog.getByRole("button", { name: preset, exact: true })).toBeVisible();
    }
    for (const removed of ["kokoro", "chatterbox", "soprano"]) {
      await expect(dialog.getByRole("button", { name: removed })).toHaveCount(0);
    }
    await dialog.getByRole("button", { name: "qwen3-0.6b", exact: true }).click();
    await expect(dialog).toBeHidden();
    await expect(ttsModelInput).toHaveValue("qwen3-0.6b");
    // Amended criterion 5: speaker must NOT be automatically re-synced when model changes
    await expect(form.getByLabel("Speaker", { exact: true })).toHaveValue(
      "uncle_fu",
    );

    // Custom free-text path in Speech model verifies basename-at-rest and focus reveal
    await form.getByRole("button", { name: "Choose speech model" }).click();
    await dialog.getByLabel("Speech model").fill("~/.models/custom-tts-model");
    await dialog.getByRole("button", { name: "Use value" }).click();
    await expect(ttsModelInput).toHaveValue("~/.models/custom-tts-model");
    await expect(ttsModelInput).toHaveAttribute(
      "title",
      "~/.models/custom-tts-model",
    );
    const modelBasename = ttsModelInput.locator("..").locator(".basename");
    await expect(modelBasename).toHaveText("custom-tts-model");
    await expect(modelBasename).toBeVisible();
    await ttsModelInput.focus();
    await expect(modelBasename).toBeHidden();
    await ttsModelInput.blur();
    await expect(modelBasename).toBeVisible();

    // Verify all 6 pickPath fields + cancel leaving value unchanged
    await page.getByRole("button", { name: "Choose workspace" }).click();
    await expect(page.getByLabel("Workspace", { exact: true })).toHaveValue(
      "~/workspace",
    );
    await page.evaluate(() => {
      window.__VOICE_AGENT_MOCK__?.setNextPickPath(null);
    });
    await page.getByRole("button", { name: "Choose workspace" }).click();
    await expect(page.getByLabel("Workspace", { exact: true })).toHaveValue(
      "~/workspace",
    );

    await page.getByRole("button", { name: "Choose context file" }).click();
    await expect(page.getByLabel("Context file", { exact: true })).toHaveValue(
      "~/workspace/AGENTS.md",
    );

    // Open Advanced for remaining pickers and validation tests
    await page.locator("summary", { hasText: "Advanced" }).click();
    await page.getByRole("button", { name: "Choose vocabulary" }).click();
    await expect(page.getByLabel("Vocabulary", { exact: true })).toHaveValue(
      "~/.config/voice-agent/config.json",
    );
    await page.getByRole("button", { name: "Choose mcp config" }).click();
    await expect(page.getByLabel("MCP config", { exact: true })).toHaveValue(
      "~/.config/voice-agent/config.json",
    );
    await page.getByRole("button", { name: "Choose log folder" }).click();
    await expect(page.getByLabel("Log folder", { exact: true })).toHaveValue(
      "~/workspace",
    );
    await page.getByRole("button", { name: "Choose session database" }).click();
    await expect(
      page.getByLabel("Session database", { exact: true }),
    ).toHaveValue("~/.local/share/voice-agent-poc/sessions/talos.db");

    const pickCalls = await page.evaluate(
      () => window.__VOICE_AGENT_MOCK__?.getPickPathCalls() ?? [],
    );
    expect(pickCalls).toEqual([
      { directory: true },
      { directory: true },
      { directory: false },
      { directory: false, filters: [{ name: "JSON", extensions: ["json"] }] },
      { directory: false, filters: [{ name: "JSON", extensions: ["json"] }] },
      { directory: true },
      {
        directory: false,
        filters: [{ name: "SQLite", extensions: ["db", "sqlite", "sqlite3"] }],
      },
    ]);

    // Placeholders name the folder they mean
    await expect(page.getByLabel("Workspace", { exact: true })).toHaveAttribute(
      "placeholder",
      "Home folder",
    );
    await expect(
      page.getByLabel("Context file", { exact: true }),
    ).toHaveAttribute("placeholder", "AGENTS.md in the workspace");

    // Inverted switches
    const toolsSwitch = page.getByLabel("Allow read-only workspace tools");
    await toolsSwitch.uncheck();
    await expect(page.getByLabel("Workspace", { exact: true })).toBeDisabled();
    await expect(
      page.getByRole("button", { name: "Choose workspace" }),
    ).toBeDisabled();
    await expect(page.getByLabel("Workspace", { exact: true })).toHaveValue(
      "~/workspace",
    );

    const logsSwitch = page.getByLabel("Save session logs and microphone audio");
    const sessionDbInput = page.getByLabel("Session database", { exact: true });
    await expect(sessionDbInput).toHaveAttribute(
      "placeholder",
      "talos.db in session folder",
    );
    await logsSwitch.uncheck();
    await expect(page.getByLabel("Log folder", { exact: true })).toBeDisabled();
    await expect(
      page.getByRole("button", { name: "Choose log folder" }),
    ).toBeDisabled();
    await expect(sessionDbInput).toHaveAttribute("placeholder", "In memory");

    // Inline validation (closes Advanced first to verify auto-expansion)
    await page.locator("summary", { hasText: "Advanced" }).click();
    await expect(page.locator("details")).not.toHaveAttribute("open", "");

    // Open, enter invalid num_ctx, close, submit
    await page.locator("summary", { hasText: "Advanced" }).click();
    await page.getByLabel("Context window", { exact: true }).fill("32.5");
    await page.locator("summary", { hasText: "Advanced" }).click();
    await talkBtn.click();
    await expect(page.locator("details")).toHaveAttribute("open", "");
    await expect(page.getByRole("alert")).toContainText("integer");

    // Malformed mcp_servers line rejected inline
    await page.getByLabel("Context window", { exact: true }).fill("8192");
    await page.getByLabel("MCP servers", { exact: true }).fill("not-a-pair");
    await talkBtn.click();
    await expect(page.getByRole("alert")).toContainText("name=url");

    // Empty name or value on mcp_servers rejected inline
    await page.getByLabel("MCP servers", { exact: true }).fill("=https://a.test");
    await talkBtn.click();
    await expect(page.getByRole("alert")).toContainText("name=url");

    // Blank required field rejected inline
    const savedSessionId = "custom-session";
    await page.getByLabel("Session ID", { exact: true }).fill("   ");
    await page
      .getByLabel("MCP servers", { exact: true })
      .fill("docs=https://example.com/mcp?token=abc=def");
    await talkBtn.click();
    await expect(page.getByRole("alert")).toContainText("Session ID");

    // Blank log_dir falls back to defaultSettings().log_dir even when no_log is true
    await page.getByLabel("Session ID", { exact: true }).fill(savedSessionId);
    await page.getByLabel("Log folder", { exact: true }).evaluate((el) => {
      const input = el as HTMLInputElement;
      const wasDisabled = input.disabled;
      input.disabled = false;
      input.value = "   ";
      input.dispatchEvent(new Event("input", { bubbles: true }));
      input.disabled = wasDisabled;
    });

    // Think selection + rejected startConversation keeps Setup visible with edits intact
    await page.getByRole("radio", { name: "High", exact: true }).check();
    await page.getByLabel("Voice direction", { exact: true }).fill("Calm tone");
    await page.evaluate(() => {
      window.__VOICE_AGENT_MOCK__?.setStartError("Engine rejected settings");
    });
    await talkBtn.click();

    await expect(page.getByRole("alert")).toHaveText(
      "Engine rejected settings",
    );
    await expect(talkBtn).toBeVisible();
    await expect(page.getByLabel("Workspace", { exact: true })).toHaveValue(
      "~/workspace",
    );

    const startCalls = await page.evaluate(
      () => window.__VOICE_AGENT_MOCK__?.getStartCalls() ?? [],
    );
    expect(startCalls).toHaveLength(1);
    expect(startCalls[0]).toEqual({
      tts_model: "~/.models/custom-tts-model",
      tts_voice: "uncle_fu",
      tts_instruct: "Calm tone",
      show_captions: false,
      highlight_spoken_words: false,
      show_furigana: false,
      provider: "ollama",
      claude_model: "claude-sonnet-5-6",
      effort: "low",
      ollama_model: "qwen4:35b-a3b-dflash2-nvfp4",
      think: "high",
      workspace: null,
      no_workspace: true,
      context_file: "~/workspace/AGENTS.md",
      system_prompt: null,
      num_ctx: 8192,
      ollama_url: "http://127.0.0.1:11434",
      vocab_path: "~/.config/voice-agent/config.json",
      mcp_config: "~/.config/voice-agent/config.json",
      mcp_servers: [
        { name: "docs", url: "https://example.com/mcp?token=abc=def" },
      ],
      no_log: true,
      log_dir: "~/.local/share/voice-agent-poc/sessions",
      session_db: "~/.local/share/voice-agent-poc/sessions/talos.db",
      session_id: "custom-session",
      mode: "converse",
      input_language: "English",
      second_input_language: null,
      output_language: "English",
      end_of_turn_pause_ms: 288,
    });

    // Logs never leak secret-bearing values
    const joinedLogs = errors.consoleMessages.join("\n");
    expect(joinedLogs).not.toContain("http://127.0.0.1:11434");
    expect(joinedLogs).not.toContain("token=abc=def");

    expect(errors.fontFailures).toEqual([]);
    expect(errors.pageErrors).toEqual([]);
    expect(errors.consoleErrors).toEqual([]);
  });

  test("Conversation WebGL2 orb rendering, events, Escape, ended error, and fullscreen hook", async ({
    page,
  }) => {
    const errors = attachErrorCollectors(page);
    await page.setViewportSize({ width: 668, height: 678 });
    await page.goto("/");

    const talkBtn = page.getByRole("button", { name: "Talk" });
    await expect(talkBtn).toBeEnabled();
    await assertFontsLoaded(page);

    // Edit a field before starting so we can confirm preservation across turns
    const ollamaInput = page.getByLabel("Ollama model", { exact: true });
    await ollamaInput.fill("qwen-custom-edit");

    await talkBtn.click();

    const stage = page.locator(".orb-stage");
    const canvas = page.locator(".orb-canvas");
    await expect(stage).toBeVisible();
    await expect(stage).toHaveAttribute("data-voice-state", "starting");
    await page.evaluate(() => window.__VOICE_AGENT_MOCK__?.emitState("idle"));
    await expect(stage).toHaveAttribute("data-voice-state", "idle");
    await expect(stage).toHaveAttribute("data-voice-level", "0.000");

    // Verify WebGL2 backing size is positive and <= 1050
    const dims = await canvas.evaluate((el) => {
      const c = el as HTMLCanvasElement;
      return { width: c.width, height: c.height };
    });
    expect(dims.width).toBeGreaterThan(0);
    expect(dims.width).toBeLessThanOrEqual(1050);
    expect(dims.height).toBe(dims.width);

    // Wait a couple of animation frames and verify non-black rendered orb pixels
    await page.evaluate(
      () =>
        new Promise<void>((resolve) => {
          requestAnimationFrame(() => requestAnimationFrame(() => resolve()));
        }),
    );
    const canvasPng = await canvas.screenshot();
    const decoded = decodePng(canvasPng);
    let nonBlackPixels = 0;
    const channels = decoded.colorType === 6 ? 4 : 3;
    for (let i = 0; i < decoded.pixels.length; i += channels) {
      if (
        decoded.pixels[i] > 15 ||
        decoded.pixels[i + 1] > 15 ||
        decoded.pixels[i + 2] > 15
      ) {
        nonBlackPixels++;
      }
    }
    expect(nonBlackPixels).toBeGreaterThan(1000);

    // voice://state and voice://level: mic ignored, speaker updates only in speaking
    await page.evaluate(() => {
      window.__VOICE_AGENT_MOCK__?.emitState("listening");
      window.__VOICE_AGENT_MOCK__?.emitLevel("mic", 0.9);
      window.__VOICE_AGENT_MOCK__?.emitLevel("speaker", 0.5);
    });
    await expect(stage).toHaveAttribute("data-voice-state", "listening");
    await expect(stage).toHaveAttribute("data-voice-level", "0.000");

    await page.evaluate(() => {
      window.__VOICE_AGENT_MOCK__?.emitState("thinking");
    });
    await expect(stage).toHaveAttribute("data-voice-state", "thinking");

    await page.evaluate(() => {
      window.__VOICE_AGENT_MOCK__?.emitState("speaking");
      window.__VOICE_AGENT_MOCK__?.emitLevel("speaker", 0.425);
      window.__VOICE_AGENT_MOCK__?.emitLevel("mic", 0.99);
    });
    await expect(stage).toHaveAttribute("data-voice-state", "speaking");
    await expect(stage).toHaveAttribute("data-voice-level", "0.425");

    // Leaving speaking resets data-voice-level to 0.000
    await page.evaluate(() => {
      window.__VOICE_AGENT_MOCK__?.emitState("listening");
    });
    await expect(stage).toHaveAttribute("data-voice-state", "listening");
    await expect(stage).toHaveAttribute("data-voice-level", "0.000");

    // Fullscreen hook toggling removes drag band without hiding cursor
    const shell = page.locator(".app-shell");
    await expect(shell).toHaveAttribute("data-fullscreen", "false");
    await page.evaluate(() => {
      window.__VOICE_AGENT_MOCK__?.setFullscreen(true);
    });
    await expect(shell).toHaveAttribute("data-fullscreen", "true");
    await expect(shell).toHaveClass(/fullscreen/);
    const dragDisplay = await page
      .locator(".drag-band")
      .evaluate((el) => getComputedStyle(el).display);
    expect(dragDisplay).toBe("none");
    const cursorStyle = await shell.evaluate(
      (el) => getComputedStyle(el).cursor,
    );
    expect(cursorStyle).not.toBe("none");

    // Escape calls stopConversation, returns to Setup with edits & Talk focus, and does NOT clear fullscreen
    await page.keyboard.press("Escape");
    await expect(talkBtn).toBeVisible();
    await expect(talkBtn).toBeFocused();
    await expect(ollamaInput).toHaveValue("qwen-custom-edit");
    await expect(shell).toHaveAttribute("data-fullscreen", "true");

    // Rejected stopConversation still returns to Setup with Talk focus and error alert
    await page.evaluate(() => {
      window.__VOICE_AGENT_MOCK__?.setStopError("stop failed cleanly");
    });
    await talkBtn.click();
    await expect(stage).toBeVisible();
    await page.keyboard.press("Escape");
    await expect(talkBtn).toBeVisible();
    await expect(talkBtn).toBeFocused();
    await expect(page.getByRole("alert")).toHaveText("stop failed cleanly");
    await expect(ollamaInput).toHaveValue("qwen-custom-edit");

    // voice://ended returns to Setup and shows non-null error in role="alert"
    await page.evaluate(() => {
      window.__VOICE_AGENT_MOCK__?.setStopError(null);
      window.__VOICE_AGENT_MOCK__?.setFullscreen(false);
    });
    await expect(shell).toHaveAttribute("data-fullscreen", "false");
    await talkBtn.click();
    await expect(stage).toBeVisible();
    await page.evaluate(() => {
      window.__VOICE_AGENT_MOCK__?.emitEnded("audio device disconnected");
    });
    await expect(talkBtn).toBeVisible();
    await expect(page.getByRole("alert")).toHaveText(
      "audio device disconnected",
    );
    await expect(ollamaInput).toHaveValue("qwen-custom-edit");

    const stopCount = await page.evaluate(
      () => window.__VOICE_AGENT_MOCK__?.getStopCount() ?? 0,
    );
    expect(stopCount).toBe(2);

    expect(errors.fontFailures).toEqual([]);
    expect(errors.pageErrors).toEqual([]);
    expect(errors.consoleErrors).toEqual([]);
  });

  const orbStates = [
    { name: "idle", state: "idle", rms: 0 },
    { name: "listen", state: "listening", rms: 0 },
    { name: "think", state: "thinking", rms: 0 },
    { name: "speak", state: "speaking", rms: 0.12 },
  ] as const;

  const driveOrbState = async (
    page: Page,
    step: (typeof orbStates)[number],
  ): Promise<void> => {
    await page.evaluate(
      ({ state, rms }) => {
        window.__VOICE_AGENT_MOCK__?.emitState(state);
        if (rms > 0) {
          window.__VOICE_AGENT_MOCK__?.emitLevel("speaker", rms);
        }
      },
      { state: step.state, rms: step.rms },
    );
    await expect(page.locator(".orb-stage")).toHaveAttribute(
      "data-voice-state",
      step.state,
    );
    await page.waitForTimeout(700);
  };

  test("r3 A soft-eddies orb renders in idle, listening, thinking and speaking", async ({
    page,
  }) => {
    const errors = attachErrorCollectors(page);
    await page.setViewportSize({ width: 668, height: 760 });
    await page.goto("/");
    const talkBtn = page.getByRole("button", { name: "Talk" });
    await expect(talkBtn).toBeEnabled();
    await talkBtn.click();
    const canvas = page.locator(".orb-canvas");
    await expect(canvas).toBeVisible();

    for (const step of orbStates) {
      await driveOrbState(page, step);
      const decoded = decodePng(await canvas.screenshot());
      const channels = decoded.colorType === 6 ? 4 : 3;
      let nonBlack = 0;
      for (let i = 0; i < decoded.pixels.length; i += channels) {
        if (
          decoded.pixels[i] > 15 ||
          decoded.pixels[i + 1] > 15 ||
          decoded.pixels[i + 2] > 15
        ) {
          nonBlack++;
        }
      }
      expect(nonBlack, `${step.name} non-black pixels`).toBeGreaterThan(1000);
    }

    await page.keyboard.press("Escape");
    await expect(talkBtn).toBeVisible();
    await expect(page.getByRole("alert")).toHaveCount(0);
    expect(errors.pageErrors).toEqual([]);
    expect(errors.consoleErrors).toEqual([]);
  });

  test("writes four r3-a 2x orb captures at 668x760", async ({ browser }) => {
    mkdirSync(TEST_RESULTS_DIR, { recursive: true });
    const context = await browser.newContext({
      viewport: { width: 668, height: 760 },
      deviceScaleFactor: 2,
    });
    const page = await context.newPage();
    const errors = attachErrorCollectors(page);
    await page.goto("/");
    await expect(page.getByRole("button", { name: "Talk" })).toBeEnabled();
    await page.getByRole("button", { name: "Talk" }).click();
    await expect(page.locator(".orb-canvas")).toBeVisible();
    for (const step of orbStates) {
      await driveOrbState(page, step);
      const dest = path.join(TEST_RESULTS_DIR, `r3-a-${step.name}.png`);
      await page.screenshot({ path: dest, fullPage: false });
      expect(readPngDimensions(readFileSync(dest))).toEqual({
        width: 1336,
        height: 1520,
      });
    }
    expect(errors.pageErrors).toEqual([]);
    expect(errors.consoleErrors).toEqual([]);
    await context.close();
  });

  const flameNames = ["Indigo", "Violet", "Jade", "Ember"] as const;

  const sumChannels = async (
    page: Page,
  ): Promise<{ r: number; g: number; b: number; nonBlack: number }> => {
    const decoded = decodePng(await page.locator(".orb-canvas").screenshot());
    const channels = decoded.colorType === 6 ? 4 : 3;
    let r = 0;
    let g = 0;
    let b = 0;
    let nonBlack = 0;
    for (let i = 0; i < decoded.pixels.length; i += channels) {
      r += decoded.pixels[i];
      g += decoded.pixels[i + 1];
      b += decoded.pixels[i + 2];
      if (
        decoded.pixels[i] > 15 ||
        decoded.pixels[i + 1] > 15 ||
        decoded.pixels[i + 2] > 15
      ) {
        nonBlack++;
      }
    }
    return { r, g, b, nonBlack };
  };

  test("Flame color row order, default and placement", async ({ page }) => {
    await page.goto("/");
    const group = page.getByRole("radiogroup", { name: "Flame color" });
    await expect(group).toBeVisible();
    await expect(group.getByRole("radio")).toHaveCount(4);
    const labels = await group.locator("label").allTextContents();
    expect(labels.map((l) => l.trim())).toEqual([...flameNames]);
    await expect(group.getByRole("radio", { name: "Indigo" })).toBeChecked();
    const placement = await page.evaluate(() => {
      const row = document
        .getElementById("flame-color-label")
        ?.closest(".field-row");
      const fieldset = row?.closest("fieldset");
      return {
        last: fieldset?.lastElementChild === row,
        beforeAdvanced:
          fieldset?.nextElementSibling?.querySelector("summary")?.textContent?.trim() ===
          "Advanced",
      };
    });
    expect(placement).toEqual({ last: true, beforeAdvanced: true });
    await group.getByRole("radio", { name: "Indigo" }).focus();
    await page.keyboard.press("ArrowRight");
    await expect(group.getByRole("radio", { name: "Violet" })).toBeChecked();
  });

  test("Jade journey keeps the colour after Escape and never reaches the engine", async ({
    page,
  }) => {
    await page.goto("/");
    const talkBtn = page.getByRole("button", { name: "Talk" });
    await expect(talkBtn).toBeEnabled();
    await page
      .getByRole("radiogroup", { name: "Flame color" })
      .getByText("Jade")
      .click();
    await talkBtn.click();
    await expect(page.locator(".orb-canvas")).toBeVisible();
    await page.waitForTimeout(700);
    expect((await sumChannels(page)).nonBlack).toBeGreaterThan(1000);
    await page.keyboard.press("Escape");
    await expect(talkBtn).toBeVisible();
    await expect(
      page.getByRole("radiogroup", { name: "Flame color" }).getByRole("radio", {
        name: "Jade",
      }),
    ).toBeChecked();
    const calls = await page.evaluate(
      () => window.__VOICE_AGENT_MOCK__?.getStartCalls() ?? [],
    );
    expect(calls).toHaveLength(1);
    expect(Object.keys(calls[0] as object)).not.toContain("flame_color");
  });

  test("each Flame color tints the orb", async ({ page }) => {
    await page.setViewportSize({ width: 668, height: 760 });
    await page.goto("/");
    const talkBtn = page.getByRole("button", { name: "Talk" });
    await expect(talkBtn).toBeEnabled();
    for (const name of flameNames) {
      await page
        .getByRole("radiogroup", { name: "Flame color" })
        .getByText(name)
        .click();
      await talkBtn.click();
      await expect(page.locator(".orb-canvas")).toBeVisible();
      await page.waitForTimeout(900);
      const { r, g, b } = await sumChannels(page);
      if (name === "Indigo") {
        expect(b, "indigo b>r").toBeGreaterThan(r);
      } else if (name === "Violet") {
        expect(r, "violet r>g").toBeGreaterThan(g);
        expect(b, "violet b>g").toBeGreaterThan(g);
      } else if (name === "Jade") {
        expect(g, "jade g>r").toBeGreaterThan(r);
      } else {
        expect(r, "ember r>b").toBeGreaterThan(b);
      }
      await page.keyboard.press("Escape");
      await expect(talkBtn).toBeVisible();
    }
  });

  test("writes five r4-blends 2x captures at 668x726", async ({ browser }) => {
    mkdirSync(TEST_RESULTS_DIR, { recursive: true });
    const context = await browser.newContext({
      viewport: { width: 668, height: 726 },
      deviceScaleFactor: 2,
    });
    const page = await context.newPage();
    const errors = attachErrorCollectors(page);
    await page.goto("/");
    const talkBtn = page.getByRole("button", { name: "Talk" });
    await expect(talkBtn).toBeEnabled();
    const expectSize = (file: string): void => {
      expect(readPngDimensions(readFileSync(file))).toEqual({
        width: 1336,
        height: 1452,
      });
    };
    const setup = path.join(TEST_RESULTS_DIR, "r4-blends-setup.png");
    await page.screenshot({ path: setup, fullPage: false });
    expectSize(setup);
    for (const name of flameNames) {
      await page
        .getByRole("radiogroup", { name: "Flame color" })
        .getByText(name)
        .click();
      await talkBtn.click();
      await expect(page.locator(".orb-canvas")).toBeVisible();
      await page.waitForTimeout(900);
      const dest = path.join(
        TEST_RESULTS_DIR,
        `r4-blends-${name.toLowerCase()}.png`,
      );
      await page.screenshot({ path: dest, fullPage: false });
      expectSize(dest);
      await page.keyboard.press("Escape");
      await expect(talkBtn).toBeVisible();
    }
    expect(errors.pageErrors).toEqual([]);
    expect(errors.consoleErrors).toEqual([]);
    await context.close();
  });

  test("writes five 2x PNG captures at reference pixel dimensions", async ({
    browser,
  }) => {
    mkdirSync(TEST_RESULTS_DIR, { recursive: true });

    const captureAt = async (
      filename: string,
      viewport: { width: number; height: number },
      expectedPixels: { width: number; height: number },
      prepare: (page: Page) => Promise<void>,
    ): Promise<void> => {
      const context = await browser.newContext({
        viewport,
        deviceScaleFactor: 2,
      });
      const page = await context.newPage();
      const errors = attachErrorCollectors(page);
      await page.goto("/");
      await expect(page.getByRole("button", { name: "Talk" })).toBeEnabled();
      await assertFontsLoaded(page);
      await prepare(page);
      const dest = path.join(TEST_RESULTS_DIR, filename);
      await page.screenshot({ path: dest, fullPage: false });
      const dims = readPngDimensions(readFileSync(dest));
      expect(dims).toEqual(expectedPixels);
      expect(errors.fontFailures).toEqual([]);
      expect(errors.pageErrors).toEqual([]);
      expect(errors.consoleErrors).toEqual([]);
      await context.close();
    };

    // 1. r2-setup.png (668x678 -> 1336x1356)
    await captureAt(
      "r2-setup.png",
      { width: 668, height: 678 },
      { width: 1336, height: 1356 },
      async () => {},
    );

    // 2. r2-expanded.png (668x868 -> 1336x1736, Advanced open, top)
    await captureAt(
      "r2-expanded.png",
      { width: 668, height: 868 },
      { width: 1336, height: 1736 },
      async (page) => {
        await page.locator("summary", { hasText: "Advanced" }).click();
        await page.locator(".setup-fields").evaluate((el) => {
          el.scrollTop = 0;
        });
      },
    );

    // 3. r2-advanced.png (668x868 -> 1336x1736, Advanced open, bottom)
    await captureAt(
      "r2-advanced.png",
      { width: 668, height: 868 },
      { width: 1336, height: 1736 },
      async (page) => {
        await page.locator("summary", { hasText: "Advanced" }).click();
        await page.locator(".setup-fields").evaluate((el) => {
          el.scrollTop = el.scrollHeight;
        });
      },
    );

    // 4. r2-conversation.png (668x678 -> 1336x1356, live orb)
    await captureAt(
      "r2-conversation.png",
      { width: 668, height: 678 },
      { width: 1336, height: 1356 },
      async (page) => {
        await page.getByRole("button", { name: "Talk" }).click();
        await expect(page.locator(".orb-canvas")).toBeVisible();
        await page.evaluate(
          () =>
            new Promise<void>((resolve) => {
              requestAnimationFrame(() =>
                requestAnimationFrame(() => requestAnimationFrame(() => resolve())),
              );
            }),
        );
      },
    );

    // 5. r2-fullscreen.png (1440x900 -> 2880x1800, fullscreen live orb)
    await captureAt(
      "r2-fullscreen.png",
      { width: 1440, height: 900 },
      { width: 2880, height: 1800 },
      async (page) => {
        await page.evaluate(() => {
          window.__VOICE_AGENT_MOCK__?.setFullscreen(true);
        });
        await page.getByRole("button", { name: "Talk" }).click();
        await expect(page.locator(".orb-canvas")).toBeVisible();
        await page.evaluate(
          () =>
            new Promise<void>((resolve) => {
              requestAnimationFrame(() =>
                requestAnimationFrame(() => requestAnimationFrame(() => resolve())),
              );
            }),
        );
      },
    );

    // Ensure the directory exists and all files were persisted
    writeFileSync(
      path.join(TEST_RESULTS_DIR, ".captures-ready"),
      "ok\n",
      "utf8",
    );
  });
});
