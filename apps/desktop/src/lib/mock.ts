import type {
  PickPathOptions,
  Settings,
  VoiceAgentMockController,
  VoiceEndedPayload,
  VoiceLevelPayload,
  VoiceState,
  VoiceStatePayload,
} from "./types";

const STOCK_DEFAULT_SETTINGS: Readonly<Settings> = Object.freeze({
  tts_model: "mlx-community/Qwen3-TTS-12Hz-1.7B-CustomVoice-8bit",
  tts_voice: null,
  tts_instruct: null,
  ollama_model: "qwen4:35b-a3b-dflash2-nvfp4",
  think: "off",
  workspace: null,
  no_workspace: false,
  context_file: null,
  system_prompt: null,
  num_ctx: null,
  ollama_url: "http://127.0.0.1:11434",
  vocab_path: null,
  mcp_config: null,
  mcp_servers: [],
  no_log: false,
  log_dir: "~/.local/share/voice-agent-poc/sessions",
  session_db: null,
  session_id: "voice-session",
});

function cloneSettings(settings: Settings): Settings {
  return {
    ...settings,
    mcp_servers: settings.mcp_servers.map((server) => ({ ...server })),
  };
}

function clonePickPathOptions(options: PickPathOptions): PickPathOptions {
  if (!options.filters) {
    return { directory: options.directory };
  }
  return {
    directory: options.directory,
    filters: options.filters.map((filter) => ({
      name: filter.name,
      extensions: [...filter.extensions],
    })),
  };
}

function defaultPickPathForOptions(options: PickPathOptions): string {
  if (options.directory) {
    return "~/workspace";
  }
  const extensions = new Set(
    (options.filters ?? []).flatMap((filter) =>
      filter.extensions.map((ext) => ext.toLowerCase()),
    ),
  );
  if (extensions.has("json")) {
    return "~/.config/voice-agent/config.json";
  }
  if (
    extensions.has("db") ||
    extensions.has("sqlite") ||
    extensions.has("sqlite3")
  ) {
    return "~/.local/share/voice-agent-poc/sessions/talos.db";
  }
  return "~/workspace/AGENTS.md";
}

export interface MockBridgeRuntime {
  defaultSettings(): Promise<Settings>;
  startConversation(settings: Settings): Promise<void>;
  stopConversation(): Promise<void>;
  pickPath(options: PickPathOptions): Promise<string | null>;
  onFullscreenChange(cb: (fullscreen: boolean) => void): Promise<() => void>;
  onVoiceState(cb: (payload: VoiceStatePayload) => void): Promise<() => void>;
  onVoiceLevel(cb: (payload: VoiceLevelPayload) => void): Promise<() => void>;
  onVoiceEnded(cb: (payload: VoiceEndedPayload) => void): Promise<() => void>;
}

let cachedRuntime: MockBridgeRuntime | null = null;

/**
 * Lazily initializes the browser/Playwright mock bridge and attaches
 * `window.__VOICE_AGENT_MOCK__`. Must only be called from `bridge.ts`
 * when `window.__TAURI_INTERNALS__` is absent.
 */
