<script lang="ts">
  import { onMount, tick, untrack } from "svelte";
  import {
    cancelAlignerDownload,
    downloadAligner,
    alignerDownloadSize,
    cancelRecognizerDownload,
    hasAnthropicApiKey,
    defaultSettings,
    downloadRecognizer,
    recognizerDownloadSize,
    loadSettings,
    saveSettings,
    onFullscreenChange,
    onVoiceEnded,
    onVoiceLevel,
    onVoiceMcpUnavailable,
    onVoicePhrase,
    onVoiceWord,
    onVoiceState,
    startConversation,
    stopConversation,
  } from "./lib/bridge";
  import {
    DEFAULT_FLAME_COLOR,
    loadFlameColor,
    saveFlameColor,
  } from "./lib/flame-storage";
  import type { AlignerState, RecognizerState } from "./lib/recognizer";
  import SetupForm, {
    completeLanguageChoice,
    draftToSettings,
    isLanguageChoiceIncomplete,
    settingsToDraft,
    type LanguageChoice,
    type SetupDraft,
  } from "./lib/SetupForm.svelte";
  import McpNotice from "./lib/McpNotice.svelte";
  import Captions from "./lib/Captions.svelte";
  import SolarOrb from "./lib/SolarOrb.svelte";
  import type {
    LanguageName,
    McpServer,
    Settings,
    VoiceState,
    VoiceEndedReason,
    VoiceEndedPayload,
  } from "./lib/types";

  type Phase = "setup" | "starting" | "live" | "stopping";

  const VALID_VOICE_STATES = new Set<string>([
    "starting",
    "idle",
    "listening",
    "thinking",
    "speaking",
  ]);

  let phase = $state<Phase>("setup");
  let draft = $state<SetupDraft>({
    tts_model: "",
    tts_voice: "",
    tts_instruct: "",
    show_captions: false,
    highlight_spoken_words: false,
    show_furigana: false,
    provider: "ollama",
    claude_model: "",
    effort: "low",
    ollama_model: "",
    think: "off",
    workspace: "",
    no_workspace: false,
    context_file: "",
    flame_color: "indigo",
    system_prompt: "",
    num_ctx: "",
    ollama_url: "",
    vocab_path: "",
    mcp_config: "",
    mcp_servers: "",
    no_log: false,
    log_dir: "",
    session_db: "",
    session_id: "",
    advanced_open: false,
    mode: "converse",
    input_language: "English",
    second_input_language: null,
    output_language: "English",
    end_of_turn_pause_ms: 288,
  });
  // The list sent while Translate hides a malformed MCP servers field.
  let lastMcpServers = $state.raw<McpServer[]>([]);
  // The choice saved while Translate has no destination. Not state: nothing renders it.
  let lastChoice: LanguageChoice = {
    mode: "converse",
    input_language: "English",
    second_input_language: null,
    output_language: "English",
  };
  let recognizer = $state.raw<RecognizerState>({
    language: "English",
    second: null,
    status: "checking",
  });
  // Every check, download and cancel takes a new number, so late answers are ignored.
  let recognizerAttempt = 0;
  let aligner = $state.raw<AlignerState | null>(null);
  let alignerAttempt = 0;
  const highlightEnabled = $derived(
    draft.mode === "converse" && draft.show_captions && draft.highlight_spoken_words,
  );
  let defaultLogDir = $state("");
  let resetStatus = $state(false);
  let resetSnapshot = "";
  let hydrated = $state(false);
  let lastSavedJson: string | null = null;
  let listenersReady = $state(false);
  let errorMessage = $state<string | null>(null);
  let fullscreen = $state(false);
  let mcpUnavailable = $state<string[] | null>(null);
  let mcpWarningDismissed = $state(false);
  let captions: Captions | undefined = $state();
  let voiceState = $state<VoiceState>("idle");
  let speakerRms = $state(0);
  let failingError = $state<VoiceEndedPayload | null>(null);
  let keySaved = $state(false);
  let keyRefused = $state(false);
  let refusedModel = $state<string | null>(null);

  let setupFormRef = $state<SetupForm | undefined>(undefined);
  let active = true;
  let startAttemptSeq = 0;
  let activeAttemptId: number | null = null;

  const isLiveView = $derived(phase === "live" || phase === "stopping");
  const canTalk = $derived(hydrated && listenersReady && phase === "setup");
  const inputLanguage = $derived(draft.input_language);
  // Translate keeps the second language but does not use it.
  const secondLanguage = $derived(
    draft.mode === "converse" ? draft.second_input_language : null,
  );

  function toErrorMessage(err: unknown, fallback: string): string {
    if (typeof err === "string" && err.trim().length > 0) {
      return err;
    }
    if (err instanceof Error && err.message.trim().length > 0) {
      return err.message;
    }
    if (
      typeof err === "object" &&
      err !== null &&
      "message" in err &&
      typeof err.message === "string" &&
      err.message.trim().length > 0
    ) {
      return err.message;
    }
    return fallback;
  }

  async function returnToSetup(nextError: string | null, reason?: VoiceEndedReason): Promise<void> {
    mcpUnavailable = null;
    mcpWarningDismissed = false;
    activeAttemptId = null;
    failingError = null;
    phase = "setup";
    voiceState = "idle";
    speakerRms = 0;
    if (reason === "auth_refused") {
      keyRefused = true;
    } else if (reason === "unknown_model") {
      refusedModel = draft.claude_model;
    } else if (nextError !== null) {
      errorMessage = nextError;
    }
    await tick();
    if (active && phase === "setup") {
      if (reason) setupFormRef?.focusProviderError(reason);
      else setupFormRef?.focusTalk();
    }
  }

  async function handleSubmit(settings: Settings): Promise<void> {
    if (phase !== "setup" || !hydrated || !listenersReady) {
      return;
    }
    const attemptId = ++startAttemptSeq;
    activeAttemptId = attemptId;
    mcpUnavailable = null;
    mcpWarningDismissed = false;
    phase = "starting";
    errorMessage = null;
    voiceState = "starting";
    speakerRms = 0;

    try {
      await startConversation(settings);
      if (active && phase === "starting" && activeAttemptId === attemptId) {
        activeAttemptId = null;
        phase = "live";
      }
    } catch (err) {
      if (active && phase === "starting" && activeAttemptId === attemptId) {
        await returnToSetup(toErrorMessage(err, "Failed to start conversation."));
      }
    }
  }

  async function handleStop(): Promise<void> {
    if (phase !== "live") {
      return;
    }
    captions?.clear();
    phase = "stopping";
    errorMessage = null;
    let stopError: string | null = null;
    try {
      await stopConversation();
    } catch (err) {
      stopError = toErrorMessage(err, "Failed to stop conversation.");
    } finally {
      if (active && phase === "stopping") {
        await returnToSetup(stopError);
      }
    }
  }

  async function checkRecognizer(
    language: LanguageName,
    second: LanguageName | null,
  ): Promise<void> {
    const attempt = ++recognizerAttempt;
    recognizer = { language, second, status: "checking" };
    try {
      const bytes = await recognizerDownloadSize(language, second);
      if (attempt === recognizerAttempt) {
        recognizer =
          bytes === null
            ? { language, second, status: "installed" }
            : { language, second, status: "missing", bytes, failed: false };
      }
    } catch (err) {
      if (attempt === recognizerAttempt) {
        // The engine still refuses to start without its recognizer.
        recognizer = { language, second, status: "installed" };
        errorMessage = toErrorMessage(err, "Failed to check speech recognition.");
      }
    }
  }

  async function handleDownload(): Promise<void> {
    if (recognizer.status !== "missing") {
      return;
    }
    const { language, second, bytes } = recognizer;
    const attempt = ++recognizerAttempt;
    recognizer = { language, second, status: "downloading", bytes, percent: 0 };
    try {
      const result = await downloadRecognizer(language, second, (percent) => {
        if (attempt === recognizerAttempt) {
          recognizer = { language, second, status: "downloading", bytes, percent };
        }
      });
      if (attempt === recognizerAttempt) {
        recognizer =
          result === "installed"
            ? { language, second, status: "installed" }
            : { language, second, status: "missing", bytes, failed: false };
      }
    } catch {
      // The bridge logged the reason; the design's failure text does not show it.
      if (attempt === recognizerAttempt) {
        recognizer = { language, second, status: "missing", bytes, failed: true };
      }
    }
  }

  function handleCancelDownload(): void {
    if (recognizer.status !== "downloading") {
      return;
    }
    const { language, second, bytes } = recognizer;
    recognizerAttempt += 1;
    recognizer = { language, second, status: "missing", bytes, failed: false };
    cancelRecognizerDownload().catch(() => {
      // Already logged by the bridge.
    });
  }

  $effect(() => {
    const language = inputLanguage;
    const second = secondLanguage;
    if (hydrated) {
      untrack(() => void checkRecognizer(language, second));
    }
  });

  function cancelAligner(): void {
    if (aligner?.status !== "downloading") return;
    void cancelAlignerDownload().catch((err) => {
      errorMessage = toErrorMessage(err, "Couldn’t cancel the word timing download.");
    });
  }

  async function checkAligner(failed = false): Promise<void> {
    const attempt = ++alignerAttempt;
    aligner = { status: "checking" };
    try {
      const bytes = await alignerDownloadSize();
      if (attempt === alignerAttempt) {
        aligner = bytes === null
          ? { status: "installed" }
          : { status: "missing", bytes, failed };
      }
    } catch (err) {
      if (attempt === alignerAttempt) {
        errorMessage = toErrorMessage(err, "Couldn’t check word timing.");
      }
    }
  }

  async function handleDownloadAligner(): Promise<void> {
    if (!highlightEnabled || aligner?.status !== "missing") return;
    const { bytes } = aligner;
    const attempt = ++alignerAttempt;
    aligner = { status: "downloading", bytes, percent: 0 };
    try {
      const result = await downloadAligner(bytes, (percent) => {
        if (attempt === alignerAttempt) aligner = { status: "downloading", bytes, percent };
      });
      if (attempt === alignerAttempt) {
        if (result === "installed") aligner = { status: "installed" };
        else await checkAligner();
      }
    } catch {
      if (attempt === alignerAttempt) await checkAligner(true);
    }
  }

  const checkWordTiming = $derived(
    hydrated && highlightEnabled && recognizer.status === "installed" &&
      recognizer.language === inputLanguage && recognizer.second === secondLanguage,
  );
  $effect(() => {
    if (!checkWordTiming) return;
    untrack(() => void checkAligner());
    return () => {
      cancelAligner();
      alignerAttempt += 1;
      aligner = null;
    };
  });

  function editableDraftJson(value: SetupDraft): string {
    return JSON.stringify({ ...$state.snapshot(value), advanced_open: false });
  }

  async function handleReset(): Promise<void> {
    try {
      const defaults = await defaultSettings();
      defaultLogDir = defaults.log_dir;
      draft = {
        ...settingsToDraft(defaults),
        flame_color: DEFAULT_FLAME_COLOR,
        advanced_open: draft.advanced_open,
      };
      resetSnapshot = editableDraftJson(draft);
      resetStatus = true;
      lastMcpServers = defaults.mcp_servers;
      lastChoice = completeLanguageChoice(draft);
      const result = draftToSettings(draft, defaultLogDir, lastMcpServers, lastChoice);
      if (result.ok) {
        lastSavedJson = JSON.stringify(result.settings);
        saveSettings(result.settings).catch(() => {
          // A failed save is already logged by the bridge; retry on the next change.
          lastSavedJson = null;
        });
      }
    } catch (err) {
      errorMessage = toErrorMessage(err, "Failed to reset settings.");
    }
  }

  // The status clears on the next edit to any Setup field (opening Advanced is not an edit).
  $effect(() => {
    const current = editableDraftJson(draft);
    if (resetStatus && current !== resetSnapshot) {
      resetStatus = false;
    }
  });

  function handleKeydown(event: KeyboardEvent): void {
    if (event.repeat || event.key !== "Escape") {
      return;
    }
    if (document.querySelector("dialog[open]") !== null) {
      return;
    }
    if (phase === "live" && failingError === null) {
      event.preventDefault();
      void handleStop();
    }
  }

  $effect(() => {
    if (!hydrated) {
      return;
    }
    saveFlameColor(draft.flame_color);
  });

  // Debounced autosave: re-runs on any draft change, skips invalid drafts and unchanged values.
  $effect(() => {
    if (!hydrated) {
      return;
    }
    // Untracked because this effect also writes the list.
    const result = draftToSettings(
      draft,
      defaultLogDir,
      untrack(() => lastMcpServers),
      lastChoice,
    );
    if (!result.ok) {
      return;
    }
    if (draft.mode === "converse") {
      lastMcpServers = result.settings.mcp_servers;
    }
    if (!isLanguageChoiceIncomplete(draft)) {
      lastChoice = completeLanguageChoice(draft);
    }
    const json = JSON.stringify(result.settings);
    if (json === lastSavedJson) {
      return;
    }
    const timer = setTimeout(() => {
      lastSavedJson = json;
      saveSettings(result.settings).catch(() => {
        // A failed save is already logged by the bridge; retry on the next change.
        lastSavedJson = null;
      });
    }, 500);
    return () => clearTimeout(timer);
  });

  onMount(() => {
    active = true;
    const unlisteners: Array<() => void> = [];

    const registerListeners = async (): Promise<void> => {
      let failed = false;
      const disposeAll = (): void => {
        for (const unlisten of unlisteners.splice(0)) {
          unlisten();
        }
      };

      const registerOne = async (
        promise: Promise<() => void>,
      ): Promise<void> => {
        const unlisten = await promise;
        if (!active || failed) {
          unlisten();
          return;
        }
        unlisteners.push(unlisten);
      };

      const settled = await Promise.allSettled([
        registerOne(
          onVoiceState((payload) => {
            if (!payload || !VALID_VOICE_STATES.has(payload.state)) {
              console.warn("[voice-agent] ignoring unknown voice state");
              return;
            }
            const nextState = payload.state;
            captions?.transition(voiceState, nextState);
            voiceState = nextState;
            if (nextState !== "speaking") {
              speakerRms = 0;
            }
          }),
        ),
        registerOne(
          onVoiceMcpUnavailable(({ servers }) => {
            if ((phase === "starting" || phase === "live") && draft.mode === "converse") {
              mcpUnavailable ??= servers;
            }
          }),
        ),
        registerOne(
          onVoicePhrase((payload) => {
            if (phase === "live") {
              captions?.append(payload);
            }
          }),
        ),
        registerOne(
          onVoiceWord((payload) => {
            if (phase === "live" && voiceState === "speaking") captions?.highlightWord(payload);
          }),
        ),
        registerOne(
          onVoiceLevel((payload) => {
            if (
              !payload ||
              (payload.source !== "mic" && payload.source !== "speaker")
            ) {
              console.warn("[voice-agent] ignoring invalid voice level source");
              return;
            }
            if (
              typeof payload.rms !== "number" ||
              !Number.isFinite(payload.rms) ||
              payload.rms < 0
            ) {
              console.warn("[voice-agent] sanitizing invalid voice level rms");
              if (payload.source === "speaker" && voiceState === "speaking") {
                speakerRms = 0;
              }
              return;
            }
            if (payload.source === "speaker" && voiceState === "speaking") {
              speakerRms = payload.rms;
            }
          }),
        ),
        registerOne(
          onVoiceEnded((payload) => {
            if (phase !== "starting" && phase !== "live") {
              return;
            }
            const endedError =
              payload && typeof payload.error === "string" && payload.error.length > 0
                ? payload.error
                : null;
            if (
              endedError !== null &&
              phase === "live" &&
              voiceState === "starting"
            ) {
              failingError ??= payload;
              return;
            }
            void returnToSetup(endedError, payload.reason);
          }),
        ),
        registerOne(
          onFullscreenChange((value) => {
            fullscreen = Boolean(value);
          }),
        ),
      ]);

      const rejected = settled.find(
        (result): result is PromiseRejectedResult => result.status === "rejected",
      );
      if (rejected) {
        failed = true;
        disposeAll();
        if (active) {
          errorMessage = toErrorMessage(
            rejected.reason,
            "Failed to subscribe to voice events.",
          );
        }
        return;
      }

      if (!active) {
        disposeAll();
        return;
      }

      listenersReady = true;
    };

    const hydrateDefaults = async (): Promise<void> => {
      try {
        const [defaults, loaded] = await Promise.all([
          defaultSettings(),
          loadSettings(),
        ]);
        if (!active) {
          return;
        }
        defaultLogDir = defaults.log_dir;
        draft = { ...settingsToDraft(loaded), flame_color: loadFlameColor() };
        lastMcpServers = loaded.mcp_servers;
        lastChoice = completeLanguageChoice(draft);
        const initial = draftToSettings(draft, defaultLogDir, lastMcpServers, lastChoice);
        lastSavedJson = initial.ok ? JSON.stringify(initial.settings) : null;
        hydrated = true;
      } catch (err) {
        if (active) {
          errorMessage = toErrorMessage(
            err,
            "Failed to load default settings.",
          );
        }
      }
    };

    void registerListeners();
    void hydrateDefaults();
    void hasAnthropicApiKey().then((saved) => {
      if (active) keySaved = saved;
    }).catch(() => {
      if (active) errorMessage = "Could not access the Anthropic API key in Keychain.";
    });

    return () => {
      active = false;
      for (const unlisten of unlisteners) {
        unlisten();
      }
    };
  });
