import { mkdirSync, readFileSync } from "node:fs";
import path from "node:path";
import AxeBuilder from "@axe-core/playwright";
import { expect, test, type Page } from "@playwright/test";
import type { UpdaterSnapshot, UpdateStatus } from "../../src/lib/types";

const TEST_RESULTS_DIR = path.resolve(process.cwd(), "test-results");
const NOW = 1_776_000_000;
const DAY = 86_400;
const CHECK = "Check for updates now";
const DOWNLOAD = "Update now";
const INSTALL = "Restart and update";
const DAILY = "Check for updates automatically every day";
const BLOCKED_COPY =
  "Can’t update during a conversation. Press Escape to end it, then try again.";
const OFFER = {
  version: "0.1.1",
  build: "13",
  releaseNotes: [
    "Choose Indigo, Violet, Jade or Ember for the flame.",
    "See softer wisps and occasional flares as the agent speaks.",
  ].join("\n"),
};
const CONFIG = { installedVersion: "0.1.0", installedBuild: "12" };

async function startUpdates(
  page: Page,
  size = { width: 668, height: 760 },
): Promise<void> {
  await page.clock.setFixedTime(NOW * 1000);
  await page.setViewportSize(size);
  await page.goto("/");
  await expect(page.getByRole("button", { name: "Talk" })).toBeEnabled();
  await page.locator("summary", { hasText: "Advanced" }).click();
  await expect(page.locator("#updates")).toBeVisible();
  await scrollToUpdates(page);
}

async function scrollToUpdates(page: Page): Promise<void> {
  await page.locator(".setup-fields").evaluate((el) => {
    el.scrollTop = el.scrollHeight;
  });
}

type Seed = Parameters<
  NonNullable<Window["__VOICE_AGENT_MOCK__"]>["seedUpdater"]
>[0];

async function seed(page: Page, options: Seed): Promise<void> {
  await page.evaluate((o) => window.__VOICE_AGENT_MOCK__!.seedUpdater(o), options);
  await page.evaluate(() =>
    window.__VOICE_AGENT_MOCK__!.setUpdaterSnapshot(
      window.__VOICE_AGENT_MOCK__!.getUpdaterSnapshot(),
    ),
  );
}

const act = (page: Page) => page.locator("#update-act");
const notesButton = (page: Page) => page.locator("#update-notes");
const message = (page: Page) => page.locator(".update-message");
const row = (page: Page, name: string) =>
  page.locator(`#updates dt:text-is("${name}") + dd`);

function configured(
  status: Record<string, unknown>,
  lastSuccessfulCheck: number | null,
  withOffer: boolean,
): UpdaterSnapshot {
  return {
    status: { status: "idle", config: CONFIG, lastSuccessfulCheck, ...status } as UpdateStatus,
    offer: withOffer ? OFFER : null,
    autoCheck: false,
  };
}

interface StateCase {
  name: string;
  snapshot: UpdaterSnapshot;
  message: string;
  label: string;
  lastChecked: string;
  alert?: true;
  primary?: true;
  notes?: true;
  open?: true;
}

const recent = NOW;
const earlier = NOW - 2 * DAY;
const ready = "Voice Agent 0.1.1 is ready to install.";
const offered = "Voice Agent 0.1.1 (build 13) is available.";
const failure = (kind: string) => ({ status: "error", kind, localNetworkHintEligible: false });

