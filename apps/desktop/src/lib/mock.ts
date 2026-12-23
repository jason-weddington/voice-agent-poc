import type {
  MockCheckOutcome,
  MockDownloadOutcome,
  LanguageName,
  MockInstallOutcome,
  OfferedUpdate,
  RecognizerDownloadCall,
  RecognizerDownloadResult,
  PickPathOptions,
  TtsCheckpoint,
  Settings,
  UpdaterAction,
  UpdaterSnapshot,
  UpdateStatus,
  VoiceAgentMockController,
  VoiceEndedPayload,
  VoiceEndedReason,
  PasteApiKeyResult,
  VoiceLevelPayload,
  VoiceMcpUnavailablePayload,
  VoicePhrasePayload,
  VoiceWordPayload,
  VoiceState,
  VoiceStatePayload,
} from "./types";

const STOCK_DEFAULT_SETTINGS: Readonly<Settings> = Object.freeze({
  tts_model: "mlx-community/Qwen3-TTS-12Hz-1.7B-CustomVoice-8bit",
  tts_voice: null,
  tts_instruct: null,
  show_captions: false,
  highlight_spoken_words: false,
  show_furigana: false,
  provider: "ollama",
  claude_model: "claude-sonnet-5-6",
  effort: "low",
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
  mode: "converse",
  input_language: "English",
  second_input_language: null,
  output_language: "English",
  end_of_turn_pause_ms: 288,
});

const MOCK_RECOGNIZER_BYTES = 2_185_030_624;
/** These three share one recognizer file. */
const QWEN_LANGUAGES: readonly LanguageName[] = ["Chinese", "Japanese", "Korean"];

const MOCK_INSTALLED_VERSION = "0.1.0";
const MOCK_INSTALLED_BUILD = "12";
const MOCK_DOWNLOAD_BYTES = 43_000_000;
const MOCK_OFFER: OfferedUpdate = Object.freeze({
  version: "0.1.1",
  build: "13",
  releaseNotes: [
    "Choose Indigo, Violet, Jade or Ember for the flame.",
    "See softer wisps and occasional flares as the agent speaks.",
  ].join("\n"),
});

function cloneSnapshot(snapshot: UpdaterSnapshot): UpdaterSnapshot {
  return structuredClone(snapshot);
}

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

const MOCK_SETTINGS_KEY = "voice-agent-mock-settings";

function readStoredSettings(): Settings {
  try {
    const raw = window.localStorage.getItem(MOCK_SETTINGS_KEY);
    if (raw !== null) {
      const parsed: unknown = JSON.parse(raw);
      if (typeof parsed === "object" && parsed !== null) {
        return cloneSettings({
          ...STOCK_DEFAULT_SETTINGS,
          ...(parsed as Partial<Settings>),
        });
      }
    }
  } catch {
    // Unreadable or corrupt storage falls back to stock defaults, like the Rust side.
  }
  return cloneSettings(STOCK_DEFAULT_SETTINGS);
}

export interface MockBridgeRuntime {
  defaultSettings(): Promise<Settings>;
  loadSettings(): Promise<Settings>;
  saveSettings(settings: Settings): Promise<void>;
  listTtsCheckpoints(): Promise<TtsCheckpoint[]>;
  listOllamaModels(url: string): Promise<string[]>;
  recognizerDownloadSize(
    language: LanguageName,
    secondLanguage: LanguageName | null,
  ): Promise<number | null>;
  downloadRecognizer(
    language: LanguageName,
    secondLanguage: LanguageName | null,
    onProgress: (percent: number) => void,
  ): Promise<RecognizerDownloadResult>;
  cancelRecognizerDownload(): Promise<void>;
  hasAnthropicApiKey(): Promise<boolean>;
  pasteAnthropicApiKey(): Promise<PasteApiKeyResult>;
  removeAnthropicApiKey(): Promise<void>;
  startConversation(settings: Settings): Promise<void>;
  stopConversation(): Promise<void>;
  pickPath(options: PickPathOptions): Promise<string | null>;
  updaterState(): Promise<UpdaterSnapshot>;
  updaterAct(action: UpdaterAction): Promise<UpdaterSnapshot>;
  updaterSetAutoCheck(enabled: boolean): Promise<UpdaterSnapshot>;
  onUpdaterChanged(
    cb: (snapshot: UpdaterSnapshot) => void,
  ): Promise<() => void>;
  onFullscreenChange(cb: (fullscreen: boolean) => void): Promise<() => void>;
  onVoiceMcpUnavailable(cb: (payload: VoiceMcpUnavailablePayload) => void): Promise<() => void>;
  alignerDownloadSize(): Promise<number | null>;
  downloadAligner(progress: (percent: number) => void): Promise<RecognizerDownloadResult>;
  cancelAlignerDownload(): Promise<void>;
  onVoiceWord(cb: (payload: VoiceWordPayload) => void): Promise<() => void>;
  onVoicePhrase(cb: (payload: VoicePhrasePayload) => void): Promise<() => void>;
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
  let saveCalls: Settings[] = [];
  let stopCount = 0;
  let pickPathCalls: PickPathOptions[] = [];
  let ttsCheckpoints: TtsCheckpoint[] = [];
  let ollamaModels: string[] | null = [];
  let nextPickPathOverride: { value: string | null } | null = null;
  let startupMcpUnavailable: string[] | null = null;
  let clipboardKey = "";
  let keySaved = false;
  let keychainWriteFailure = false;
  let startError: string | null = null;
  let stopError: string | null = null;
  let fullscreen = false;

