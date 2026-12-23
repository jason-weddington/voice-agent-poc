<script lang="ts">
  import {
    formatGigabytes,
    spokenName,
    type RecognizerState,
  } from "./recognizer";

  interface Props {
    recognizer: Extract<RecognizerState, { status: "missing" | "downloading" }>;
    /** True while the app is restarting to install an update. */
    disabled: boolean;
    onDownload: () => void;
    onCancel: () => void;
  }

  let { recognizer, disabled, onDownload, onCancel }: Props = $props();

  const name = $derived(spokenName(recognizer));
</script>

{#if recognizer.status === "downloading"}
  <div class="transfer">
    <div>
      <div class="readout">
        <span role="status">Downloading {name} speech recognition…</span>
        <span aria-hidden="true">{recognizer.percent}%</span>
      </div>
      <progress
        max="100"
        value={recognizer.percent}
        aria-label={`${name} speech recognition download`}
      ></progress>
    </div>
    <button type="button" class="cancel" onclick={onCancel}>Cancel</button>
  </div>
{:else}
  {#if recognizer.failed}
    <p class="need problem" role="alert">
      Couldn’t download {name} speech recognition. Try again.
    </p>
  {:else}
    <p class="need" role="status">
      Voice Agent needs a one-time download to understand {name}.
    </p>
  {/if}
  <button type="button" {disabled} onclick={onDownload}>
    {recognizer.failed ? "Retry download" : "Download speech recognition"} ({formatGigabytes(
      recognizer.bytes,
    )})
  </button>
{/if}