const STATES: StateCase[] = [
  { name: "idle", snapshot: configured({ status: "idle" }, null, false), message: "", label: CHECK, lastChecked: "Never" },
  { name: "checking", snapshot: configured({ status: "checking" }, earlier, false), message: "Checking for updates…", label: "Checking…", lastChecked: "2 days ago" },
  { name: "current", snapshot: configured({ status: "upToDate" }, recent, false), message: "Voice Agent is up to date.", label: CHECK, lastChecked: "Just now" },
  { name: "available", snapshot: configured({ status: "available", ...OFFER }, recent, true), message: offered, label: DOWNLOAD, lastChecked: "Just now", primary: true, notes: true },
  { name: "notes", snapshot: configured({ status: "available", ...OFFER }, recent, true), message: offered, label: DOWNLOAD, lastChecked: "Just now", primary: true, notes: true, open: true },
  { name: "downloading", snapshot: configured({ status: "downloading", bytesDownloaded: 18_400_000, bytesTotal: 43_000_000 }, recent, true), message: "Downloading Voice Agent 0.1.1… 18.4 of 43.0 MB", label: "Downloading…", lastChecked: "Just now", notes: true },
  { name: "unknown", snapshot: configured({ status: "downloading", bytesDownloaded: 18_400_000, bytesTotal: null }, recent, true), message: "Downloading Voice Agent 0.1.1… 18.4 MB", label: "Downloading…", lastChecked: "Just now", notes: true },
  { name: "verifying", snapshot: configured({ status: "verifying" }, recent, true), message: "Verifying Voice Agent 0.1.1…", label: "Verifying…", lastChecked: "Just now", notes: true },
  { name: "ready", snapshot: configured({ status: "readyToRestart" }, recent, true), message: ready, label: INSTALL, lastChecked: "Just now", primary: true, notes: true },
  { name: "restarting", snapshot: configured({ status: "installing" }, recent, true), message: ready, label: "Restarting…", lastChecked: "Just now", notes: true },
  { name: "blocked", snapshot: configured({ status: "blocked" }, recent, true), message: BLOCKED_COPY, label: INSTALL, lastChecked: "Just now", alert: true, primary: true, notes: true },
  { name: "checkError", snapshot: configured(failure("check"), earlier, false), message: "Couldn’t check for updates. Try again.", label: CHECK, lastChecked: "2 days ago", alert: true },
  { name: "network", snapshot: configured({ status: "error", kind: "check", localNetworkHintEligible: true }, earlier, false), message: "Couldn’t reach the update server. Allow Voice Agent in System Settings › Privacy & Security › Local Network.", label: CHECK, lastChecked: "2 days ago", alert: true },
  { name: "downloadError", snapshot: configured(failure("download"), recent, true), message: "Couldn’t download the update. Try again.", label: DOWNLOAD, lastChecked: "Just now", alert: true, primary: true, notes: true },
  { name: "verifyError", snapshot: configured(failure("verify"), recent, true), message: "Couldn’t verify the update. Try again.", label: DOWNLOAD, lastChecked: "Just now", alert: true, primary: true, notes: true },
  { name: "installError", snapshot: configured(failure("swap"), recent, true), message: "Couldn’t install the update. Try again.", label: INSTALL, lastChecked: "Just now", alert: true, primary: true, notes: true },
  { name: "reopen", snapshot: configured(failure("relaunch"), recent, true), message: "Voice Agent updated to 0.1.1 but couldn’t reopen. Quit and reopen Voice Agent, or reinstall it.", label: CHECK, lastChecked: "Just now", alert: true },
  { name: "public", snapshot: { status: { status: "unconfigured", installedVersion: "0.1.0" }, offer: null, autoCheck: false }, message: "Updates aren’t available for this build.", label: CHECK, lastChecked: "Never" },
];

async function showState(page: Page, state: StateCase): Promise<void> {
  if ((await page.locator("#update-sheet").count()) > 0) {
    await page.keyboard.press("Escape");
  }
  await page.evaluate(
    (snapshot) => window.__VOICE_AGENT_MOCK__!.setUpdaterSnapshot(snapshot),
    state.snapshot,
  );
  await expect(message(page)).toHaveText(state.message);
  if (state.open) {
    await notesButton(page).click();
    await expect(page.locator("#update-sheet")).toBeVisible();
  } else {
    await expect(page.locator("#update-sheet")).toHaveCount(0);
  }
  // Let layout settle, then pin the scroll to the bottom so every capture is framed alike.
  await page.evaluate(() => new Promise((resolve) => requestAnimationFrame(() => resolve(null))));
  await scrollToUpdates(page);
  await expect(act(page)).toBeInViewport();
}

