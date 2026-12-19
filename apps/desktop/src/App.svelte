<script lang="ts">
  import { onMount } from "svelte";
  import {
    defaultSettings,
    onFullscreenChange,
    onVoiceEnded,
    onVoiceLevel,
    onVoiceState,
    pickPath,
    startConversation,
    stopConversation,
  } from "./lib/bridge";
  import type {
    PickPathOptions,
    Settings,
    VoiceEndedPayload,
    VoiceLevelPayload,
    VoiceState,
  } from "./lib/types";

  let settings = $state<Settings | null>(null);
  let voiceState = $state<VoiceState>("idle");
  let lastLevel = $state<VoiceLevelPayload | null>(null);
  let lastEnded = $state<VoiceEndedPayload | null>(null);
  let fullscreen = $state(false);
  let lastPickedPath = $state<string | null>(null);
  let actionStatus = $state("ready");
  let actionError = $state<string | null>(null);

  let canvasEl: HTMLCanvasElement | undefined;
  let webgl2Status = $state("pending");

  async function handleStart(): Promise<void> {
    if (!settings) {
      return;
    }
    actionError = null;
    try {
      await startConversation(settings);
      actionStatus = "started";
    } catch (err) {
      actionError = err instanceof Error ? err.message : "start failed";
      actionStatus = "start-error";
    }
  }

  async function handleStop(): Promise<void> {
    actionError = null;
    try {
      await stopConversation();
      actionStatus = "stopped";
    } catch (err) {
      actionError = err instanceof Error ? err.message : "stop failed";
      actionStatus = "stop-error";
    }
  }

  async function handlePick(options: PickPathOptions): Promise<void> {
    actionError = null;
    try {
      lastPickedPath = await pickPath(options);
      actionStatus = lastPickedPath === null ? "pick-cancelled" : "picked";
    } catch (err) {
      actionError = err instanceof Error ? err.message : "pick failed";
      actionStatus = "pick-error";
    }
  }

  onMount(() => {
    let active = true;
    const unlisteners: Array<() => void> = [];

    const register = (promise: Promise<() => void>): void => {
      promise
        .then((unlisten) => {
          if (active) {
            unlisteners.push(unlisten);
          } else {
            unlisten();
          }
        })
        .catch((err) => {
          if (active) {
            actionError = err instanceof Error ? err.message : "subscribe failed";
          }
        });
    };

    defaultSettings()
      .then((loaded) => {
        if (active) {
          settings = loaded;
        }
      })
      .catch((err) => {
        if (active) {
          actionError =
            err instanceof Error ? err.message : "failed to load defaults";
        }
      });

    register(
      onVoiceState((payload) => {
        voiceState = payload.state;
      }),
    );
    register(
      onVoiceLevel((payload) => {
        lastLevel = payload;
      }),
    );
    register(
      onVoiceEnded((payload) => {
        lastEnded = payload;
      }),
    );
    register(
      onFullscreenChange((value) => {
        fullscreen = value;
      }),
    );

    if (canvasEl) {
      const gl = canvasEl.getContext("webgl2");
      if (gl) {
        gl.clearColor(0, 0, 0, 1);
        gl.clear(gl.COLOR_BUFFER_BIT);
        webgl2Status = "ready";
      } else {
        webgl2Status = "unavailable";
      }
    }

    return () => {
      active = false;
      for (const unlisten of unlisteners) {
        unlisten();
      }
    };
  });
</script>

