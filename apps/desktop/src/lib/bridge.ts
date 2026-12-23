import { Channel, invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { open } from "@tauri-apps/plugin-dialog";
import { initMockBridge, type MockBridgeRuntime } from "./mock";
import type {
  LanguageName,
  PickPathOptions,
  RecognizerDownloadResult,
  TtsCheckpoint,
  Settings,
  UpdaterAction,
  UpdaterSnapshot,
  VoiceEndedPayload,
  VoiceLevelPayload,
  VoiceMcpUnavailablePayload,
  VoicePhrasePayload,
  VoiceWordPayload,
  VoiceStatePayload,
} from "./types";

type BridgeMode = "tauri" | "mock";

let resolvedMode: BridgeMode | null = null;
let mockRuntime: MockBridgeRuntime | null = null;

function getMode(): BridgeMode {
  if (resolvedMode !== null) {
    return resolvedMode;
  }
  const hasTauriInternals =
    typeof window !== "undefined" && window.__TAURI_INTERNALS__ !== undefined;
  resolvedMode = hasTauriInternals ? "tauri" : "mock";
  console.info("[voice-agent/bridge] mode initialized:", resolvedMode);
  return resolvedMode;
}

function getMockRuntime(): MockBridgeRuntime {
  if (mockRuntime === null) {
    mockRuntime = initMockBridge();
  }
  return mockRuntime;
}

function logBridgeError(
  operation: string,
  mode: BridgeMode,
  err: unknown,
): void {
  const errorName = err instanceof Error ? err.name : typeof err;
  console.warn("[voice-agent/bridge] command/event error", {
    operation,
    mode,
    errorName,
  });
}

export async function defaultSettings(): Promise<Settings> {
  const mode = getMode();
  try {
    if (mode === "tauri") {
      return await invoke<Settings>("default_settings");
    }
    return await getMockRuntime().defaultSettings();
  } catch (err) {
    logBridgeError("default_settings", mode, err);
    throw err;
  }
}

export async function loadSettings(): Promise<Settings> {
  const mode = getMode();
  try {
    if (mode === "tauri") {
      return await invoke<Settings>("load_settings");
    }
    return await getMockRuntime().loadSettings();
  } catch (err) {
    logBridgeError("load_settings", mode, err);
    throw err;
  }
}

export async function listTtsCheckpoints(): Promise<TtsCheckpoint[]> {
  const mode = getMode();
  try {
    if (mode === "tauri") {
      return await invoke<TtsCheckpoint[]>("list_tts_checkpoints");
    }
    return await getMockRuntime().listTtsCheckpoints();
  } catch (err) {
    logBridgeError("list_tts_checkpoints", mode, err);
    throw err;
  }
}

export async function listOllamaModels(url: string): Promise<string[]> {
  const mode = getMode();
  try {
    if (mode === "tauri") {
      return await invoke<string[]>("list_ollama_models", { url });
    }
    return await getMockRuntime().listOllamaModels(url);
  } catch (err) {
    logBridgeError("list_ollama_models", mode, err);
    throw err;
  }
}

/** Bytes still to download before the languages can be recognized, or null when installed. */
export async function recognizerDownloadSize(
  language: LanguageName,
  secondLanguage: LanguageName | null,
): Promise<number | null> {
  const mode = getMode();
  try {
    if (mode === "tauri") {
      return await invoke<number | null>("recognizer_download_size", {
        language,
        secondLanguage,
      });
    }
    return await getMockRuntime().recognizerDownloadSize(language, secondLanguage);
  } catch (err) {
    logBridgeError("recognizer_download_size", mode, err);
    throw err;
  }
}

/** Downloads the recognizer for the languages, reporting whole percentages. */
export async function downloadRecognizer(
  language: LanguageName,
  secondLanguage: LanguageName | null,
  onProgress: (percent: number) => void,
): Promise<RecognizerDownloadResult> {
  const mode = getMode();
  try {
    if (mode === "tauri") {
      const channel = new Channel<number>();
      channel.onmessage = onProgress;
      return await invoke<RecognizerDownloadResult>("download_recognizer", {
        language,
        secondLanguage,
        onProgress: channel,
      });
    }
    return await getMockRuntime().downloadRecognizer(
      language,
      secondLanguage,
      onProgress,
    );
  } catch (err) {
    logBridgeError("download_recognizer", mode, err);
    throw err;
  }
}

export async function cancelRecognizerDownload(): Promise<void> {
  const mode = getMode();
  try {
    if (mode === "tauri") {
      await invoke<void>("cancel_recognizer_download");
      return;
    }
    await getMockRuntime().cancelRecognizerDownload();
  } catch (err) {
    logBridgeError("cancel_recognizer_download", mode, err);
    throw err;
  }
}

export async function saveSettings(settings: Settings): Promise<void> {
  const mode = getMode();
  try {
    if (mode === "tauri") {
      await invoke<void>("save_settings", { settings });
      return;
    }
    await getMockRuntime().saveSettings(settings);
  } catch (err) {
    logBridgeError("save_settings", mode, err);
    throw err;
  }
}

export async function startConversation(settings: Settings): Promise<void> {
  const mode = getMode();
  try {
    if (mode === "tauri") {
      await invoke<void>("start_conversation", { settings });
      return;
    }
    await getMockRuntime().startConversation(settings);
  } catch (err) {
    logBridgeError("start_conversation", mode, err);
    throw err;
  }
}

export async function stopConversation(): Promise<void> {
  const mode = getMode();
  try {
    if (mode === "tauri") {
      await invoke<void>("stop_conversation");
      return;
    }
    await getMockRuntime().stopConversation();
  } catch (err) {
    logBridgeError("stop_conversation", mode, err);
    throw err;
  }
}

export async function pickPath(
  options: PickPathOptions,
): Promise<string | null> {
  const mode = getMode();
  try {
    if (mode === "tauri") {
      const selected = await open({
        directory: options.directory,
        multiple: false,
        ...(options.filters ? { filters: options.filters } : {}),
      });
      if (Array.isArray(selected)) {
        return selected[0] ?? null;
      }
      return selected;
    }
    return await getMockRuntime().pickPath(options);
  } catch (err) {
    logBridgeError("pick_path", mode, err);
    throw err;
  }
}

export async function onFullscreenChange(
  cb: (fullscreen: boolean) => void,
): Promise<() => void> {
  const mode = getMode();
  try {
    if (mode === "tauri") {
      const win = getCurrentWindow();
      let disposed = false;
      let lastValue: boolean | null = null;

      const emit = (fullscreen: boolean): void => {
        if (disposed || lastValue === fullscreen) {
          return;
        }
        lastValue = fullscreen;
        cb(fullscreen);
      };

      const check = async (): Promise<void> => {
        try {
          const fullscreen = await win.isFullscreen();
          emit(fullscreen);
        } catch (err) {
          logBridgeError("window.isFullscreen", mode, err);
        }
      };

      const unlisten = await win.onResized(() => {
        void check();
      });

      try {
        const initial = await win.isFullscreen();
        emit(initial);
      } catch (err) {
        unlisten();
        throw err;
      }

      return () => {
        disposed = true;
        unlisten();
      };
    }
    return await getMockRuntime().onFullscreenChange(cb);
  } catch (err) {
    logBridgeError("onFullscreenChange", mode, err);
    throw err;
  }
}

export async function onVoiceState(
  cb: (payload: VoiceStatePayload) => void,
): Promise<() => void> {
  const mode = getMode();
  try {
    if (mode === "tauri") {
      let disposed = false;
      const unlisten = await listen<VoiceStatePayload>(
        "voice://state",
        (event) => {
          if (!disposed) {
            cb(event.payload);
          }
        },
      );
      return () => {
        disposed = true;
        unlisten();
      };
    }
    return await getMockRuntime().onVoiceState(cb);
  } catch (err) {
    logBridgeError("voice://state", mode, err);
    throw err;
  }
}

export async function onVoiceMcpUnavailable(
  cb: (payload: VoiceMcpUnavailablePayload) => void,
): Promise<() => void> {
  const mode = getMode();
  try {
    if (mode === "tauri") {
      let disposed = false;
      const unlisten = await listen<VoiceMcpUnavailablePayload>(
        "voice://mcp-unavailable",
        (event) => {
          if (!disposed) {
            cb(event.payload);
          }
        },
      );
      return () => {
        disposed = true;
        unlisten();
      };
    }
    return await getMockRuntime().onVoiceMcpUnavailable(cb);
  } catch (err) {
    logBridgeError("voice://mcp-unavailable", mode, err);
    throw err;
  }
}

export async function alignerDownloadSize(): Promise<number | null> {
  return getMode() === "tauri"
    ? await invoke<number | null>("aligner_download_size")
    : await getMockRuntime().alignerDownloadSize();
}

export async function downloadAligner(
  bytes: number,
  onProgress: (percent: number) => void,
): Promise<RecognizerDownloadResult> {
  if (getMode() !== "tauri") return await getMockRuntime().downloadAligner(onProgress);
  const channel = new Channel<number>();
  channel.onmessage = onProgress;
  return await invoke<RecognizerDownloadResult>("download_aligner", { bytes, onProgress: channel });
}

export async function cancelAlignerDownload(): Promise<void> {
  if (getMode() === "tauri") await invoke<void>("cancel_aligner_download");
  else await getMockRuntime().cancelAlignerDownload();
}

export async function onVoiceWord(
  cb: (payload: VoiceWordPayload) => void,
): Promise<() => void> {
  const mode = getMode();
  try {
    if (mode === "tauri") {
      let disposed = false;
      const unlisten = await listen<VoiceWordPayload>(
        "voice://word",
        (event) => {
          if (!disposed) {
            cb(event.payload);
          }
        },
      );
      return () => {
        disposed = true;
        unlisten();
      };
    }
    return await getMockRuntime().onVoiceWord(cb);
  } catch (err) {
    logBridgeError("voice://word", mode, err);
    throw err;
  }
}

export async function onVoicePhrase(
  cb: (payload: VoicePhrasePayload) => void,
): Promise<() => void> {
  const mode = getMode();
  try {
    if (mode === "tauri") {
      let disposed = false;
      const unlisten = await listen<VoicePhrasePayload>(
        "voice://phrase",
        (event) => {
          if (!disposed) {
            cb(event.payload);
          }
        },
      );
      return () => {
        disposed = true;
        unlisten();
      };
    }
    return await getMockRuntime().onVoicePhrase(cb);
  } catch (err) {
    logBridgeError("voice://phrase", mode, err);
    throw err;
  }
}

export async function onVoiceLevel(
  cb: (payload: VoiceLevelPayload) => void,
): Promise<() => void> {
  const mode = getMode();
  try {
    if (mode === "tauri") {
      let disposed = false;
      const unlisten = await listen<VoiceLevelPayload>(
        "voice://level",
        (event) => {
          if (!disposed) {
            cb(event.payload);
          }
        },
      );
      return () => {
        disposed = true;
        unlisten();
      };
    }
    return await getMockRuntime().onVoiceLevel(cb);
  } catch (err) {
    logBridgeError("voice://level", mode, err);
    throw err;
  }
}

export async function onVoiceEnded(
  cb: (payload: VoiceEndedPayload) => void,
): Promise<() => void> {
  const mode = getMode();
  try {
    if (mode === "tauri") {
      let disposed = false;
      const unlisten = await listen<VoiceEndedPayload>(
        "voice://ended",
        (event) => {
          if (!disposed) {
            cb(event.payload);
          }
        },
      );
      return () => {
        disposed = true;
        unlisten();
      };
    }
    return await getMockRuntime().onVoiceEnded(cb);
  } catch (err) {
    logBridgeError("voice://ended", mode, err);
    throw err;
  }
}

/** The updater snapshot: status, retained offer and the daily-check switch. */
export async function updaterState(): Promise<UpdaterSnapshot> {
  const mode = getMode();
  try {
    if (mode === "tauri") {
      return await invoke<UpdaterSnapshot>("updater_state");
    }
    return await getMockRuntime().updaterState();
  } catch (err) {
    logBridgeError("updater_state", mode, err);
    throw err;
  }
}

/** Sends one explicit updater action (`check`, `download`, `install`). */
export async function updaterAct(
  action: UpdaterAction,
): Promise<UpdaterSnapshot> {
  const mode = getMode();
  try {
    if (mode === "tauri") {
      return await invoke<UpdaterSnapshot>("updater_act", { action });
    }
    return await getMockRuntime().updaterAct(action);
  } catch (err) {
    logBridgeError("updater_act", mode, err);
    throw err;
  }
}

export async function updaterSetAutoCheck(
  enabled: boolean,
): Promise<UpdaterSnapshot> {
  const mode = getMode();
  try {
    if (mode === "tauri") {
      return await invoke<UpdaterSnapshot>("updater_set_auto_check", {
        enabled,
      });
    }
    return await getMockRuntime().updaterSetAutoCheck(enabled);
  } catch (err) {
    logBridgeError("updater_set_auto_check", mode, err);
    throw err;
  }
}

export async function onUpdaterChanged(
  cb: (snapshot: UpdaterSnapshot) => void,
): Promise<() => void> {
  const mode = getMode();
  try {
    if (mode === "tauri") {
      let disposed = false;
      const unlisten = await listen<UpdaterSnapshot>(
        "updater-changed",
        (event) => {
          if (!disposed) {
            cb(event.payload);
          }
        },
      );
      return () => {
        disposed = true;
        unlisten();
      };
    }
    return await getMockRuntime().onUpdaterChanged(cb);
  } catch (err) {
    logBridgeError("updater-changed", mode, err);
    throw err;
  }
}

export async function hasAnthropicApiKey(): Promise<boolean> {
  return getMode() === "tauri"
    ? invoke<boolean>("has_anthropic_api_key")
    : getMockRuntime().hasAnthropicApiKey();
}

export async function pasteAnthropicApiKey(): Promise<import("./types").PasteApiKeyResult> {
  return getMode() === "tauri"
    ? invoke<import("./types").PasteApiKeyResult>("paste_anthropic_api_key")
    : getMockRuntime().pasteAnthropicApiKey();
}

export async function removeAnthropicApiKey(): Promise<void> {
  return getMode() === "tauri"
    ? invoke<void>("remove_anthropic_api_key")
    : getMockRuntime().removeAnthropicApiKey();
}
