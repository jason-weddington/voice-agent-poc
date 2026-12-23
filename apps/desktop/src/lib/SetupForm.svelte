<script module lang="ts">
  import type {
    LanguageName,
    Provider,
    Effort,
    VoiceEndedReason,
    McpServer,
    Mode,
    Settings,
    ThinkLevel,
  } from "./types";
  import type { FlameColor } from "./orb";

  export const FLAME_COLORS: {
    value: FlameColor;
    label: string;
    gradient: string;
  }[] = [
    {
      value: "indigo",
      label: "Indigo",
      gradient: "linear-gradient(120deg,#424bff,#62efff)",
    },
    {
      value: "violet",
      label: "Violet",
      gradient: "linear-gradient(120deg,#a455ff,#ff496c)",
    },
    {
      value: "jade",
      label: "Jade",
      gradient: "linear-gradient(120deg,#00a37b,#ffdb59)",
    },
    {
      value: "ember",
      label: "Ember",
      gradient: "linear-gradient(120deg,#f63810,#ffc157)",
    },
  ];

  export interface SetupDraft {
    tts_model: string;
    tts_voice: string;
    tts_instruct: string;
    show_captions: boolean;
    highlight_spoken_words: boolean;
    show_furigana: boolean;
    provider: Provider;
    claude_model: string;
    effort: Effort;
    ollama_model: string;
    think: ThinkLevel;
    workspace: string;
    no_workspace: boolean;
    context_file: string;
    flame_color: FlameColor;
    system_prompt: string;
    num_ctx: string;
    ollama_url: string;
    vocab_path: string;
    mcp_config: string;
    mcp_servers: string;
    no_log: boolean;
    log_dir: string;
    session_db: string;
    session_id: string;
    advanced_open: boolean;
    mode: Mode;
    input_language: LanguageName;
    second_input_language: LanguageName | null;
    output_language: LanguageName;
    end_of_turn_pause_ms: number;
  }

  /** Mode and the languages, which are only ever saved together. */
  export type LanguageChoice = Pick<
    SetupDraft,
    "mode" | "input_language" | "second_input_language" | "output_language"
  >;

  /** Translate has no destination while it equals the spoken language. */
  export function isLanguageChoiceIncomplete(draft: LanguageChoice): boolean {
    return draft.mode === "translate" && draft.output_language === draft.input_language;
  }

  /** The draft's choice, or Converse with its languages when Translate has no destination. */
  export function completeLanguageChoice(draft: LanguageChoice): LanguageChoice {
    return {
      mode: isLanguageChoiceIncomplete(draft) ? "converse" : draft.mode,
      input_language: draft.input_language,
      second_input_language: draft.second_input_language,
      output_language: draft.output_language,
    };
  }

  export function settingsToDraft(settings: Settings): SetupDraft {
    return {
      tts_model: settings.tts_model,
      tts_voice: settings.tts_voice ?? "",
      tts_instruct: settings.tts_instruct ?? "",
      show_captions: settings.show_captions,
      highlight_spoken_words: settings.highlight_spoken_words ?? false,
      show_furigana: settings.show_furigana,
      provider: settings.provider,
      claude_model: settings.claude_model,
      effort: settings.effort,
      ollama_model: settings.ollama_model,
      think: settings.think,
      workspace: settings.workspace ?? "",
      no_workspace: settings.no_workspace,
      context_file: settings.context_file ?? "",
      flame_color: "indigo",
      system_prompt: settings.system_prompt ?? "",
      num_ctx: settings.num_ctx === null ? "" : String(settings.num_ctx),
      ollama_url: settings.ollama_url,
      vocab_path: settings.vocab_path ?? "",
      mcp_config: settings.mcp_config ?? "",
      mcp_servers: settings.mcp_servers
        .map((server) => `${server.name}=${server.url}`)
        .join("\n"),
      no_log: settings.no_log,
      log_dir: settings.log_dir,
      session_db: settings.session_db ?? "",
      session_id: settings.session_id,
      advanced_open: false,
      mode: settings.mode,
      input_language: settings.input_language,
      second_input_language: settings.second_input_language,
      output_language: settings.output_language,
      end_of_turn_pause_ms: settings.end_of_turn_pause_ms,
    };
  }

  function optionalOrNullValue(value: string): string | null {
    const trimmed = value.trim();
    return trimmed.length > 0 ? trimmed : null;
  }

  function parseMcpServers(
    raw: string,
  ): { servers: McpServer[] | null; error: string | null } {
    const servers: McpServer[] = [];
    const lines = raw.split(/\r?\n/);
    for (let i = 0; i < lines.length; i++) {
      const line = lines[i].trim();
      if (line.length === 0) {
        continue;
      }
      const eqIndex = line.indexOf("=");
      if (eqIndex <= 0 || eqIndex === line.length - 1) {
        return {
          servers: null,
          error: `MCP server entry on line ${i + 1} must be in name=url format with both sides non-empty.`,
        };
      }
      const name = line.slice(0, eqIndex).trim();
      const url = line.slice(eqIndex + 1).trim();
      if (name.length === 0 || url.length === 0) {
        return {
          servers: null,
          error: `MCP server entry on line ${i + 1} must be in name=url format with both sides non-empty.`,
        };
      }
      servers.push({ name, url });
    }
    return { servers, error: null };
  }

  export type DraftConversion =
    | { ok: true; settings: Settings }
    | { ok: false; error: string; openAdvanced: boolean };

  /**
   * Validates the Setup draft and converts it to `Settings`; shared by submit and the save path.
   * Translate hides MCP servers, so malformed text there falls back to `lastMcpServers`. An
   * unfinished language choice is replaced by `lastChoice` so it is never saved as is.
   */
  export function draftToSettings(
    draft: SetupDraft,
    defaultLogDir: string,
    lastMcpServers: McpServer[],
    lastChoice: LanguageChoice,
  ): DraftConversion {
    const fail = (error: string, openAdvanced: boolean): DraftConversion => ({
      ok: false,
      error,
      openAdvanced,
    });

    const ttsModel = draft.tts_model.trim();
    if (ttsModel.length === 0) {
      return fail("Speech model is required.", false);
    }

    const needsOllama = draft.mode === "translate" || draft.provider === "ollama";
    const ollamaModel = draft.ollama_model.trim();
    if (needsOllama && ollamaModel.length === 0) {
      return fail("Ollama model is required.", false);
    }

    const numCtxRaw = draft.num_ctx.trim();
    let numCtx: number | null = null;
    if (numCtxRaw.length > 0) {
      const parsed = Number(numCtxRaw);
      const isInteger = /^[+-]?\d+$/.test(numCtxRaw);
      // Settings crosses Tauri IPC as Option<u32> before the provider is selected.
      if (isInteger && parsed >= 0 && parsed <= 0xffff_ffff) {
        numCtx = parsed;
      } else if (needsOllama) {
        return fail(isInteger
          ? "Context window must be between 0 and 4,294,967,295."
          : "Context window must be an integer.", true);
      }
    }

    const ollamaUrl = draft.ollama_url.trim();
    if (needsOllama && ollamaUrl.length === 0) {
      return fail("Ollama URL is required.", true);
    }

    const mcpResult = parseMcpServers(draft.mcp_servers);
    let mcpServers = mcpResult.servers;
    if (mcpServers === null) {
      if (draft.mode !== "translate") {
        return fail(mcpResult.error ?? "MCP servers must use name=url format.", true);
      }
      mcpServers = lastMcpServers;
    }

    const sessionId = draft.session_id.trim();
    if (sessionId.length === 0) {
      return fail("Session ID is required.", true);
    }

    const choice = isLanguageChoiceIncomplete(draft) ? lastChoice : draft;
    const logDir = draft.log_dir.trim();
    const resolvedLogDir = logDir.length > 0 ? logDir : defaultLogDir;

    return {
      ok: true,
      settings: {
        tts_model: ttsModel,
        tts_voice: optionalOrNullValue(draft.tts_voice),
        tts_instruct: optionalOrNullValue(draft.tts_instruct),
        show_captions: draft.show_captions,
        highlight_spoken_words: draft.highlight_spoken_words,
        show_furigana: draft.show_furigana,
        provider: draft.provider,
        claude_model: draft.claude_model,
        effort: draft.effort,
        ollama_model: ollamaModel,
        think: draft.think,
        workspace: draft.no_workspace
          ? null
          : optionalOrNullValue(draft.workspace),
        no_workspace: draft.no_workspace,
        context_file: optionalOrNullValue(draft.context_file),
        system_prompt: optionalOrNullValue(draft.system_prompt),
        num_ctx: numCtx,
        ollama_url: ollamaUrl,
        vocab_path: optionalOrNullValue(draft.vocab_path),
        mcp_config: optionalOrNullValue(draft.mcp_config),
        mcp_servers: mcpServers,
        no_log: draft.no_log,
        log_dir: resolvedLogDir,
        session_db: optionalOrNullValue(draft.session_db),
        session_id: sessionId,
        mode: choice.mode,
        input_language: choice.input_language,
        second_input_language: choice.second_input_language,
        output_language: choice.output_language,
        end_of_turn_pause_ms: draft.end_of_turn_pause_ms,
      },
    };
  }

  export function pathBasename(value: string): string {
    if (!value.startsWith("~/") && !value.startsWith("/")) {
      return "";
    }
    const parts = value.split("/").filter(Boolean);
    return parts.length > 0 ? parts[parts.length - 1] : "/";
  }

  const THINK_OPTIONS: ReadonlyArray<{ value: ThinkLevel; label: string }> = [
    { value: "off", label: "Off" },
    { value: "low", label: "Low" },
    { value: "medium", label: "Medium" },
    { value: "high", label: "High" },
    { value: "max", label: "Max" },
    { value: "on", label: "On" },
  ];

  const TTS_MODEL_PRESETS: readonly string[] = [
    "qwen3",
    "qwen3-0.6b",
    "qwen3-1.7b",
  ];

  const TTS_VOICE_PRESETS: readonly string[] = ["ryan", "uncle_fu"];