<main class="shell">
  <header>
    <h1>Voice Agent</h1>
    <p class="subtitle">Desktop bridge smoke shell</p>
  </header>

  <section class="panel" aria-label="Default settings">
    <h2>Defaults</h2>
    {#if settings}
      <dl>
        <div>
          <dt>TTS model</dt>
          <dd data-testid="tts-model">{settings.tts_model}</dd>
        </div>
        <div>
          <dt>Ollama model</dt>
          <dd data-testid="ollama-model">{settings.ollama_model}</dd>
        </div>
        <div>
          <dt>Ollama URL</dt>
          <dd data-testid="ollama-url">{settings.ollama_url}</dd>
        </div>
        <div>
          <dt>Think</dt>
          <dd data-testid="think">{settings.think}</dd>
        </div>
        <div>
          <dt>Session ID</dt>
          <dd data-testid="session-id">{settings.session_id}</dd>
        </div>
      </dl>
    {:else}
      <p data-testid="settings-loading">Loading defaults…</p>
    {/if}
  </section>

  <section class="panel" aria-label="Runtime status">
    <h2>Status</h2>
    <dl>
      <div>
        <dt>Voice state</dt>
        <dd data-testid="voice-state">{voiceState}</dd>
      </div>
      <div>
        <dt>Level</dt>
        <dd data-testid="voice-level">
          {lastLevel ? `${lastLevel.source}:${lastLevel.rms.toFixed(2)}` : "none"}
        </dd>
      </div>
      <div>
        <dt>Ended</dt>
        <dd data-testid="voice-ended">
          {lastEnded === null ? "none" : (lastEnded.error ?? "ok")}
        </dd>
      </div>
      <div>
        <dt>Fullscreen</dt>
        <dd data-testid="fullscreen">{String(fullscreen)}</dd>
      </div>
      <div>
        <dt>Picked path</dt>
        <dd data-testid="picked-path">{lastPickedPath ?? "none"}</dd>
      </div>
      <div>
        <dt>Action</dt>
        <dd data-testid="action-status">{actionStatus}</dd>
      </div>
      {#if actionError}
        <div>
          <dt>Error</dt>
          <dd data-testid="action-error">{actionError}</dd>
        </div>
      {/if}
      <div>
        <dt>WebGL2</dt>
        <dd data-testid="webgl2-status">{webgl2Status}</dd>
      </div>
    </dl>
  </section>

  <section class="panel" aria-label="Bridge actions">
    <h2>Actions</h2>
    <div class="actions">
      <button type="button" data-testid="btn-start" onclick={handleStart}>
        Start
      </button>
      <button type="button" data-testid="btn-stop" onclick={handleStop}>
        Stop
      </button>
      <button
        type="button"
        data-testid="btn-pick-dir"
        onclick={() => handlePick({ directory: true })}
      >
        Pick workspace
      </button>
      <button
        type="button"
        data-testid="btn-pick-json"
        onclick={() =>
          handlePick({
            directory: false,
            filters: [{ name: "JSON", extensions: ["json"] }],
          })}
      >
        Pick JSON
      </button>
      <button
        type="button"
        data-testid="btn-pick-db"
        onclick={() =>
          handlePick({
            directory: false,
            filters: [{ name: "SQLite", extensions: ["db"] }],
          })}
      >
        Pick DB
      </button>
      <button
        type="button"
        data-testid="btn-pick-file"
        onclick={() => handlePick({ directory: false })}
      >
        Pick file
      </button>
    </div>
  </section>

  <section class="panel" aria-label="WebGL2 probe">
    <h2>WebGL2 Probe</h2>
    <canvas
      bind:this={canvasEl}
      data-testid="webgl2-probe"
      width="128"
      height="64"
    ></canvas>
  </section>
</main>

<style>
  .shell {
    max-width: 720px;
    margin: 0 auto;
    padding: 32px 26px;
    font-family: system-ui, -apple-system, sans-serif;
    font-size: 14px;
    color: #eaebed;
    background: #090b0e;
  }

  header {
    margin-bottom: 20px;
  }

  h1 {
    margin: 0 0 4px;
    font-size: 18px;
    font-weight: 600;
  }

  h2 {
    margin: 0 0 12px;
    font-size: 15px;
    font-weight: 600;
  }

  .subtitle {
    margin: 0;
    color: #abaeb1;
  }

  .panel {
    margin-bottom: 16px;
    padding: 16px;
    border: 1px solid #242729;
    border-radius: 3px;
    background: #141619;
  }

  dl {
    margin: 0;
    display: grid;
    gap: 8px;
  }

  dl > div {
    display: grid;
    grid-template-columns: 132px 1fr;
    gap: 8px;
    align-items: baseline;
  }

  dt {
    color: #abaeb1;
  }

  dd {
    margin: 0;
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    font-size: 13px;
    word-break: break-word;
  }

  .actions {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
  }

  button {
    min-height: 36px;
    padding: 0 12px;
    border: 1px solid #494e54;
    border-radius: 3px;
    background: #090b0e;
    color: #eaebed;
    font-size: 13px;
    cursor: pointer;
  }

  button:hover {
    border-color: #b07e40;
  }

  canvas {
    display: block;
    border: 1px solid #242729;
    border-radius: 3px;
    background: #000000;
  }
</style>