</script>

<svelte:window onkeydown={handleKeydown} />

<div
  class="app-shell"
  class:live={isLiveView}
  class:fullscreen
  data-fullscreen={fullscreen ? "true" : "false"}
>
  <header class="drag-band" data-tauri-drag-region></header>

  <main class="viewport">
    <h1 class="sr-only">Voice Agent</h1>

    {#if isLiveView}
      <SolarOrb
        {voiceState}
        {speakerRms}
        flameColor={draft.flame_color}
        failing={failingError !== null}
        onFaded={() => {
          const pending = failingError;
          if (pending !== null && phase === "live") {
            void returnToSetup(pending.error, pending.reason);
          }
        }}
      />
      {#if draft.show_captions}
        <Captions bind:this={captions} showFurigana={draft.show_furigana} flameColor={draft.flame_color} {highlightEnabled} />
      {/if}
      {#if draft.mode === "converse" && mcpUnavailable !== null && !mcpWarningDismissed}
        <McpNotice servers={mcpUnavailable} onDismiss={() => { mcpWarningDismissed = true; }} />
      {/if}
    {:else}
      <SetupForm
        bind:this={setupFormRef}
        bind:draft
        {defaultLogDir}
        {lastMcpServers}
        {recognizer}
        {aligner}
        onDownloadAligner={() => void handleDownloadAligner()}
        onCancelAligner={cancelAligner}
        onDownload={() => void handleDownload()}
        onCancelDownload={handleCancelDownload}
        {canTalk}
        bind:keySaved
        bind:keyRefused
        bind:refusedModel
        {errorMessage}
        {resetStatus}
        onReset={handleReset}
        onSubmit={(settings) => void handleSubmit(settings)}
        onError={(msg) => {
          errorMessage = msg;
        }}
      />
    {/if}
  </main>
</div>