  // Scriptable recognizer files: missing bytes per language; absent means installed.
  const missingRecognizers = new Map<LanguageName, number>();
  let recognizerChecksHeld = false;
  let heldChecks: { language: LanguageName; answer: () => void }[] = [];
  let recognizerDownloadCalls: RecognizerDownloadCall[] = [];
  let recognizerCancelCount = 0;
  let pendingDownload: {
    language: LanguageName;
    secondLanguage: LanguageName | null;
    onProgress: (percent: number) => void;
    resolve: (result: RecognizerDownloadResult) => void;
    reject: (error: Error) => void;
  } | null = null;
  const resetRecognizers = (): void => {
    missingRecognizers.clear();
    for (const language of QWEN_LANGUAGES) {
      missingRecognizers.set(language, MOCK_RECOGNIZER_BYTES);
    }
    recognizerChecksHeld = false;
    heldChecks = [];
    recognizerDownloadCalls = [];
    recognizerCancelCount = 0;
    pendingDownload = null;
  };
  resetRecognizers();

  // Scriptable updater: the Rust side owns the real state machine.
  const updaterListeners = new Set<(snapshot: UpdaterSnapshot) => void>();
  let updater: UpdaterSnapshot;
  let updaterActCalls: UpdaterAction[] = [];
  let updaterAutoCheckCalls: boolean[] = [];
  let checkOutcome: MockCheckOutcome = { kind: "available", offer: MOCK_OFFER };
  let downloadOutcome: MockDownloadOutcome = "ok";
  let installOutcome: MockInstallOutcome = "ok";
  let liveConversation = false;
  let held = false;
  let pendingStep: (() => void) | null = null;

  const seedUpdater = (options: {
    configured: boolean;
    installedVersion?: string;
    installedBuild?: string;
    lastSuccessfulCheck?: number | null;
    autoCheck?: boolean;
  }): void => {
    const installedVersion = options.installedVersion ?? MOCK_INSTALLED_VERSION;
    updater = {
      status: options.configured
        ? {
            status: "idle",
            config: {
              installedVersion,
              installedBuild: options.installedBuild ?? MOCK_INSTALLED_BUILD,
            },
            lastSuccessfulCheck: options.lastSuccessfulCheck ?? null,
          }
        : { status: "unconfigured", installedVersion },
      offer: null,
      autoCheck: options.configured && (options.autoCheck ?? false),
    };
  };
  seedUpdater({ configured: true });

  const emitUpdater = (): void => {
    for (const listener of [...updaterListeners]) {
      listener(cloneSnapshot(updater));
    }
  };
  /** Moves a configured snapshot to a new status; unconfigured stays inert. */
  const moveUpdater = (
    next: (base: {
      config: { installedVersion: string; installedBuild: string };
      lastSuccessfulCheck: number | null;
    }) => UpdateStatus,
    offer: OfferedUpdate | null = updater.offer,
  ): void => {
    if (updater.status.status === "unconfigured") {
      return;
    }
    const { config, lastSuccessfulCheck } = updater.status;
    updater = {
      ...updater,
      status: next({ config, lastSuccessfulCheck }),
      offer,
    };
    emitUpdater();
  };
  const scheduleStep = (step: () => void): void => {
    if (held) {
      pendingStep = step;
    } else {
      setTimeout(step, 0);
    }
  };
  const nowSeconds = (): number => Math.floor(Date.now() / 1000);