</script>

<script lang="ts">
  import { tick } from "svelte";
  import { listOllamaModels, listTtsCheckpoints, pickPath, pasteAnthropicApiKey, removeAnthropicApiKey } from "./bridge";
  import LanguageFields from "./LanguageFields.svelte";
  import type { AlignerState, RecognizerState } from "./recognizer";
  import RecognizerDownload from "./RecognizerDownload.svelte";
  import UpdatesSection from "./UpdatesSection.svelte";
  import type { PickPathOptions, TtsCheckpoint } from "./types";

  type PresetField = "claude_model" | "tts_model" | "tts_voice" | "ollama_model";

  const OLLAMA_CLOUD_MODELS: readonly string[] = [
    "glm-5.3-flash:cloud",
    "glm-5.4:cloud",
    "deepseek-v4.1-flash:1214-cloud",
    "deepseek-v4-pro:cloud",
  ];
  type PathField =
    | "workspace"
    | "context_file"
    | "vocab_path"
    | "mcp_config"
    | "log_dir"
    | "session_db";

  interface Props {
    draft: SetupDraft;
    defaultLogDir: string;
    lastMcpServers: McpServer[];
    recognizer: RecognizerState;
    aligner: AlignerState | null;
    onDownloadAligner: () => void;
    onCancelAligner: () => void;
    onDownload: () => void;
    onCancelDownload: () => void;
    canTalk: boolean;
    keySaved: boolean;
    keyRefused: boolean;
    refusedModel: string | null;
    errorMessage: string | null;
    resetStatus: boolean;
    onSubmit: (settings: Settings) => void;
    onError: (message: string | null) => void;
    onReset: () => Promise<void>;
  }

  let {
    draft = $bindable(),
    defaultLogDir,
    lastMcpServers,
    recognizer,
    aligner,
    onDownloadAligner,
    onCancelAligner,
    onDownload,
    onCancelDownload,
    canTalk,
    keySaved = $bindable(),
    keyRefused = $bindable(),
    refusedModel = $bindable(),
    errorMessage,
    resetStatus,
    onSubmit,
    onError,
    onReset,
  }: Props = $props();

  let keyBusy = $state(false);
  const usingClaude = $derived(draft.mode === "converse" && draft.provider === "claude");
  const claudeBlocked = $derived(usingClaude && (
    !keySaved || keyRefused || draft.claude_model.trim() === "" || keyBusy
  ));
  const efforts: Effort[] = ["low", "medium", "high", "max"];
  let keyError = $state<string | null>(null);
  let keyDialog = $state<HTMLDialogElement>();
  let keyAction = $state<"replace" | "remove">("replace");
  let keyRow = $state<HTMLElement>();
  let claudeModel = $state<HTMLInputElement>();

  export function focusProviderError(reason: VoiceEndedReason): void {
    if (reason === "unknown_model") claudeModel?.focus();
    else keyRow?.focus();
  }

  async function changeKey(action: "paste" | "remove"): Promise<void> {
    if (keyBusy) return;
    keyBusy = true;
    keyError = null;
    try {
      if (action === "remove") {
        await removeAnthropicApiKey();
        keySaved = false;
        keyRefused = false;
      } else if (await pasteAnthropicApiKey() === "saved") {
        keySaved = true;
        keyRefused = false;
      } else {
        keyError = "Copy your Anthropic API key, then try again.";
      }
    } catch {
      keyError = "Could not access the Anthropic API key in Keychain.";
    } finally {
      keyBusy = false;
    }
  }

  function confirmKey(action: "replace" | "remove"): void {
    keyAction = action;
    keyDialog?.showModal();
  }

  const incomplete = $derived(isLanguageChoiceIncomplete(draft));
  const startLabel = $derived.by(() => {
    const input = draft.input_language;
    const output = draft.output_language;
    if (draft.mode === "translate") {
      return incomplete ? "Translate" : `Translate ${input} into ${output}`;
    }
    if (draft.second_input_language !== null) {
      return `Talk · Replies in ${output}`;
    }
    const talk = input === "English" ? "Talk" : `Talk in ${input}`;
    return input === output ? talk : `${talk} · Replies in ${output}`;
  });
  // An answer for other languages says nothing about the chosen ones.
  const current = $derived(
    recognizer.language === draft.input_language &&
      recognizer.second ===
        (draft.mode === "converse" ? draft.second_input_language : null)
      ? recognizer
      : null,
  );
  const downloading = $derived(current?.status === "downloading");
  const offer = $derived(
    !incomplete && (current?.status === "missing" || current?.status === "downloading")
      ? current
      : null,
  );
  const needsAligner = $derived(
    draft.mode === "converse" && draft.show_captions && draft.highlight_spoken_words,
  );
  const alignerOffer = $derived(
    needsAligner && !incomplete && current?.status === "installed" &&
    (aligner?.status === "missing" || aligner?.status === "downloading")
      ? aligner : null,
  );
  const ready = $derived(
    current?.status === "installed" && (!needsAligner || aligner?.status === "installed"),
  );

  let updaterInstalling = $state(false);
  let talkBtn = $state<HTMLButtonElement>();
  let detailsEl: HTMLDetailsElement | undefined;
  let summaryEl: HTMLElement | undefined;
  let dialogEl: HTMLDialogElement | undefined;
  let pickerInputEl: HTMLInputElement | undefined;
  let resetDialogEl: HTMLDialogElement | undefined;
  let resetCancelBtn: HTMLButtonElement | undefined;
  let resetBtn: HTMLButtonElement | undefined;

  let activePresetField = $state<PresetField>("tts_model");
  let pickerTitle = $state("Speech model");
  let pickerPlaceholder = $state("");
  let pickerValue = $state("");
  let pickerChoices = $state<readonly string[]>([]);
  let localCheckpoints = $state<readonly TtsCheckpoint[]>([]);
  let showLocalGroup = $state(false);
  let localOllamaModels = $state<readonly string[]>([]);
  let ollamaUnreachableUrl = $state<string | null>(null);
  let ollamaLoaded = $state(false);
  let ollamaRequest = 0;
  let footerEl: HTMLElement | undefined;
  let wasDownloading = false;

  // Starting a transfer focuses Cancel; ending it focuses whatever replaced Cancel.
  $effect(() => {
    if (downloading === wasDownloading) {
      return;
    }
    wasDownloading = downloading;
    void tick().then(() => footerEl?.querySelector("button")?.focus());
  });

  export function focusTalk(): void {
    talkBtn?.focus();
  }

  function openResetDialog(): void {
    if (resetDialogEl && !resetDialogEl.open) {
      resetDialogEl.showModal();
    }
    resetCancelBtn?.focus();
  }

  async function confirmReset(): Promise<void> {
    resetDialogEl?.close();
    try {
      await onReset();
    } catch {
      // The reset handler reports its own failures through the Setup alert.
    }
    resetBtn?.focus();
  }

  function resetScrollOnBlur(event: FocusEvent): void {
    const target = event.currentTarget;
    if (target instanceof HTMLInputElement) {
      target.scrollLeft = 0;
    }
  }

  function handleDetailsToggle(): void {
    if (detailsEl?.open) {
      summaryEl?.scrollIntoView({ block: "start" });
    }
  }

  function openPresetPicker(field: PresetField): void {
    activePresetField = field;
    ollamaRequest += 1;
    if (field === "claude_model") {
      pickerTitle = "Claude model";
      pickerPlaceholder = "Type a model ID";
      pickerValue = draft.claude_model;
      pickerChoices = ["claude-sonnet-5-6", "claude-opus-5-6"];
      showLocalGroup = false;
    } else if (field === "ollama_model") {
      showLocalGroup = false;
      pickerTitle = "Ollama model";
      pickerPlaceholder = "Enter an Ollama model name";
      pickerValue = draft.ollama_model;
      pickerChoices = [];
      localOllamaModels = [];
      ollamaUnreachableUrl = null;
      ollamaLoaded = false;
      const request = ollamaRequest;
      const url = draft.ollama_url.trim();
      void listOllamaModels(url).then(
        (list) => {
          if (request === ollamaRequest) {
            localOllamaModels = list;
            ollamaLoaded = true;
          }
        },
        () => {
          if (request === ollamaRequest) {
            localOllamaModels = [];
            ollamaUnreachableUrl = url;
            ollamaLoaded = true;
          }
        },
      );
    } else if (field === "tts_model") {
      pickerTitle = "Speech model";
      pickerPlaceholder = "Enter a model preset or path";
      pickerValue = draft.tts_model;
      pickerChoices = TTS_MODEL_PRESETS;
      showLocalGroup = true;
      localCheckpoints = [];
      void listTtsCheckpoints().then(
        (list) => {
          if (activePresetField === "tts_model") {
            localCheckpoints = list;
          }
        },
        () => {
          localCheckpoints = [];
        },
      );
    } else {
      showLocalGroup = false;
      pickerTitle = "Speaker";
      pickerPlaceholder = "Model default";
      pickerValue = draft.tts_voice;
      pickerChoices = TTS_VOICE_PRESETS;
    }
    if (dialogEl && !dialogEl.open) {
      dialogEl.showModal();
    }
    pickerInputEl?.focus();
    pickerInputEl?.select();
  }

  function applyPresetValue(): void {
    const trimmed = pickerValue.trim();
    if (activePresetField === "claude_model") {
      if (trimmed === "") return;
      draft.claude_model = pickerValue;
      refusedModel = null;
    } else if (activePresetField === "tts_model") {
      draft.tts_model = trimmed;
    } else if (activePresetField === "ollama_model") {
      draft.ollama_model = trimmed;
    } else {
      draft.tts_voice = trimmed;
    }
    dialogEl?.close();
  }

  function selectPresetChoice(choice: string): void {
    pickerValue = choice;
    applyPresetValue();
  }

  function handlePickerKeydown(event: KeyboardEvent): void {
    if (event.key === "Enter") {
      event.preventDefault();
      applyPresetValue();
    }
  }

  function pickPathOptionsFor(field: PathField): PickPathOptions {
    switch (field) {
      case "workspace":
      case "log_dir":
        return { directory: true };
      case "context_file":
        return { directory: false };
      case "vocab_path":
      case "mcp_config":
        return {
          directory: false,
          filters: [{ name: "JSON", extensions: ["json"] }],
        };
      case "session_db":
        return {
          directory: false,
          filters: [{ name: "SQLite", extensions: ["db", "sqlite", "sqlite3"] }],
        };
    }
  }

  async function choosePath(field: PathField): Promise<void> {
    onError(null);
    try {
      const selected = await pickPath(pickPathOptionsFor(field));
      if (selected === null) {
        return;
      }
      draft[field] = selected;
    } catch (err) {
      const message =
        typeof err === "string" && err.trim().length > 0
          ? err
          : err instanceof Error && err.message.trim().length > 0
            ? err.message
            : typeof err === "object" &&
                err !== null &&
                "message" in err &&
                typeof err.message === "string" &&
                err.message.trim().length > 0
              ? err.message
              : "Failed to choose path.";
      onError(message);
    }
  }

  function failValidation(message: string, openAdvanced: boolean): void {
    if (openAdvanced) {
      draft.advanced_open = true;
    }
    onError(message);
  }

  function handleSubmit(event: SubmitEvent): void {
    event.preventDefault();
    if (!canTalk || incomplete || !ready || claudeBlocked) {
      return;
    }
    onError(null);
    const result = draftToSettings(
      draft,
      defaultLogDir,
      lastMcpServers,
      completeLanguageChoice(draft),
    );
    if (!result.ok) {
      failValidation(result.error, result.openAdvanced);
      return;
    }
    onSubmit(result.settings);
  }
