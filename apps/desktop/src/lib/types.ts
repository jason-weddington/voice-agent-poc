export type ThinkLevel = "off" | "low" | "medium" | "high" | "max" | "on";

export interface McpServer {
  name: string;
  url: string;
}

export type VoiceState = "starting" | "idle" | "listening" | "thinking" | "speaking";

export interface VoiceStatePayload {
  state: VoiceState;
}

export interface VoiceMcpUnavailablePayload {
  servers: string[];
}

export interface VoiceWordPayload {
  start: number;
  end: number;
}

export interface VoicePhrasePart {
  text: string;
  reading: string | null;
}

export interface VoicePhraseWord {
  parts: VoicePhrasePart[];
}

export interface VoicePhrasePayload {
  words?: VoicePhraseWord[];
  text: string;
  starts_sentence: boolean;
}

export interface VoiceLevelPayload {
  source: "mic" | "speaker";
  rms: number;
}

export type Provider = "ollama" | "claude";
export type Effort = "low" | "medium" | "high" | "max";
export type VoiceEndedReason = "auth_refused" | "unknown_model";
export type PasteApiKeyResult = "saved" | "empty";

export interface VoiceEndedPayload {
  reason?: VoiceEndedReason;
  error: string | null;
}

export interface PickPathFilter {
  name: string;
  extensions: string[];
}

export interface PickPathOptions {
  directory: boolean;
  filters?: PickPathFilter[];
}

/** Whether the agent answers the user or only translates what they say. */
export type Mode = "converse" | "translate";

/**
 * The languages both pickers offer, English first and then alphabetical. A Rust test in
 * `src-tauri/src/settings.rs` checks this against the engine's `Language::ALL`.
 */
export const LANGUAGES = [
  "English",
  "Chinese",
  "French",
  "German",
  "Italian",
  "Japanese",
  "Korean",
  "Portuguese",
  "Russian",
  "Spanish",
] as const;

export type LanguageName = (typeof LANGUAGES)[number];

/**
 * 1:1 snake_case mirror of `crates/voice-engine/src/cli.rs` `CliArgs` fields
 * exposed by the desktop Tauri shell.
 */
export interface Settings {
  tts_model: string;
  tts_voice: string | null;
  tts_instruct: string | null;
  /** App-only caption preference. */
  show_captions: boolean;
  highlight_spoken_words: boolean;
  show_furigana: boolean;
  provider: Provider;
  claude_model: string;
  effort: Effort;
  ollama_model: string;
  think: ThinkLevel;
  workspace: string | null;
  no_workspace: boolean;
  context_file: string | null;
  system_prompt: string | null;
  num_ctx: number | null;
  ollama_url: string;
  vocab_path: string | null;
  mcp_config: string | null;
  mcp_servers: McpServer[];
  no_log: boolean;
  log_dir: string;
  session_db: string | null;
  session_id: string;
  mode: Mode;
  input_language: LanguageName;
  second_input_language: LanguageName | null;
  output_language: LanguageName;
  end_of_turn_pause_ms: number;
}

/** Embedded release metadata for a configured build. */
export interface UpdateConfig {
  installedVersion: string;
  installedBuild: string;
}

/** Update phase where an error occurred. */
export type UpdateErrorKind =
  | "check"
  | "download"
  | "verify"
  | "swap"
  | "relaunch";

/** Common fields carried by every configured `UpdateStatus` variant. */
export interface ConfiguredUpdateStatusBase {
  config: UpdateConfig;
  /** Unix seconds of the last successful check, or null before the first one. */
  lastSuccessfulCheck: number | null;
}

/** Tagged updater status crossing the bridge (`status` discriminator). */
export type UpdateStatus =
  | { status: "unconfigured"; installedVersion: string }
  | (ConfiguredUpdateStatusBase & { status: "idle" })
  | (ConfiguredUpdateStatusBase & { status: "checking" })
  | (ConfiguredUpdateStatusBase & { status: "upToDate" })
  | (ConfiguredUpdateStatusBase & {
      status: "available";
      version: string;
      build: string;
      releaseNotes: string | null;
    })
  | (ConfiguredUpdateStatusBase & {
      status: "downloading";
      bytesDownloaded: number;
      bytesTotal: number | null;
    })
  | (ConfiguredUpdateStatusBase & { status: "verifying" })
  | (ConfiguredUpdateStatusBase & { status: "readyToRestart" })
  | (ConfiguredUpdateStatusBase & { status: "blocked" })
  | (ConfiguredUpdateStatusBase & { status: "installing" })
  | (ConfiguredUpdateStatusBase & {
      status: "error";
      kind: UpdateErrorKind;
      localNetworkHintEligible: boolean;
    });

/** Metadata for a newer release offered by an update check. */
export interface OfferedUpdate {
  version: string;
  build: string;
  releaseNotes: string | null;
}