  const finishCheck = (): void => {
    const outcome = checkOutcome;
    if (outcome.kind === "error") {
      moveUpdater((base) => ({
        ...base,
        status: "error",
        kind: "check",
        localNetworkHintEligible: outcome.localNetworkHintEligible,
      }));
    } else if (outcome.kind === "available") {
      const offer = { ...outcome.offer };
      moveUpdater(
        (base) => ({
          ...base,
          status: "available",
          version: offer.version,
          build: offer.build,
          releaseNotes: offer.releaseNotes,
          lastSuccessfulCheck: nowSeconds(),
        }),
        offer,
      );
    } else {
      moveUpdater(
        (base) => ({
          ...base,
          status: "upToDate",
          lastSuccessfulCheck: nowSeconds(),
        }),
        null,
      );
    }
  };
  const finishVerify = (): void => {
    if (downloadOutcome === "verifyError") {
      moveUpdater((base) => ({
        ...base,
        status: "error",
        kind: "verify",
        localNetworkHintEligible: false,
      }));
    } else {
      moveUpdater((base) => ({ ...base, status: "readyToRestart" }));
    }
  };
  const finishDownload = (): void => {
    if (downloadOutcome === "downloadError") {
      moveUpdater((base) => ({
        ...base,
        status: "error",
        kind: "download",
        localNetworkHintEligible: false,
      }));
    } else {
      moveUpdater((base) => ({ ...base, status: "verifying" }));
      scheduleStep(finishVerify);
    }
  };