test.describe("desktop Updates section (r1)", () => {
  test("unconfigured build shows no updates and records no action", async ({ page }) => {
    await startUpdates(page);
    await seed(page, { configured: false, installedVersion: "0.1.0" });
    await expect(row(page, "Installed")).toHaveText("0.1.0");
    await expect(row(page, "Channel")).toHaveText("None");
    await expect(message(page)).toHaveText("Updates aren’t available for this build.");
    await expect(message(page)).toHaveAttribute("role", "status");
    await expect(page.getByRole("switch", { name: DAILY })).toBeDisabled();
    await expect(page.getByRole("switch", { name: DAILY })).not.toBeChecked();
    await expect(act(page)).toHaveText(CHECK);
    await expect(act(page)).toBeDisabled();
    await expect(notesButton(page)).toBeHidden();
    expect(await page.evaluate(() => window.__VOICE_AGENT_MOCK__!.getUpdaterActCalls())).toEqual([]);
  });

  test("a configured idle build reads Stable with its version and build", async ({ page }) => {
    await startUpdates(page);
    await expect(row(page, "Installed")).toHaveText("0.1.0 (build 12)");
    await expect(row(page, "Channel")).toHaveText("Stable");
    await expect(row(page, "Last checked")).toHaveText("Never");
    await expect(page.getByRole("switch", { name: DAILY })).not.toBeChecked();
    await expect(page.getByRole("switch", { name: DAILY })).toBeEnabled();
  });

  test("Check for updates now reports Checking… and then up to date", async ({ page }) => {
    await startUpdates(page);
    await page.evaluate(() => {
      const mock = window.__VOICE_AGENT_MOCK__!;
      mock.setUpdaterCheckOutcome({ kind: "upToDate" });
      mock.holdUpdater(true);
    });
    await act(page).click();
    await expect(act(page)).toHaveText("Checking…");
    await expect(act(page)).toBeDisabled();
    await expect(message(page)).toHaveText("Checking for updates…");
    await page.evaluate(() => window.__VOICE_AGENT_MOCK__!.advanceUpdater());
    await expect(message(page)).toHaveText("Voice Agent is up to date.");
    await expect(message(page)).toHaveAttribute("role", "status");
    await expect(row(page, "Last checked")).toHaveText("Just now");
    await expect(act(page)).toHaveText(CHECK);
    expect(await page.evaluate(() => window.__VOICE_AGENT_MOCK__!.getUpdaterActCalls())).toEqual(["check"]);
  });

  test("an available update downloads, verifies and restarts with Talk disabled", async ({ page }) => {
    await startUpdates(page);
    await page.evaluate(() => window.__VOICE_AGENT_MOCK__!.holdUpdater(true));
    await act(page).click();
    await page.evaluate(() => window.__VOICE_AGENT_MOCK__!.advanceUpdater());
    await expect(message(page)).toHaveText(offered);
    await expect(act(page)).toHaveText(DOWNLOAD);
    await expect(act(page)).toHaveClass(/primary/);

    // Release notes expand and collapse.
    await expect(notesButton(page)).toBeVisible();
    await notesButton(page).click();
    await expect(notesButton(page)).toHaveAttribute("aria-expanded", "true");
    await expect(page.locator("#update-sheet")).toContainText("Choose Indigo, Violet, Jade or Ember for the flame.");
    await expect(page.locator("#update-sheet li")).toHaveCount(2);
    await notesButton(page).click();
    await expect(page.locator("#update-sheet")).toHaveCount(0);
    await expect(notesButton(page)).toHaveAttribute("aria-expanded", "false");

    await act(page).click();
    await expect(act(page)).toHaveText("Downloading…");
    await expect(message(page)).toHaveText("Downloading Voice Agent 0.1.1… 0.0 of 43.0 MB");
    await page.evaluate(() => window.__VOICE_AGENT_MOCK__!.emitUpdaterProgress(18_400_000, 43_000_000));
    await expect(message(page)).toHaveText("Downloading Voice Agent 0.1.1… 18.4 of 43.0 MB");
    await page.evaluate(() => window.__VOICE_AGENT_MOCK__!.advanceUpdater());
    await expect(act(page)).toHaveText("Verifying…");
    await expect(message(page)).toHaveText("Verifying Voice Agent 0.1.1…");
    await page.evaluate(() => window.__VOICE_AGENT_MOCK__!.advanceUpdater());
    await expect(act(page)).toHaveText(INSTALL);
    await expect(message(page)).toHaveText(ready);

    await expect(page.getByRole("button", { name: "Talk" })).toBeEnabled();
    await act(page).click();
    await expect(act(page)).toHaveText("Restarting…");
    await expect(act(page)).toBeDisabled();
    await expect(page.getByRole("button", { name: "Talk" })).toBeDisabled();
    expect(await page.evaluate(() => window.__VOICE_AGENT_MOCK__!.getUpdaterActCalls())).toEqual(["check", "download", "install"]);
  });

  test("a download of unknown size shows megabytes only", async ({ page }) => {
    await startUpdates(page);
    await page.evaluate(() => {
      window.__VOICE_AGENT_MOCK__!.holdUpdater(true);
    });
    await act(page).click();
    await page.evaluate(() => window.__VOICE_AGENT_MOCK__!.advanceUpdater());
    await act(page).click();
    await page.evaluate(() => window.__VOICE_AGENT_MOCK__!.emitUpdaterProgress(18_400_000, null));
    await expect(message(page)).toHaveText("Downloading Voice Agent 0.1.1… 18.4 MB");
  });

  test("a failed check shows the alert, keeps Last checked and never says up to date", async ({ page }) => {
    await startUpdates(page);
    await seed(page, { configured: true, lastSuccessfulCheck: NOW - 2 * DAY });
    await expect(row(page, "Last checked")).toHaveText("2 days ago");
    await page.evaluate(() => {
      const mock = window.__VOICE_AGENT_MOCK__!;
      mock.setUpdaterCheckOutcome({ kind: "error", localNetworkHintEligible: false });
    });
    await act(page).click();
    await expect(message(page)).toHaveText("Couldn’t check for updates. Try again.");
    await expect(message(page)).toHaveAttribute("role", "alert");
    await expect(page.locator("#updates")).not.toContainText("up to date");
    await expect(row(page, "Last checked")).toHaveText("2 days ago");

    await page.evaluate(() =>
      window.__VOICE_AGENT_MOCK__!.setUpdaterCheckOutcome({ kind: "error", localNetworkHintEligible: true }),
    );
    await act(page).click();
    await expect(message(page)).toHaveText(
      "Couldn’t reach the update server. Allow Voice Agent in System Settings › Privacy & Security › Local Network.",
    );
    await expect(message(page)).toHaveAttribute("role", "alert");
    await expect(row(page, "Last checked")).toHaveText("2 days ago");
  });

  test("a live conversation blocks the restart until it ends", async ({ page }) => {
    await startUpdates(page);
    await page.evaluate(() => {
      const mock = window.__VOICE_AGENT_MOCK__!;
      mock.setUpdaterSnapshot({
        status: { status: "readyToRestart", config: { installedVersion: "0.1.0", installedBuild: "12" }, lastSuccessfulCheck: 1_776_000_000 },
        offer: { version: "0.1.1", build: "13", releaseNotes: null },
        autoCheck: false,
      });
      mock.setUpdaterLiveConversation(true);
    });
    await act(page).click();
    await expect(message(page)).toHaveText(BLOCKED_COPY);
    await expect(message(page)).toHaveAttribute("role", "alert");
    await expect(act(page)).toHaveText(INSTALL);
    await expect(act(page)).toBeEnabled();
    await expect(page.getByRole("button", { name: "Talk" })).toBeEnabled();

    await page.evaluate(() => window.__VOICE_AGENT_MOCK__!.setUpdaterLiveConversation(false));
    await act(page).click();
    await expect(act(page)).toHaveText("Restarting…");
    await expect(page.getByRole("button", { name: "Talk" })).toBeDisabled();
  });

  test("the daily switch follows the snapshot and calls updater_set_auto_check", async ({ page }) => {
    await startUpdates(page);
    const daily = page.getByRole("switch", { name: DAILY });
    await expect(daily).not.toBeChecked();
    await daily.click();
    await expect(daily).toBeChecked();
    expect(await page.evaluate(() => window.__VOICE_AGENT_MOCK__!.getUpdaterAutoCheckCalls())).toEqual([true]);
    await daily.click();
    await expect(daily).not.toBeChecked();
    expect(await page.evaluate(() => window.__VOICE_AGENT_MOCK__!.getUpdaterAutoCheckCalls())).toEqual([true, false]);
    // An emitted snapshot with autoCheck on turns the switch on.
    await page.evaluate(() => {
      const mock = window.__VOICE_AGENT_MOCK__!;
      mock.setUpdaterSnapshot({ ...mock.getUpdaterSnapshot(), autoCheck: true });
    });
    await expect(daily).toBeChecked();
  });

  test("the notes sheet closes on Escape and on an outside click", async ({ page }) => {
    await startUpdates(page);
    await showState(page, STATES.find((s) => s.name === "available")!);
    await notesButton(page).click();
    await expect(page.locator("#update-sheet")).toBeVisible();
    await page.keyboard.press("Escape");
    await expect(page.locator("#update-sheet")).toHaveCount(0);
    await expect(notesButton(page)).toBeFocused();
    await notesButton(page).click();
    await expect(page.locator("#update-sheet")).toBeVisible();
    await page.locator("#updates h2").click();
    await expect(page.locator("#update-sheet")).toHaveCount(0);
  });

  test("the Release notes button keeps its slot when there are no notes", async ({ page }) => {
    await startUpdates(page);
    // Read both rectangles in one call so a scroll cannot land between them.
    const offset = async () =>
      page.evaluate(() => {
        const notes = document.querySelector("#update-notes")!.getBoundingClientRect();
        const action = document.querySelector("#update-act")!.getBoundingClientRect();
        return { dx: notes.x - action.x, dy: notes.y - action.y, width: notes.width, height: notes.height };
      });
    const before = await offset();
    await expect(notesButton(page)).toHaveCSS("visibility", "hidden");
    await showState(page, STATES.find((s) => s.name === "available")!);
    await expect(notesButton(page)).toHaveCSS("visibility", "visible");
    expect(await offset()).toEqual(before);
  });

  test("renders all 18 states with the documented copy, roles and actions", async ({ page }) => {
    await startUpdates(page);
    for (const state of STATES) {
      await showState(page, state);
      await expect(message(page), state.name).toHaveAttribute("role", state.alert ? "alert" : "status");
      await expect(act(page), state.name).toHaveText(state.label);
      await expect(row(page, "Last checked"), state.name).toHaveText(state.lastChecked);
      await expect(act(page), state.name).toHaveClass(state.primary ? /primary/ : /^(?!.*primary)/);
      await expect(notesButton(page), state.name).toHaveCSS("visibility", state.notes ? "visible" : "hidden");
    }
  });

  test("the Updates fieldset and action button do not shift across the 18 states", async ({ page }) => {
    for (const size of [{ width: 668, height: 760 }, { width: 500, height: 760 }]) {
      await startUpdates(page, size);
      // Measure the button relative to the fieldset so scroll timing cannot matter.
      const measure = async () =>
        page.locator("#updates").evaluate((el) => {
          const box = el.getBoundingClientRect();
          const button = el.querySelector("#update-act")!.getBoundingClientRect();
          return {
            fieldset: box.height,
            action: { x: button.x - box.x, y: button.y - box.y, width: button.width, height: button.height },
          };
        });
      await showState(page, STATES[0]);
      const baseline = await measure();
      expect(baseline.action).not.toBeNull();
      for (const state of STATES) {
        await showState(page, state);
        const next = await measure();
        expect(next.fieldset, `${state.name} height at ${size.width}`).toBe(baseline.fieldset);
        expect(next.action, `${state.name} button at ${size.width}`).toEqual(baseline.action);
      }
    }
  });

  test("axe finds no violations for unconfigured, notes open and check error", async ({ page }) => {
    await startUpdates(page);
    for (const name of ["public", "notes", "checkError"]) {
      await showState(page, STATES.find((s) => s.name === name)!);
      const results = await new AxeBuilder({ page }).analyze();
      expect(results.violations, name).toEqual([]);
    }
  });

  test("writes the 18 r1-updates captures at 2x and the reference size", async ({ browser }) => {
    mkdirSync(TEST_RESULTS_DIR, { recursive: true });
    const context = await browser.newContext({
      viewport: { width: 668, height: 760 },
      deviceScaleFactor: 2,
    });
    const page = await context.newPage();
    await startUpdates(page);
    expect(STATES).toHaveLength(18);
    for (const state of STATES) {
      await showState(page, state);
      await page.mouse.move(0, 0);
      await page.evaluate(() => (document.activeElement as HTMLElement | null)?.blur());
      const dest = path.join(TEST_RESULTS_DIR, `r1-updates-${state.name}.png`);
      await page.screenshot({ path: dest, fullPage: false });
      const png = readFileSync(dest);
      expect({ width: png.readUInt32BE(16), height: png.readUInt32BE(20) }).toEqual({ width: 1336, height: 1520 });
    }
    await context.close();
  });
});
