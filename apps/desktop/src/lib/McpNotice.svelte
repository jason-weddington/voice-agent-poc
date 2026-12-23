<script lang="ts">
  let { servers, onDismiss }: { servers: string[]; onDismiss: () => void } = $props();

  const listFormat = new Intl.ListFormat("en", { type: "conjunction" });
  const headline = $derived(
    servers.length === 0 || (servers.length === 1 && servers[0]?.trim() === "")
      ? "Couldn’t connect to an MCP server."
      : `Couldn’t connect to the ${listFormat.format(servers)} MCP ${servers.length === 1 ? "server" : "servers"}.`,
  );
</script>

<aside class="orb-alert startup-notice">
  <div role="alert" aria-atomic="true" class="notice-text">
    <strong>{headline}</strong>
    <div>Check <b>MCP servers</b> in Setup → Advanced.</div>
  </div>
  <button type="button" aria-label="Dismiss connection warning" onclick={onDismiss}>
    <svg width="16" height="16" viewBox="0 0 16 16" aria-hidden="true">
      <path d="M3 3l10 10M13 3 3 13" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" />
    </svg>
  </button>
</aside>