  const stateListeners = new Set<(payload: VoiceStatePayload) => void>();
  const mcpUnavailableListeners = new Set<(payload: VoiceMcpUnavailablePayload) => void>();
  let alignerSize: number | null = null;
  let alignerCalls = { checks: 0, downloads: 0, cancellations: 0 };
  let alignerTransfer: {
    progress: (percent: number) => void;
    resolve: (result: RecognizerDownloadResult) => void;
    reject: (error: Error) => void;
  } | undefined;
  const wordListeners = new Set<(payload: VoiceWordPayload) => void>();
  const phraseListeners = new Set<(payload: VoicePhrasePayload) => void>();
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
    getSaveCalls(): Settings[] {
      return saveCalls.map(cloneSettings);
    },
    getStopCount(): number {
      return stopCount;
    },
    setTtsCheckpoints(checkpoints: TtsCheckpoint[]): void {
      ttsCheckpoints = checkpoints.map((c) => ({ ...c }));
    },
    setOllamaModels(models: string[] | null): void {
      ollamaModels = models === null ? null : [...models];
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
    setStartupMcpUnavailable(servers): void {
      startupMcpUnavailable = [...servers];
    },
    emitMcpUnavailable(servers): void {
      for (const listener of [...mcpUnavailableListeners]) {
        listener({ servers });
      }
    },
    emitPhrase(text, startsSentence, words): void {
      for (const listener of [...phraseListeners]) {
        listener({ text, starts_sentence: startsSentence, words });
      }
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
    setClipboardKey(value): void {
      clipboardKey = value;
    },
    setKeychainWriteFailure(value): void {
      keychainWriteFailure = value;
    },
    emitEnded(error: string | null = null, reason?: VoiceEndedReason): void {
      const payload: VoiceEndedPayload = reason === undefined ? { error } : { error, reason };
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
    seedUpdater,
    setAlignerSize(bytes) {
      alignerSize = bytes;
    },
    emitAlignerProgress(percent) {
      alignerTransfer?.progress(percent);
    },
    finishAlignerDownload(outcome) {
      const transfer = alignerTransfer;
      alignerTransfer = undefined;
      if (outcome === "installed") {
        alignerSize = null;
        transfer?.resolve("installed");
      } else {
        transfer?.reject(new Error("Word timing download failed"));
      }
    },
    getAlignerCalls() {
      return { ...alignerCalls };
    },
    emitWord(start, end) {
      for (const listener of wordListeners) listener({ start, end });
    },
    setRecognizerSize(language: LanguageName, bytes: number | null): void {
      if (bytes === null) {
        missingRecognizers.delete(language);
      } else {
        missingRecognizers.set(language, bytes);
      }
    },
    holdRecognizerChecks(hold: boolean): void {
      recognizerChecksHeld = hold;
    },
    releaseRecognizerChecks(language: LanguageName): void {
      const released = heldChecks.filter((check) => check.language === language);
      heldChecks = heldChecks.filter((check) => check.language !== language);
      for (const check of released) {
        check.answer();
      }
    },
    emitRecognizerProgress(percent: number): void {
      pendingDownload?.onProgress(percent);
    },
    finishRecognizerDownload(outcome: "installed" | "failed"): void {
      const download = pendingDownload;
      pendingDownload = null;
      if (download === null) {
        return;
      }
      if (outcome === "failed") {
        download.reject(new Error("the download failed"));
        return;
      }
      // Any pair uses the shared Qwen file.
      const installed =
        download.secondLanguage !== null || QWEN_LANGUAGES.includes(download.language)
        ? QWEN_LANGUAGES
        : [download.language];
      for (const language of installed) {
        missingRecognizers.delete(language);
      }
      download.resolve("installed");
    },
    getRecognizerDownloadCalls(): RecognizerDownloadCall[] {
      return [...recognizerDownloadCalls];
    },
    getRecognizerCancelCount(): number {
      return recognizerCancelCount;
    },
    setUpdaterSnapshot(snapshot: UpdaterSnapshot): void {
      updater = cloneSnapshot(snapshot);
      emitUpdater();
    },
    setUpdaterCheckOutcome(outcome: MockCheckOutcome): void {
      checkOutcome = outcome;
    },
    setUpdaterDownloadOutcome(outcome: MockDownloadOutcome): void {
      downloadOutcome = outcome;
    },
    setUpdaterInstallOutcome(outcome: MockInstallOutcome): void {
      installOutcome = outcome;
    },
    setUpdaterLiveConversation(live: boolean): void {
      liveConversation = live;
    },
    holdUpdater(hold: boolean): void {
      held = hold;
    },
    advanceUpdater(): void {
      const step = pendingStep;
      pendingStep = null;
      step?.();
    },
    emitUpdaterProgress(bytesDownloaded: number, bytesTotal: number | null): void {
      moveUpdater((base) => ({
        ...base,
        status: "downloading",
        bytesDownloaded,
        bytesTotal,
      }));
    },
    getUpdaterSnapshot(): UpdaterSnapshot {
      return cloneSnapshot(updater);
    },
    getUpdaterActCalls(): UpdaterAction[] {
      return [...updaterActCalls];
    },
    getUpdaterAutoCheckCalls(): boolean[] {
      return [...updaterAutoCheckCalls];
    },
    reset(): void {
      resetRecognizers();
      alignerSize = null;
      alignerCalls = { checks: 0, downloads: 0, cancellations: 0 };
      alignerTransfer?.resolve("cancelled");
      alignerTransfer = undefined;
      seedUpdater({ configured: true });
      updaterActCalls = [];
      updaterAutoCheckCalls = [];
      checkOutcome = { kind: "available", offer: MOCK_OFFER };
      downloadOutcome = "ok";
      installOutcome = "ok";
      liveConversation = false;
      held = false;
      pendingStep = null;
      emitUpdater();
      startCalls = [];
      saveCalls = [];
      window.localStorage.removeItem(MOCK_SETTINGS_KEY);
      stopCount = 0;
      pickPathCalls = [];
      ttsCheckpoints = [];
      ollamaModels = [];
      nextPickPathOverride = null;
      startError = null;
      clipboardKey = "";
      keySaved = false;
      keychainWriteFailure = false;
      startupMcpUnavailable = null;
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
    async hasAnthropicApiKey(): Promise<boolean> {
      return keySaved;
    },
    async pasteAnthropicApiKey(): Promise<PasteApiKeyResult> {
      if (clipboardKey.trim() === "") return "empty";
      if (keychainWriteFailure) throw new Error("Could not access Keychain.");
      keySaved = true;
      return "saved";
    },
    async removeAnthropicApiKey(): Promise<void> {
      keySaved = false;
    },
    async defaultSettings(): Promise<Settings> {
      return cloneSettings(STOCK_DEFAULT_SETTINGS);
    },
    async loadSettings(): Promise<Settings> {
      return readStoredSettings();
    },
    async listTtsCheckpoints(): Promise<TtsCheckpoint[]> {
      return ttsCheckpoints.map((c) => ({ ...c }));
    },
    async listOllamaModels(): Promise<string[]> {
      if (ollamaModels === null) {
        throw new Error("Ollama is unreachable");
      }
      return [...ollamaModels].sort();
    },
    async recognizerDownloadSize(
      language: LanguageName,
      secondLanguage: LanguageName | null,
    ): Promise<number | null> {
      if (recognizerChecksHeld) {
        await new Promise<void>((answer) => {
          heldChecks.push({ language, answer });
        });
      }
      // Any pair uses the shared Qwen file.
      const files = secondLanguage === null ? [language] : QWEN_LANGUAGES;
      const missing = files.find((name) => missingRecognizers.has(name));
      return missing === undefined ? null : (missingRecognizers.get(missing) ?? null);
    },
    async downloadRecognizer(
      language: LanguageName,
      secondLanguage: LanguageName | null,
      onProgress: (percent: number) => void,
    ): Promise<RecognizerDownloadResult> {
      recognizerDownloadCalls.push(
        secondLanguage === null ? language : [language, secondLanguage],
      );
      return new Promise((resolve, reject) => {
        pendingDownload = { language, secondLanguage, onProgress, resolve, reject };
      });
    },
    async cancelRecognizerDownload(): Promise<void> {
      recognizerCancelCount += 1;
      pendingDownload?.resolve("cancelled");
      pendingDownload = null;
    },
    async saveSettings(settings: Settings): Promise<void> {
      saveCalls.push(cloneSettings(settings));
      window.localStorage.setItem(MOCK_SETTINGS_KEY, JSON.stringify(settings));
    },
    async startConversation(settings: Settings): Promise<void> {
      startCalls.push(cloneSettings(settings));
      const unavailable = startupMcpUnavailable;
      startupMcpUnavailable = null;
      if (startError !== null) {
        throw new Error(startError);
      }
      for (const listener of [...stateListeners]) {
        listener({ state: "starting" });
      }
      if (unavailable !== null) {
        for (const listener of [...mcpUnavailableListeners]) {
          listener({ servers: unavailable });
        }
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
    async updaterState(): Promise<UpdaterSnapshot> {
      return cloneSnapshot(updater);
    },
    async updaterAct(action: UpdaterAction): Promise<UpdaterSnapshot> {
      updaterActCalls.push(action);
      if (updater.status.status === "unconfigured") {
        return cloneSnapshot(updater);
      }
      if (action === "check") {
        moveUpdater((base) => ({ ...base, status: "checking" }));
        scheduleStep(finishCheck);
      } else if (action === "download") {
        moveUpdater((base) => ({
          ...base,
          status: "downloading",
          bytesDownloaded: 0,
          bytesTotal: MOCK_DOWNLOAD_BYTES,
        }));
        scheduleStep(finishDownload);
      } else if (liveConversation) {
        moveUpdater((base) => ({ ...base, status: "blocked" }));
      } else if (installOutcome === "ok") {
        moveUpdater((base) => ({ ...base, status: "installing" }));
      } else {
        const kind = installOutcome === "swapError" ? "swap" : "relaunch";
        moveUpdater((base) => ({
          ...base,
          status: "error",
          kind,
          localNetworkHintEligible: false,
        }));
      }
      return cloneSnapshot(updater);
    },
    async updaterSetAutoCheck(enabled: boolean): Promise<UpdaterSnapshot> {
      updaterAutoCheckCalls.push(enabled);
      if (updater.status.status !== "unconfigured") {
        updater = { ...updater, autoCheck: enabled };
        emitUpdater();
      }
      return cloneSnapshot(updater);
    },
    async onUpdaterChanged(
      cb: (snapshot: UpdaterSnapshot) => void,
    ): Promise<() => void> {
      let disposed = false;
      const listener = (snapshot: UpdaterSnapshot): void => {
        if (!disposed) {
          cb(snapshot);
        }
      };
      updaterListeners.add(listener);
      return () => {
        disposed = true;
        updaterListeners.delete(listener);
      };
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
    async onVoiceMcpUnavailable(cb): Promise<() => void> {
      mcpUnavailableListeners.add(cb);
      return () => { mcpUnavailableListeners.delete(cb); };
    },
    async alignerDownloadSize() {
      alignerCalls.checks += 1;
      return alignerSize;
    },
    async downloadAligner(progress) {
      alignerCalls.downloads += 1;
      return await new Promise<RecognizerDownloadResult>((resolve, reject) => {
        alignerTransfer = { progress, resolve, reject };
      });
    },
    async cancelAlignerDownload() {
      alignerCalls.cancellations += 1;
      alignerTransfer?.resolve("cancelled");
      alignerTransfer = undefined;
    },
    async onVoiceWord(cb) {
      wordListeners.add(cb);
      return () => { wordListeners.delete(cb); };
    },
    async onVoicePhrase(cb): Promise<() => void> {
      phraseListeners.add(cb);
      return () => { phraseListeners.delete(cb); };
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
