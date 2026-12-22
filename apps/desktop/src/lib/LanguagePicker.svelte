<script lang="ts">
  import type { LanguageName } from "./types";

  interface Props {
    id: string;
    listId: string;
    title: string;
    options: readonly LanguageName[];
    value: LanguageName | null;
    onSelect: (name: LanguageName) => void;
  }

  let { id, listId, title, options, value, onSelect }: Props = $props();

  let buttonEl: HTMLButtonElement | undefined;
  let listEl: HTMLDivElement | undefined;
  let expanded = $state(false);
  let activeIndex = $state(0);

  function isOpen(): boolean {
    return listEl?.matches(":popover-open") ?? false;
  }

  function position(): void {
    if (!listEl || !buttonEl) {
      return;
    }
    const rect = buttonEl.getBoundingClientRect();
    listEl.style.left = `${rect.left}px`;
    listEl.style.top = `${rect.bottom + 4}px`;
    listEl.style.width = `${rect.width}px`;
    listEl.style.maxHeight = `${Math.max(90, window.innerHeight - rect.bottom - 12)}px`;
  }

  function focusOption(index: number): void {
    activeIndex = index;
    const option = listEl?.children[index];
    if (option instanceof HTMLElement) {
      option.focus({ preventScroll: true });
      option.scrollIntoView({ block: "nearest" });
    }
  }

  export function open(): void {
    if (!listEl || !buttonEl) {
      return;
    }
    buttonEl.scrollIntoView({ block: "nearest" });
    position();
    listEl.showPopover();
    expanded = true;
    focusOption(value === null ? 0 : Math.max(0, options.indexOf(value)));
  }

  function close(): void {
    listEl?.hidePopover();
    expanded = false;
    buttonEl?.focus({ preventScroll: true });
  }

  function toggle(event: MouseEvent): void {
    // `popovertarget` only tells light dismiss that this button belongs to the list.
    event.preventDefault();
    if (isOpen()) {
      close();
    } else {
      open();
    }
  }

  function select(name: LanguageName): void {
    close();
    onSelect(name);
  }

  function handleListKeydown(event: KeyboardEvent): void {
    if (event.key === "Escape") {
      event.preventDefault();
      close();
      return;
    }
    if (event.key === "Tab") {
      // Focus returns to the button first, so Tab moves on from there.
      close();
      return;
    }
    const count = options.length;
    let next: number;
    if (event.key === "ArrowDown") {
      next = (activeIndex + 1) % count;
    } else if (event.key === "ArrowUp") {
      next = (activeIndex + count - 1) % count;
    } else if (event.key === "Home") {
      next = 0;
    } else if (event.key === "End") {
      next = count - 1;
    } else if (/^[a-z]$/i.test(event.key)) {
      const letter = event.key.toUpperCase();
      next = Math.max(0, options.findIndex((name) => name.startsWith(letter)));
    } else {
      return;
    }
    event.preventDefault();
    focusOption(next);
  }
</script>

<svelte:window onresize={position} />

<div class="field-row">
  <label for={id}>{title}</label>
  <button
    bind:this={buttonEl}
    {id}
    class="language-button"
    type="button"
    popovertarget={listId}
    aria-label={`${title}, ${value ?? "Choose a language"}`}
    aria-haspopup="listbox"
    aria-expanded={expanded}
    aria-controls={listId}
    aria-describedby="language-helper"
    onclick={toggle}
  >
    {value ?? "Choose a language"}
    <svg width="14" height="14" viewBox="0 0 14 14" aria-hidden="true">
      <path d="M3 5l4 4 4-4" fill="none" stroke="currentColor" stroke-width="1.5" />
    </svg>
  </button>
</div>

<div
  bind:this={listEl}
  id={listId}
  class="language-list"
  popover="auto"
  role="listbox"
  aria-label={title}
  tabindex="-1"
  ontoggle={() => (expanded = isOpen())}
  onkeydown={handleListKeydown}
>
  {#each options as name, index (name)}
    <button
      type="button"
      role="option"
      tabindex={index === activeIndex ? 0 : -1}
      aria-selected={name === value}
      onclick={() => select(name)}
    >
      <span aria-hidden="true">{name === value ? "✓" : ""}</span>
      {name}
    </button>
  {/each}
</div>