/** Bridge envelope: tagged status, retained offer and the daily-check switch. */
export interface UpdaterSnapshot {
  status: UpdateStatus;
  offer: OfferedUpdate | null;
  autoCheck: boolean;
}

/** Explicit user actions sent over `updater_act`. */
export type UpdaterAction = "check" | "download" | "install";

/** How a scripted mock install attempt ends. */
export type MockInstallOutcome = "ok" | "swapError" | "relaunchError";

/** How a scripted mock check ends. */
export type MockCheckOutcome =
  | { kind: "upToDate" }
  | { kind: "available"; offer: OfferedUpdate }
  | { kind: "error"; localNetworkHintEligible: boolean };

/** How a scripted mock download ends. */
export type MockDownloadOutcome = "ok" | "downloadError" | "verifyError";

/** What one recognizer download asked for: one language or a pair. */
export type RecognizerDownloadCall = LanguageName | [LanguageName, LanguageName];

/** How a recognizer download that did not fail ended. */
export type RecognizerDownloadResult = "installed" | "cancelled";

export interface TtsCheckpoint {
  name: string;
  path: string;
}

export interface VoiceAgentMockController {
  /** Sets the local speech checkpoints the Speech model picker lists (default none). */
  setTtsCheckpoints(checkpoints: TtsCheckpoint[]): void;
  /** Sets the local chat models the Ollama model picker lists; null makes the server unreachable. */
  setOllamaModels(models: string[] | null): void;
  /** Seeds an idle configured build, or a build without an update feed. */
  seedUpdater(options: {
    configured: boolean;
    installedVersion?: string;
    installedBuild?: string;
    lastSuccessfulCheck?: number | null;
    autoCheck?: boolean;
  }): void;
  /** Replaces the snapshot and emits `updater-changed`, for state-by-state views. */
  setUpdaterSnapshot(snapshot: UpdaterSnapshot): void;
  setUpdaterCheckOutcome(outcome: MockCheckOutcome): void;
  setUpdaterDownloadOutcome(outcome: MockDownloadOutcome): void;
  setUpdaterInstallOutcome(outcome: MockInstallOutcome): void;
  /** Sets the bytes still to download for a language's recognizer; null means installed. */
  setRecognizerSize(language: LanguageName, bytes: number | null): void;
  /** While held, recognizer size checks wait for `releaseRecognizerChecks`. */
  holdRecognizerChecks(hold: boolean): void;
  /** Answers the held checks for one language. */
  releaseRecognizerChecks(language: LanguageName): void;
  /** Reports a percentage on the pending recognizer download. */
  emitRecognizerProgress(percent: number): void;
  /** Ends the pending recognizer download. */
  finishRecognizerDownload(outcome: "installed" | "failed"): void;
  getRecognizerDownloadCalls(): RecognizerDownloadCall[];
  getRecognizerCancelCount(): number;
  /** While true, install is refused with `blocked`; clear it to let install proceed. */
  setUpdaterLiveConversation(live: boolean): void;
  /** While held, check and download steps wait for `advanceUpdater`. */
  holdUpdater(hold: boolean): void;
  /** Applies the next held step (check result, verifying, ready to restart). */
  advanceUpdater(): void;
  /** Emits a downloading snapshot with the given byte counts. */
  emitUpdaterProgress(bytesDownloaded: number, bytesTotal: number | null): void;
  getUpdaterSnapshot(): UpdaterSnapshot;
  getUpdaterActCalls(): UpdaterAction[];
  getUpdaterAutoCheckCalls(): boolean[];

  getDefaultSettings(): Settings;
  getStartCalls(): Settings[];
  getSaveCalls(): Settings[];
  getStopCount(): number;
  getPickPathCalls(): PickPathOptions[];
  setNextPickPath(result: string | null): void;
  setStartError(message: string | null): void;
  setStopError(message: string | null): void;
  setStartupMcpUnavailable(servers: string[]): void;
  emitMcpUnavailable(servers: string[]): void;
  setAlignerSize(bytes: number | null): void;
  emitAlignerProgress(percent: number): void;
  finishAlignerDownload(outcome: "installed" | "failed"): void;
  getAlignerCalls(): { checks: number; downloads: number; cancellations: number };
  emitWord(start: number, end: number): void;
  emitPhrase(text: string, startsSentence: boolean, words?: VoicePhraseWord[]): void;
  emitState(state: VoiceState): void;
  emitLevel(source: "mic" | "speaker", rms: number): void;
  emitEnded(error?: string | null, reason?: VoiceEndedReason): void;
  setClipboardKey(value: string): void;
  setKeychainWriteFailure(value: boolean): void;
  setFullscreen(fullscreen: boolean): void;
  isFullscreen(): boolean;
  reset(): void;
}

declare global {
  interface Window {
    __TAURI_INTERNALS__?: Record<string, unknown>;
    __VOICE_AGENT_MOCK__?: VoiceAgentMockController;
  }
}