</script>

<form class="setup-form" novalidate onsubmit={handleSubmit}>
  <section class="setup-fields" aria-label="Voice agent setup" inert={downloading}>
    <LanguageFields
      bind:mode={draft.mode}
      bind:inputLanguage={draft.input_language}
      bind:secondLanguage={draft.second_input_language}
      bind:outputLanguage={draft.output_language}
      bind:pauseMs={draft.end_of_turn_pause_ms}
      onModeChange={() => onError(null)}
    />

    <fieldset>
      <h2>Voice</h2>

      <div class="field-row">
        <label for="tts-model">Speech model</label>
        <div class="pair">
          <input
            id="tts-model"
            name="tts-model"
            type="text"
            bind:value={draft.tts_model}
            title={draft.tts_model}
            onblur={resetScrollOnBlur}
            required
          />
          <button
            type="button"
            aria-label="Choose speech model"
            onclick={() => openPresetPicker("tts_model")}
          >
            Choose…
          </button>
          <span class="basename" aria-hidden="true">
            {pathBasename(draft.tts_model)}
          </span>
        </div>
      </div>

      <div class="field-row">
        <label for="tts-voice">Speaker</label>
        <div class="pair">
          <input
            id="tts-voice"
            name="tts-voice"
            type="text"
            bind:value={draft.tts_voice}
            placeholder="Model default"
            title={draft.tts_voice}
            onblur={resetScrollOnBlur}
          />
          <button
            type="button"
            aria-label="Choose speaker"
            onclick={() => openPresetPicker("tts_voice")}
          >
            Choose…
          </button>
          <span class="basename" aria-hidden="true">
            {pathBasename(draft.tts_voice)}
          </span>
        </div>
      </div>

      <div class="field-row">
        <label for="tts-instruct">Voice direction</label>
        <textarea
          id="tts-instruct"
          name="tts-instruct"
          bind:value={draft.tts_instruct}
          placeholder="Use the speaker’s natural delivery"
        ></textarea>
      </div>
      <label class="switch">
        <input type="checkbox" bind:checked={draft.show_captions} />
        <span>Show captions</span>
      </label>
      {#if draft.show_captions}
        <label class="switch">
          <input type="checkbox" bind:checked={draft.highlight_spoken_words} />
          <span>Highlight words as they’re spoken</span>
        </label>
        <label class="switch">
          <input type="checkbox" bind:checked={draft.show_furigana} />
          <span>Show furigana</span>
        </label>
      {/if}
    </fieldset>

    <fieldset>
      <h2 id={draft.mode === "translate" ? "translation-heading" : "conversation-heading"}>{draft.mode === "translate" ? "Translation" : "Conversation"}</h2>

      {#if draft.mode === "converse"}
        <div class="field-row">
          <span id="provider-label">Provider</span>
          <div class="levels" role="radiogroup" aria-labelledby="provider-label">
            <label><input type="radio" name="provider" value="ollama" bind:group={draft.provider} />Ollama</label>
            <label><input type="radio" name="provider" value="claude" bind:group={draft.provider} />Claude</label>
          </div>
        </div>
      {/if}

      {#if usingClaude}
        <div class="field-row">
          <label for="claude-model">Claude model</label>
          <div>
            <div class="pair">
              <input id="claude-model" type="text" placeholder="Type a model ID"
                bind:this={claudeModel} bind:value={draft.claude_model}
                oninput={() => { refusedModel = null; }}
                aria-describedby={refusedModel === draft.claude_model ? "model-error" : undefined} />
              <button type="button" aria-label="Choose Claude model" onclick={() => openPresetPicker("claude_model")}>Choose…</button>
            </div>
            {#if refusedModel === draft.claude_model}
              <p class="key-error" id="model-error" role="alert">Anthropic doesn’t recognize this model ID. Check it or choose another.</p>
            {/if}
          </div>
        </div>
        <div class="field-row">
          <span id="effort-label">Effort</span>
          <div class="levels" role="radiogroup" aria-labelledby="effort-label">
            {#each efforts as effort (effort)}
              <label><input type="radio" name="effort" value={effort} bind:group={draft.effort} />{effort[0].toUpperCase() + effort.slice(1)}</label>
            {/each}
          </div>
        </div>
        <div class="field-row" bind:this={keyRow} tabindex="-1" role="group" aria-labelledby="key-label">
          <span id="key-label">Anthropic API key</span>
          <div class="key-controls">
            {#if keySaved}
              <div class="pair key-actions">
                <span class="key-state"><span aria-hidden="true">✓</span> Saved in Keychain</span>
                <button type="button" disabled={keyBusy} onclick={() => confirmKey("replace")}>Replace…</button>
                <button type="button" disabled={keyBusy} onclick={() => confirmKey("remove")}>Remove…</button>
              </div>
            {:else}
              <div class="pair key-actions">
                <button type="button" disabled={keyBusy} onclick={() => void changeKey("paste")}>Paste API key</button>
                <span class="key-note">Saves directly to this Mac’s Keychain.</span>
              </div>
            {/if}
            {#if keyError}
              <p class="key-error" role="alert">{keyError}</p>
            {/if}
            {#if keyRefused}
              <p class="key-error" role="alert">Anthropic rejected the API key. Replace it or switch to Ollama.</p>
            {/if}
          </div>
        </div>
      {:else}
      <div class="field-row">
        <label for="ollama-model">Ollama model</label>
        <div class="pair">
          <input
            id="ollama-model"
            name="ollama-model"
            type="text"
            bind:value={draft.ollama_model}
            title={draft.ollama_model}
            onblur={resetScrollOnBlur}
            required
          />
          <button
            type="button"
            aria-label="Choose Ollama model"
            onclick={() => openPresetPicker("ollama_model")}
          >
            Choose…
          </button>
        </div>
      </div>

      <div class="field-row">
        <span id="thinking-label">Thinking</span>
        <div class="levels" role="radiogroup" aria-labelledby="thinking-label">
          {#each THINK_OPTIONS as option (option.value)}
            <label>
              <input
                type="radio"
                name="think"
                value={option.value}
                bind:group={draft.think}
              />
              {option.label}
            </label>
          {/each}
        </div>
      </div>

      {/if}

      {#if draft.mode === "converse"}
        <div class="field-row">
          <label for="workspace">Workspace</label>
          <div class="pair">
            <input
              id="workspace"
              name="workspace"
              type="text"
              bind:value={draft.workspace}
              placeholder="Home folder"
              title={draft.workspace}
              disabled={draft.no_workspace}
              onblur={resetScrollOnBlur}
            />
            <button
              type="button"
              aria-label="Choose workspace"
              disabled={draft.no_workspace}
              onclick={() => void choosePath("workspace")}
            >
              Choose…
            </button>
            <span class="basename" aria-hidden="true">
              {pathBasename(draft.workspace)}
            </span>
          </div>
        </div>

        <label class="switch">
          <input
            id="tools"
            type="checkbox"
            checked={!draft.no_workspace}
            onchange={(event) => {
              draft.no_workspace = !event.currentTarget.checked;
            }}
          />
          Allow read-only workspace tools
        </label>

        <div class="field-row">
          <label for="context-file">Context file</label>
          <div class="pair">
            <input
              id="context-file"
              name="context-file"
              type="text"
              bind:value={draft.context_file}
              placeholder="AGENTS.md in the workspace"
              title={draft.context_file}
              onblur={resetScrollOnBlur}
            />
            <button
              type="button"
              aria-label="Choose context file"
              onclick={() => void choosePath("context_file")}
            >
              Choose…
            </button>
            <span class="basename" aria-hidden="true">
              {pathBasename(draft.context_file)}
            </span>
          </div>
        </div>
      {/if}

      <div class="field-row">
        <span id="flame-color-label">Flame color</span>
        <div
          class="swatches"
          role="radiogroup"
          aria-labelledby="flame-color-label"
        >
          {#each FLAME_COLORS as option (option.value)}
            <label>
              <input
                type="radio"
                name="flame-color"
                value={option.value}
                bind:group={draft.flame_color}
              />
              <i style:background={option.gradient}></i>
              {option.label}
            </label>
          {/each}
        </div>
      </div>
    </fieldset>

    <div class="advanced">
    <details
      bind:this={detailsEl}
      bind:open={draft.advanced_open}
      ontoggle={handleDetailsToggle}
    >
      <summary bind:this={summaryEl}>Advanced</summary>

      <fieldset>
        {#if draft.mode === "converse"}
          <div class="field-row">
            <label for="system-prompt">System prompt</label>
            <textarea
              id="system-prompt"
              name="system-prompt"
              bind:value={draft.system_prompt}
              placeholder="Use the built-in voice prompt"
            ></textarea>
          </div>
        {/if}

        {#if !usingClaude}
        <div class="field-row">
          <label for="num-ctx">Context window</label>
          <input
            id="num-ctx"
            name="num-ctx"
            type="text"
            inputmode="numeric"
            bind:value={draft.num_ctx}
            placeholder="Automatic"
          />
        </div>

        <div class="field-row">
          <label for="ollama-url">Ollama URL</label>
          <input
            id="ollama-url"
            name="ollama-url"
            type="url"
            bind:value={draft.ollama_url}
            required
          />
        </div>

        {/if}

        <div class="field-row">
          <label for="vocab">Vocabulary</label>
          <div class="pair">
            <input
              id="vocab"
              name="vocab"
              type="text"
              bind:value={draft.vocab_path}
              placeholder="Default vocabulary"
              title={draft.vocab_path}
              onblur={resetScrollOnBlur}
            />
            <button
              type="button"
              aria-label="Choose vocabulary"
              onclick={() => void choosePath("vocab_path")}
            >
              Choose…
            </button>
            <span class="basename" aria-hidden="true">
              {pathBasename(draft.vocab_path)}
            </span>
          </div>
        </div>

        {#if draft.mode === "converse"}
          <div class="field-row">
            <label for="mcp-config">MCP config</label>
            <div class="pair">
              <input
                id="mcp-config"
                name="mcp-config"
                type="text"
                bind:value={draft.mcp_config}
                placeholder="Path to JSON file"
                title={draft.mcp_config}
                onblur={resetScrollOnBlur}
              />
              <button
                type="button"
                aria-label="Choose mcp config"
                onclick={() => void choosePath("mcp_config")}
              >
                Choose…
              </button>
              <span class="basename" aria-hidden="true">
                {pathBasename(draft.mcp_config)}
              </span>
            </div>
          </div>

          <div class="field-row">
            <label for="mcp">MCP servers</label>
            <textarea
              id="mcp"
              name="mcp"
              bind:value={draft.mcp_servers}
              placeholder="One name=https://host/path per line"
            ></textarea>
          </div>
        {/if}

      </fieldset>

      <fieldset>
        <h2>Session</h2>

        <label class="switch">
          <input
            id="logs"
            type="checkbox"
            checked={!draft.no_log}
            onchange={(event) => {
              draft.no_log = !event.currentTarget.checked;
            }}
          />
          Save session logs and microphone audio
        </label>

        <div class="field-row">
          <label for="log-dir">Log folder</label>
          <div class="pair">
            <input
              id="log-dir"
              name="log-dir"
              type="text"
              bind:value={draft.log_dir}
              placeholder="Default sessions folder"
              title={draft.log_dir}
              disabled={draft.no_log}
              onblur={resetScrollOnBlur}
            />
            <button
              type="button"
              aria-label="Choose log folder"
              disabled={draft.no_log}
              onclick={() => void choosePath("log_dir")}
            >
              Choose…
            </button>
            <span class="basename" aria-hidden="true">
              {pathBasename(draft.log_dir)}
            </span>
          </div>
        </div>

        <div class="field-row">
          <label for="session-db">Session database</label>
          <div class="pair">
            <input
              id="session-db"
              name="session-db"
              type="text"
              bind:value={draft.session_db}
              placeholder={draft.no_log ? "In memory" : "talos.db in session folder"}
              title={draft.session_db}
              onblur={resetScrollOnBlur}
            />
            <button
              type="button"
              aria-label="Choose session database"
              onclick={() => void choosePath("session_db")}
            >
              Choose…
            </button>
            <span class="basename" aria-hidden="true">
              {pathBasename(draft.session_db)}
            </span>
          </div>
        </div>

        <div class="field-row">
          <label for="session-id">Session ID</label>
          <input
            id="session-id"
            name="session-id"
            type="text"
            bind:value={draft.session_id}
            required
          />
        </div>
      </fieldset>

      <UpdatesSection oninstalling={(installing) => (updaterInstalling = installing)} />
    </details>
    <div class="advanced-actions">
      {#if resetStatus}
        <span class="reset-status" role="status">Restored the default settings.</span>
      {/if}
      <button
        bind:this={resetBtn}
        type="button"
        class="text-button"
        onclick={openResetDialog}
      >
        Reset to defaults
      </button>
    </div>
    </div>
  </section>

  {#if errorMessage !== null}
    <div class="setup-alert" role="alert">{errorMessage}</div>
  {/if}

  <footer bind:this={footerEl} class="setup-footer">
    {#if offer !== null}
      <RecognizerDownload
        download={offer}
        languages={offer}
        disabled={updaterInstalling}
        {onDownload}
        onCancel={onCancelDownload}
      />
    {:else if alignerOffer !== null}
      <RecognizerDownload
        download={alignerOffer}
        disabled={updaterInstalling}
        onDownload={onDownloadAligner}
        onCancel={onCancelAligner}
      />
    {:else}
      <button
        bind:this={talkBtn}
        type="submit"
        disabled={!canTalk || updaterInstalling || incomplete || !ready || claudeBlocked}
      >
        {startLabel}
      </button>
    {/if}
  </footer>
</form>

<dialog
  bind:this={dialogEl}
  class="picker-dialog"
  aria-labelledby="picker-title"
>
  <h2 id="picker-title">{pickerTitle}</h2>
  <input
    bind:this={pickerInputEl}
    id="picker-path"
    type="text"
    aria-labelledby="picker-title"
    placeholder={pickerPlaceholder}
    bind:value={pickerValue}
    onkeydown={handlePickerKeydown}
  />
  <div class="choices">
    {#if showLocalGroup}
      <p class="choice-group" id="picker-group-local">On this Mac</p>
      {#each localCheckpoints as checkpoint (checkpoint.path)}
        <button
          type="button"
          class:selected={checkpoint.path === pickerValue.trim()}
          title={checkpoint.path}
          onclick={() => selectPresetChoice(checkpoint.path)}
        >
          {checkpoint.name}
        </button>
      {:else}
        <p class="choice-hint">
          No checkpoints yet. Put a Qwen3-TTS checkpoint folder in
          <code>~/.local/share/voice-agent-poc/models</code> and it appears here.
        </p>
      {/each}
      <p class="choice-group" id="picker-group-presets">Presets</p>
    {/if}
    {#if activePresetField === "ollama_model"}
      <p class="choice-group" id="picker-group-local">On this Mac</p>
      {#if ollamaUnreachableUrl !== null}
        <p class="choice-hint">Ollama isn't running at {ollamaUnreachableUrl}.</p>
      {:else}
        {#each localOllamaModels as model (model)}
          <button
            type="button"
            class:selected={model === pickerValue.trim()}
            onclick={() => selectPresetChoice(model)}
          >
            {model}
          </button>
        {:else}
          {#if ollamaLoaded}
            <p class="choice-hint">No chat models found on this Mac.</p>
          {/if}
        {/each}
      {/if}
      <p class="choice-group" id="picker-group-cloud">Ollama Cloud</p>
      {#each OLLAMA_CLOUD_MODELS as model (model)}
        <button
          type="button"
          class:selected={model === pickerValue.trim()}
          onclick={() => selectPresetChoice(model)}
        >
          {model}
        </button>
      {/each}
    {/if}
    {#each pickerChoices as choice (choice)}
      <button
        type="button"
        class:selected={choice === pickerValue.trim()}
        onclick={() => selectPresetChoice(choice)}
      >
        {choice}
      </button>
    {/each}
  </div>
  <nav>
    <button type="button" onclick={() => dialogEl?.close()}>Cancel</button>
    <button type="button" onclick={applyPresetValue}>Use value</button>
  </nav>
</dialog>

<dialog
  bind:this={resetDialogEl}
  class="picker-dialog reset-dialog"
  aria-labelledby="reset-title"
>
  <h2 id="reset-title">Reset Setup to defaults?</h2>
  <p>
    Every Setup field, including Advanced, goes back to how Voice Agent shipped. Your speech model, system prompt and other changes will be cleared. Update settings stay as they are.
  </p>
  <nav>
    <button bind:this={resetCancelBtn} type="button" onclick={() => resetDialogEl?.close()}>Cancel</button>
    <button type="button" class="reset-confirm" onclick={() => void confirmReset()}>Reset</button>
  </nav>
</dialog>

<dialog class="picker-dialog reset-dialog" bind:this={keyDialog} aria-labelledby="key-dialog-title">
  <h2 id="key-dialog-title">{keyAction === "replace" ? "Replace" : "Remove"} the Anthropic API key?</h2>
  <p>{keyAction === "replace"
    ? "The key on your clipboard will replace the saved key in this Mac’s Keychain."
    : "You’ll need to paste a key again to use Claude on this Mac."}</p>
  <nav>
    <button type="button" onclick={() => keyDialog?.close()}>Cancel</button>
    <button class="reset-confirm" type="button" onclick={() => {
      keyDialog?.close();
      void changeKey(keyAction === "replace" ? "paste" : "remove");
    }}>{keyAction === "replace" ? "Paste and replace" : "Remove key"}</button>
  </nav>
</dialog>
