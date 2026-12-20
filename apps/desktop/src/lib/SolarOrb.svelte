<script lang="ts">
  import { onMount } from "svelte";
  import { createSolarOrb, type FlameColor, type SolarOrbHandle } from "./orb";
  import type { VoiceState } from "./types";

  interface Props {
    voiceState: VoiceState;
    speakerRms: number;
    flameColor: FlameColor;
    /** Set to play the startup-failure fade; `onFaded` runs once when it ends. */
    failing?: boolean;
    onFaded?: () => void;
  }

  let { voiceState, speakerRms, flameColor, failing = false, onFaded }: Props =
    $props();

  let canvasEl: HTMLCanvasElement | undefined;
  let orbError = $state<string | null>(null);
  let orbHandle: SolarOrbHandle | null = null;

  const formattedLevel = $derived.by(() => {
    if (voiceState !== "speaking") {
      return "0.000";
    }
    const clamped =
      Number.isFinite(speakerRms) && speakerRms >= 0
        ? Math.min(1, speakerRms)
        : 0;
    return clamped.toFixed(3);
  });

  onMount(() => {
    if (!canvasEl) {
      return;
    }
    orbHandle = createSolarOrb({
      canvas: canvasEl,
      initialState: voiceState,
      initialSpeakerRms: speakerRms,
      flameColor,
      onError: (message) => {
        orbError = message;
      },
    });
    return () => {
      orbHandle?.dispose();
      orbHandle = null;
    };
  });

  $effect(() => {
    orbHandle?.setState(voiceState);
    orbHandle?.setSpeakerRms(speakerRms);
  });

  let failurePlayed = false;
  $effect(() => {
    if (failing && !failurePlayed && orbHandle) {
      failurePlayed = true;
      orbHandle.playFailure(() => onFaded?.());
    }
  });
</script>

<div
  class="orb-stage"
  data-voice-state={voiceState}
  data-voice-level={formattedLevel}
>
  <canvas
    bind:this={canvasEl}
    class="orb-canvas"
    aria-label={voiceState === "starting" ? "Getting ready" : "Voice conversation"}
    hidden={orbError !== null}
  ></canvas>
  {#if orbError !== null}
    <div class="orb-alert" role="alert">{orbError}</div>
  {/if}
</div>
