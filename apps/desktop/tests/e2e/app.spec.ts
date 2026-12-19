import AxeBuilder from "@axe-core/playwright";
import { expect, test } from "@playwright/test";

test.describe("desktop bridge smoke shell", () => {
  test("hydrates stock defaults, handles mock events/actions, initializes WebGL2, and passes axe", async ({
    page,
  }) => {
    const pageErrors: string[] = [];
    const consoleErrors: string[] = [];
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

    await page.goto("/");

    await expect(page.getByTestId("tts-model")).toHaveText(
      "mlx-community/Qwen3-TTS-12Hz-1.7B-CustomVoice-8bit",
    );
    await expect(page.getByTestId("ollama-model")).toHaveText(
      "qwen4:35b-a3b-dflash2-nvfp4",
    );
    await expect(page.getByTestId("ollama-url")).toHaveText(
      "http://127.0.0.1:11434",
    );
    await expect(page.getByTestId("think")).toHaveText("off");
    await expect(page.getByTestId("session-id")).toHaveText("voice-session");

    const defaultKeys = await page.evaluate(() => {
      const mock = window.__VOICE_AGENT_MOCK__;
      if (!mock) {
        throw new Error("Expected window.__VOICE_AGENT_MOCK__ in mock mode");
      }
      return Object.keys(mock.getDefaultSettings()).sort();
    });
    expect(defaultKeys).toEqual(
      [
        "context_file",
        "log_dir",
        "mcp_config",
        "mcp_servers",
        "no_log",
        "no_workspace",
        "num_ctx",
        "ollama_model",
        "ollama_url",
        "session_db",
        "session_id",
        "system_prompt",
        "think",
        "tts_instruct",
        "tts_model",
        "tts_voice",
        "vocab_path",
        "workspace",
      ].sort(),
    );

    // Event delivery
    await page.evaluate(() => {
      window.__VOICE_AGENT_MOCK__?.emitState("listening");
    });
    await expect(page.getByTestId("voice-state")).toHaveText("listening");

    await page.evaluate(() => {
      window.__VOICE_AGENT_MOCK__?.emitState("thinking");
    });
    await expect(page.getByTestId("voice-state")).toHaveText("thinking");

    await page.evaluate(() => {
      window.__VOICE_AGENT_MOCK__?.emitState("speaking");
      window.__VOICE_AGENT_MOCK__?.emitLevel("speaker", 0.42);
    });
    await expect(page.getByTestId("voice-state")).toHaveText("speaking");
    await expect(page.getByTestId("voice-level")).toHaveText("speaker:0.42");

    await page.evaluate(() => {
      window.__VOICE_AGENT_MOCK__?.emitEnded("test ended");
    });
    await expect(page.getByTestId("voice-ended")).toHaveText("test ended");

    await page.evaluate(() => {
      window.__VOICE_AGENT_MOCK__?.emitEnded(null);
      window.__VOICE_AGENT_MOCK__?.setFullscreen(true);
    });
    await expect(page.getByTestId("voice-ended")).toHaveText("ok");
    await expect(page.getByTestId("fullscreen")).toHaveText("true");

    await page.evaluate(() => {
      window.__VOICE_AGENT_MOCK__?.setFullscreen(false);
    });
    await expect(page.getByTestId("fullscreen")).toHaveText("false");

    // Deterministic pickPath defaults + override + cancel
    await page.getByTestId("btn-pick-dir").click();
    await expect(page.getByTestId("picked-path")).toHaveText("~/workspace");

    await page.getByTestId("btn-pick-json").click();
    await expect(page.getByTestId("picked-path")).toHaveText(
      "~/.config/voice-agent/config.json",
    );

    await page.getByTestId("btn-pick-db").click();
    await expect(page.getByTestId("picked-path")).toHaveText(
      "~/.local/share/voice-agent-poc/sessions/talos.db",
    );

    await page.getByTestId("btn-pick-file").click();
    await expect(page.getByTestId("picked-path")).toHaveText(
      "~/workspace/AGENTS.md",
    );

    await page.evaluate(() => {
      window.__VOICE_AGENT_MOCK__?.setNextPickPath("/custom/override.json");
    });
    await page.getByTestId("btn-pick-json").click();
    await expect(page.getByTestId("picked-path")).toHaveText(
      "/custom/override.json",
    );

    await page.evaluate(() => {
      window.__VOICE_AGENT_MOCK__?.setNextPickPath(null);
    });
    await page.getByTestId("btn-pick-dir").click();
    await expect(page.getByTestId("picked-path")).toHaveText("none");
    await expect(page.getByTestId("action-status")).toHaveText(
      "pick-cancelled",
    );

    // Start / Stop recording and error handling
    await page.getByTestId("btn-start").click();
    await expect(page.getByTestId("action-status")).toHaveText("started");
    await page.getByTestId("btn-stop").click();
    await expect(page.getByTestId("action-status")).toHaveText("stopped");

    const callStats = await page.evaluate(() => {
      const mock = window.__VOICE_AGENT_MOCK__;
      if (!mock) {
        throw new Error("Missing mock controller");
      }
      return {
        starts: mock.getStartCalls().length,
        stops: mock.getStopCount(),
        picks: mock.getPickPathCalls().length,
      };
    });
    expect(callStats).toEqual({ starts: 1, stops: 1, picks: 6 });

    await page.evaluate(() => {
      window.__VOICE_AGENT_MOCK__?.setStartError("simulated start failure");
    });
    await page.getByTestId("btn-start").click();
    await expect(page.getByTestId("action-error")).toHaveText(
      "simulated start failure",
    );

    await page.evaluate(() => {
      window.__VOICE_AGENT_MOCK__?.setStopError("simulated stop failure");
    });
    await page.getByTestId("btn-stop").click();
    await expect(page.getByTestId("action-error")).toHaveText(
      "simulated stop failure",
    );

    // Ensure bridge logs never leak secret-bearing settings values
    const joinedLogs = consoleMessages.join("\n");
    expect(joinedLogs).not.toContain("http://127.0.0.1:11434");
    expect(joinedLogs).not.toContain("system_prompt");
    expect(joinedLogs).not.toContain("mcp_servers");

    // WebGL2 under SwiftShader
    await expect(page.getByTestId("webgl2-status")).toHaveText("ready");
    const webglInfo = await page.evaluate(() => {
      const canvas = document.querySelector<HTMLCanvasElement>(
        '[data-testid="webgl2-probe"]',
      );
      if (!canvas) {
        return null;
      }
      const gl = canvas.getContext("webgl2");
      if (!gl) {
        return null;
      }
      return {
        isWebGL2: gl instanceof WebGL2RenderingContext,
        version: gl.getParameter(gl.VERSION) as string,
        renderer: gl.getParameter(gl.RENDERER) as string,
      };
    });
    expect(webglInfo?.isWebGL2).toBe(true);
    expect(webglInfo?.version.length ?? 0).toBeGreaterThan(0);
    expect(webglInfo?.renderer.length ?? 0).toBeGreaterThan(0);

    // Accessibility check
    const axeResults = await new AxeBuilder({ page }).analyze();
    expect(axeResults.violations).toEqual([]);

    expect(pageErrors).toEqual([]);
    expect(consoleErrors).toEqual([]);
  });
});
