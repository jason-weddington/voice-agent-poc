export type ThinkLevel = "off" | "low" | "medium" | "high" | "max" | "on";

export interface McpServer {
  name: string;
  url: string;
}

export type VoiceState = "idle" | "listening" | "thinking" | "speaking";

export interface VoiceStatePayload {
  state: VoiceState;
}

export interface VoiceLevelPayload {
  source: "mic" | "speaker";
  rms: number;
}

export interface VoiceEndedPayload {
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

/**
 * 1:1 snake_case mirror of `crates/voice-engine/src/cli.rs` `CliArgs` fields
 * exposed by the desktop Tauri shell.
 */
export interface Settings {
  tts_model: string;
  tts_voice: string | null;
  tts_instruct: string | null;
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
}

export interface VoiceAgentMockController {
  getDefaultSettings(): Settings;
  getStartCalls(): Settings[];
  getStopCount(): number;
  getPickPathCalls(): PickPathOptions[];
  setNextPickPath(result: string | null): void;
  setStartError(message: string | null): void;
  setStopError(message: string | null): void;
  emitState(state: VoiceState): void;
  emitLevel(source: "mic" | "speaker", rms: number): void;
  emitEnded(error?: string | null): void;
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
