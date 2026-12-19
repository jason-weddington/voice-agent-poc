<script lang="ts">
  import { onMount } from "svelte";
  import {
    onUpdaterChanged,
    updaterAct,
    updaterSetAutoCheck,
    updaterState,
  } from "./bridge";
  import type { UpdaterSnapshot } from "./types";
  import { lastChecked, presentUpdate } from "./updates";

  interface Props {
    /** Reports whether the install is in flight, so Talk can be disabled. */
    oninstalling?: (installing: boolean) => void;
  }

  let { oninstalling }: Props = $props();

  let snapshot = $state<UpdaterSnapshot | null>(null);
  let pending = $state(false);
  let bridgeError = $state("");
  let notesOpen = $state(false);
  let notesButton: HTMLButtonElement | undefined;
  let closed = false;
  let eventCount = 0;

  const status = $derived(snapshot?.status);
  const presentation = $derived(snapshot ? presentUpdate(snapshot) : null);
  const configured = $derived(status !== undefined && status.status !== "unconfigured");
  const hasNotes = $derived((presentation?.notes.length ?? 0) > 0);
  const isError = $derived(bridgeError !== "" || presentation?.error === true);
  const installed = $derived.by(() => {
    if (status === undefined) {
      return "—";
    }
    return status.status === "unconfigured"
      ? status.installedVersion
      : `${status.config.installedVersion} (build ${status.config.installedBuild})`;
  });

  $effect(() => {
    oninstalling?.(status?.status === "installing");
  });

  $effect(() => {
    if (!hasNotes) {
      notesOpen = false;
    }
  });

  onMount(() => {
    let unlisten: (() => void) | undefined;
    void (async () => {
      try {
        // Subscribe before the initial read so no change is missed in between.
        unlisten = await onUpdaterChanged((next) => {
          if (closed) {
            return;
          }
          eventCount += 1;
          snapshot = next;
          bridgeError = "";
        });
        if (closed) {
          unlisten();
          return;
        }
        const eventsBeforeRead = eventCount;
        const initial = await updaterState();
        if (!closed && eventCount === eventsBeforeRead) {
          snapshot = initial;
        }
      } catch {
        if (!closed && snapshot === null) {
          bridgeError = "Couldn’t read update status. Reopen Voice Agent to try again.";
        }
      }
    })();
    return () => {
      closed = true;
      unlisten?.();
    };
  });

  async function act(): Promise<void> {
    const command = presentation?.action.command;
    if (!command || pending) {
      return;
    }
    pending = true;
    bridgeError = "";
    notesOpen = false;
    const eventsBeforeAction = eventCount;
    try {
      const next = await updaterAct(command);
      if (!closed && eventCount === eventsBeforeAction) {
        snapshot = next;
      }
    } catch {
      if (!closed && eventCount === eventsBeforeAction) {
        bridgeError = "Couldn’t start the update action. Try again.";
      }
    } finally {
      if (!closed) {
        pending = false;
      }
    }
  }

  async function setAutoCheck(input: HTMLInputElement): Promise<void> {
    const enabled = input.checked;
    try {
      const next = await updaterSetAutoCheck(enabled);
      if (!closed) {
        snapshot = next;
      }
      input.checked = next.autoCheck;
    } catch {
      input.checked = snapshot?.autoCheck ?? false;
    }
  }

  function handleWindowKeydown(event: KeyboardEvent): void {
    if (event.key === "Escape" && notesOpen) {
      notesOpen = false;
      notesButton?.focus();
      event.stopImmediatePropagation();
    }
  }

  function handleWindowClick(event: MouseEvent): void {
    const target = event.target;
    if (notesOpen && target instanceof Element && !target.closest(".update-actions")) {
      notesOpen = false;
    }
  }
</script>

<svelte:window onkeydowncapture={handleWindowKeydown} onclick={handleWindowClick} />

<fieldset id="updates" class="updates">
  <h2>Updates</h2>
  <dl>
    <dt>Installed</dt>
    <dd id="update-installed">{installed}</dd>
    <dt>Channel</dt>
    <dd id="update-channel">{configured ? "Stable" : "None"}</dd>
    <dt>Last checked</dt>
    <dd id="update-last-checked">
      {lastChecked(status !== undefined && status.status !== "unconfigured" ? status.lastSuccessfulCheck : null)}
    </dd>
  </dl>
  <p class="update-message" class:error={isError} role={isError ? "alert" : "status"}>
    {bridgeError || presentation?.message || ""}
  </p>
  <label class="switch">
    <input
      type="checkbox"
      role="switch"
      checked={configured && (snapshot?.autoCheck ?? false)}
      disabled={!configured}
      onchange={(event) => void setAutoCheck(event.currentTarget)}
    />
    Check for updates automatically every day
  </label>
  <div class="update-actions">
    <button
      type="button"
      id="update-act"
      class:primary={presentation?.action.primary}
      disabled={pending || (presentation?.action.disabled ?? true)}
      aria-busy={pending || presentation?.action.busy || undefined}
      onclick={() => void act()}
    >
      {presentation?.action.label ?? "Check for updates now"}
    </button>
    <button
      type="button"
      id="update-notes"
      class="quiet"
      class:slot-hidden={!hasNotes}
      disabled={!hasNotes}
      aria-expanded={notesOpen}
      aria-controls="update-sheet"
      onclick={() => (notesOpen = !notesOpen)}
      bind:this={notesButton}
    >
      Release notes
    </button>
    {#if notesOpen && presentation}
      <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
      <div
        id="update-sheet"
        class="update-sheet"
        role="region"
        tabindex="0"
        aria-label={`Release notes for ${snapshot?.offer ? `Voice Agent ${snapshot.offer.version}` : "Voice Agent"}`}
      >
        <b>Voice Agent {snapshot?.offer?.version}</b>
        <ul>
          {#each presentation.notes as note, index (index)}
            <li>{note}</li>
          {/each}
        </ul>
      </div>
    {/if}
  </div>
</fieldset>