export function initMockBridge(): MockBridgeRuntime {
  if (cachedRuntime) {
    return cachedRuntime;
  }

  let startCalls: Settings[] = [];
  let stopCount = 0;
  let pickPathCalls: PickPathOptions[] = [];
  let nextPickPathOverride: { value: string | null } | null = null;
  let startError: string | null = null;
  let stopError: string | null = null;
  let fullscreen = false;

  const stateListeners = new Set<(payload: VoiceStatePayload) => void>();
  const levelListeners = new Set<(payload: VoiceLevelPayload) => void>();
  const endedListeners = new Set<(payload: VoiceEndedPayload) => void>();
  const fullscreenListeners = new Set<(value: boolean) => void>();

  const controller: VoiceAgentMockController = {
    getDefaultSettings(): Settings {
      return cloneSettings(STOCK_DEFAULT_SETTINGS);
    },
    getStartCalls(): Settings[] {
      return startCalls.map(cloneSettings);
    },
    getStopCount(): number {
      return stopCount;
    },
    getPickPathCalls(): PickPathOptions[] {
      return pickPathCalls.map(clonePickPathOptions);
    },
    setNextPickPath(result: string | null): void {
      nextPickPathOverride = { value: result };
    },
    setStartError(message: string | null): void {
      startError = message;
    },
    setStopError(message: string | null): void {
      stopError = message;
    },
    emitState(state: VoiceState): void {
      const payload: VoiceStatePayload = { state };
      for (const listener of [...stateListeners]) {
        listener(payload);
      }
    },
    emitLevel(source: "mic" | "speaker", rms: number): void {
      const payload: VoiceLevelPayload = { source, rms };
      for (const listener of [...levelListeners]) {
        listener(payload);
      }
    },
    emitEnded(error: string | null = null): void {
      const payload: VoiceEndedPayload = { error };
      for (const listener of [...endedListeners]) {
        listener(payload);
      }
    },
    setFullscreen(next: boolean): void {
      fullscreen = next;
      for (const listener of [...fullscreenListeners]) {
        listener(next);
      }
    },
    isFullscreen(): boolean {
      return fullscreen;
    },
    reset(): void {
      startCalls = [];
      stopCount = 0;
      pickPathCalls = [];
      nextPickPathOverride = null;
      startError = null;
      stopError = null;
      const wasFullscreen = fullscreen;
      fullscreen = false;
      if (wasFullscreen) {
        for (const listener of [...fullscreenListeners]) {
          listener(false);
        }
      }
    },
  };

  if (typeof window !== "undefined") {
    window.__VOICE_AGENT_MOCK__ = controller;
  }

  cachedRuntime = {
    async defaultSettings(): Promise<Settings> {
      return cloneSettings(STOCK_DEFAULT_SETTINGS);
    },
    async startConversation(settings: Settings): Promise<void> {
      startCalls.push(cloneSettings(settings));
      if (startError !== null) {
        throw new Error(startError);
      }
    },
    async stopConversation(): Promise<void> {
      stopCount += 1;
      if (stopError !== null) {
        throw new Error(stopError);
      }
    },
    async pickPath(options: PickPathOptions): Promise<string | null> {
      pickPathCalls.push(clonePickPathOptions(options));
      if (nextPickPathOverride !== null) {
        const value = nextPickPathOverride.value;
        nextPickPathOverride = null;
        return value;
      }
      return defaultPickPathForOptions(options);
    },
    async onFullscreenChange(
      cb: (fullscreen: boolean) => void,
    ): Promise<() => void> {
      let disposed = false;
      let lastValue: boolean | null = null;
      const emit = (value: boolean): void => {
        if (disposed || lastValue === value) {
          return;
        }
        lastValue = value;
        cb(value);
      };
      fullscreenListeners.add(emit);
      emit(fullscreen);
      return () => {
        disposed = true;
        fullscreenListeners.delete(emit);
      };
    },
    async onVoiceState(
      cb: (payload: VoiceStatePayload) => void,
    ): Promise<() => void> {
      let disposed = false;
      const listener = (payload: VoiceStatePayload): void => {
        if (!disposed) {
          cb(payload);
        }
      };
      stateListeners.add(listener);
      return () => {
        disposed = true;
        stateListeners.delete(listener);
      };
    },
    async onVoiceLevel(
      cb: (payload: VoiceLevelPayload) => void,
    ): Promise<() => void> {
      let disposed = false;
      const listener = (payload: VoiceLevelPayload): void => {
        if (!disposed) {
          cb(payload);
        }
      };
      levelListeners.add(listener);
      return () => {
        disposed = true;
        levelListeners.delete(listener);
      };
    },
    async onVoiceEnded(
      cb: (payload: VoiceEndedPayload) => void,
    ): Promise<() => void> {
      let disposed = false;
      const listener = (payload: VoiceEndedPayload): void => {
        if (!disposed) {
          cb(payload);
        }
      };
      endedListeners.add(listener);
      return () => {
        disposed = true;
        endedListeners.delete(listener);
      };
    },
  };

  return cachedRuntime;
}
