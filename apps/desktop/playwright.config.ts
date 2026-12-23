import { execFileSync } from "node:child_process";
import { defineConfig, devices } from "@playwright/test";

function resolveE2ePort(): number {
  const existing = process.env.VOICE_AGENT_E2E_PORT;
  if (existing !== undefined && existing.length > 0) {
    const parsed = Number(existing);
    if (Number.isInteger(parsed) && parsed >= 1 && parsed <= 65535) {
      return parsed;
    }
    throw new Error(
      `Invalid VOICE_AGENT_E2E_PORT value: expected integer in 1..65535, got "${existing}"`,
    );
  }

  const raw = execFileSync(
    process.execPath,
    [
      "-e",
      [
        "const net = require('node:net');",
        "const server = net.createServer();",
        "server.listen(0, '127.0.0.1', () => {",
        "  const addr = server.address();",
        "  process.stdout.write(String(addr.port));",
        "  server.close();",
        "});",
      ].join(" "),
    ],
    { encoding: "utf8" },
  ).trim();

  const port = Number(raw);
  if (!Number.isInteger(port) || port < 1 || port > 65535) {
    throw new Error(`Failed to allocate ephemeral localhost port: got "${raw}"`);
  }
  process.env.VOICE_AGENT_E2E_PORT = String(port);
  return port;
}

const port = resolveE2ePort();
const baseURL = `http://127.0.0.1:${port}`;

export default defineConfig({
  testDir: "./tests/e2e",
  fullyParallel: true,
  forbidOnly: Boolean(process.env.CI),
  retries: 0,
  reporter: "list",
  use: {
    baseURL,
    trace: "on-first-retry",
  },
  webServer: {
    command: `pnpm exec vite --host 127.0.0.1 --port ${port} --strictPort`,
    url: baseURL,
    reuseExistingServer: false,
    timeout: 60_000,
  },
  projects: [
    {
      name: "webkit-captions",
      testMatch: "**/captions-webkit.spec.ts",
      use: { ...devices["Desktop Safari"] },
    },
    {
      name: "chromium",
      testIgnore: "**/captions-webkit.spec.ts",
      use: {
        ...devices["Desktop Chrome"],
        launchOptions: {
          args: [
            "--use-gl=angle",
            "--use-angle=swiftshader",
            "--enable-webgl",
            "--ignore-gpu-blocklist",
          ],
        },
      },
    },
  ],
});
