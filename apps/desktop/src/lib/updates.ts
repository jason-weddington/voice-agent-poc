import type { UpdaterAction, UpdaterSnapshot } from "./types";

const PRODUCT = "Voice Agent";

/** Last checked, as the Updates rows show it: Never, Just now or a relative time. */
export function lastChecked(seconds: number | null, now = Date.now()): string {
  if (seconds === null) {
    return "Never";
  }
  const minutes = Math.floor((now / 1000 - seconds) / 60);
  if (minutes < 1) {
    return "Just now";
  }
  const relative = new Intl.RelativeTimeFormat("en", { numeric: "always" });
  if (minutes < 60) {
    return relative.format(-minutes, "minute");
  }
  if (minutes < 1440) {
    return relative.format(-Math.floor(minutes / 60), "hour");
  }
  return relative.format(-Math.floor(minutes / 1440), "day");
}

function progress(downloaded: number, total: number | null): string {
  const mb = (bytes: number): string => (bytes / 1_000_000).toFixed(1);
  return total === null
    ? `${mb(downloaded)} MB`
    : `${mb(downloaded)} of ${mb(total)} MB`;
}

interface Action {
  label: string;
  primary: boolean;
  command: UpdaterAction | null;
  busy: boolean;
  disabled: boolean;
}

const actions = {
  check: { label: "Check for updates now", primary: false, command: "check", busy: false, disabled: false },
  unavailable: { label: "Check for updates now", primary: false, command: null, busy: false, disabled: true },
  checking: { label: "Checking…", primary: false, command: null, busy: true, disabled: true },
  download: { label: "Update now", primary: true, command: "download", busy: false, disabled: false },
  downloading: { label: "Downloading…", primary: false, command: null, busy: true, disabled: true },
  verifying: { label: "Verifying…", primary: false, command: null, busy: true, disabled: true },
  install: { label: "Restart and update", primary: true, command: "install", busy: false, disabled: false },
  installing: { label: "Restarting…", primary: false, command: null, busy: true, disabled: true },
} as const satisfies Record<string, Action>;

export interface UpdatePresentation {
  message: string;
  action: Action;
  /** One entry per release-note line; empty when the Release notes button is hidden. */
  notes: string[];
  /** Error and blocked messages use role=alert; everything else uses role=status. */
  error: boolean;
}

export function presentUpdate({ status, offer }: UpdaterSnapshot): UpdatePresentation {
  const release = offer ? `${PRODUCT} ${offer.version}` : PRODUCT;
  const ready = `${release} is ready to install.`;
  const show = (
    message: string,
    action: keyof typeof actions,
    notes = false,
    error = false,
  ): UpdatePresentation => ({
    message,
    action: actions[action],
    notes: notes
      ? (offer?.releaseNotes ?? "")
          .split(/\r?\n/)
          .map((line) => line.trim())
          .filter(Boolean)
      : [],
    error,
  });

  switch (status.status) {
    case "unconfigured":
      return show("Updates aren’t available for this build.", "unavailable");
    case "idle":
      return show("", "check");
    case "checking":
      return show("Checking for updates…", "checking");
    case "upToDate":
      return show(`${PRODUCT} is up to date.`, "check");
    case "available":
      return show(`${PRODUCT} ${status.version} (build ${status.build}) is available.`, "download", true);
    case "downloading":
      return show(`Downloading ${release}… ${progress(status.bytesDownloaded, status.bytesTotal)}`, "downloading", true);
    case "verifying":
      return show(`Verifying ${release}…`, "verifying", true);
    case "readyToRestart":
      return show(ready, "install", true);
    case "installing":
      return show(ready, "installing", true);
    case "blocked":
      return show("Can’t update during a conversation. Press Escape to end it, then try again.", "install", true, true);
    case "error":
      switch (status.kind) {
        case "check":
          return show(
            status.localNetworkHintEligible
              ? `Couldn’t reach the update server. Allow ${PRODUCT} in System Settings › Privacy & Security › Local Network.`
              : "Couldn’t check for updates. Try again.",
            "check",
            false,
            true,
          );
        case "download":
          return show("Couldn’t download the update. Try again.", "download", true, true);
        case "verify":
          return show("Couldn’t verify the update. Try again.", "download", true, true);
        case "swap":
          return show("Couldn’t install the update. Try again.", "install", true, true);
        case "relaunch":
          return show(
            `${PRODUCT} updated to ${offer?.version ?? "a new version"} but couldn’t reopen. Quit and reopen ${PRODUCT}, or reinstall it.`,
            "check",
            false,
            true,
          );
      }
  }
}
