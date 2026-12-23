<script lang="ts">
  import {
    formatGigabytes,
    spokenName,
    type DownloadState,
    type SpokenLanguages,
  } from "./recognizer";

  interface Props {
    download: Extract<DownloadState, { status: "missing" | "downloading" }>;
    languages?: SpokenLanguages;
    /** True while the app is restarting to install an update. */
    disabled: boolean;
    onDownload: () => void;
    onCancel: () => void;
  }

  let { download, languages, disabled, onDownload, onCancel }: Props = $props();

  const name = $derived(languages ? spokenName(languages) : null);
  const subject = $derived(name ? `${name} speech recognition` : "word timing");
</script>

{#if download.status === "downloading"}
  <div class="transfer">
    <div>
      <div class="readout">
        <span role="status">Downloading {subject}…</span>
        <span aria-hidden="true">{download.percent}%</span>
      </div>
      <progress
        max="100"
        value={download.percent}
        aria-label={`${subject} download`}
      ></progress>
    </div>
    <button type="button" class="cancel" onclick={onCancel}>Cancel</button>
  </div>
{:else}
  {#if download.failed}
    <p class="need problem" role="alert">
      Couldn’t download {subject}. Try again.
    </p>
  {:else}
    <p class="need" role="status">
      Voice Agent needs a one-time download to {name ? `understand ${name}` : "highlight words as they’re spoken"}.
    </p>
  {/if}
  <button type="button" {disabled} onclick={onDownload}>
    {download.failed ? "Retry download" : name ? "Download speech recognition" : "Download word timing"} ({formatGigabytes(
      download.bytes,
    )})
  </button>
{/if}
