<script lang="ts">
  import { tick } from "svelte";
  import { OUTPUT_LANGUAGES, type Mode, type OutputLanguage } from "./types";

  interface Props {
    mode: Mode;
    language: OutputLanguage;
    onModeChange: () => void;
  }

  let {
    mode = $bindable(),
    language = $bindable(),
    onModeChange,
  }: Props = $props();

  const MODES: ReadonlyArray<{ value: Mode; label: string }> = [
    { value: "converse", label: "Converse" },
    { value: "translate", label: "Translate" },
  ];

  const translating = $derived(mode === "translate");
  // Translating into English is no translation, so English counts as nothing chosen.
  const chosen = $derived(translating && language === "English" ? null : language);
  const options = $derived(
    OUTPUT_LANGUAGES.filter((name) => !translating || name !== "English"),
  );
  const title = $derived(translating ? "Translate into" : "Reply in");
  const helper = $derived.by(() => {
    if (!translating) {
      return `Speak in English. Voice Agent answers you in ${language}.`;
    }
    return chosen === null
      ? "Speak in English. Choose the language you want to hear."
      : `Speak in English. When you pause, you’ll hear your words in ${chosen}.`;
  });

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

  function open(): void {
    if (!listEl || !buttonEl) {
      return;
    }
    buttonEl.scrollIntoView({ block: "nearest" });
    position();
    listEl.showPopover();
    expanded = true;
    focusOption(chosen === null ? 0 : Math.max(0, options.indexOf(chosen)));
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

  async function changeMode(next: Mode): Promise<void> {
    mode = next;
    onModeChange();
    await tick();
    if (chosen === null) {
      open();
    }
  }

  function select(name: OutputLanguage): void {
    language = name;
    close();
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

<fieldset>
  <div class="field-row">
    <span id="mode-label">Mode</span>
    <div
      class="levels"
      role="radiogroup"
      aria-labelledby="mode-label"
      aria-describedby="language-helper"
    >
      {#each MODES as option (option.value)}
        <label>
          <input
            type="radio"
            name="mode"
            value={option.value}
            checked={mode === option.value}
            onchange={() => void changeMode(option.value)}
          />
          {option.label}
        </label>
      {/each}
    </div>
  </div>

  <div class="field-row">
    <label for="output-language">{title}</label>
    <button
      bind:this={buttonEl}
      id="output-language"
      class="language-button"
      type="button"
      popovertarget="language-list"
      aria-label={`${title}, ${chosen ?? "Choose a language"}`}
      aria-haspopup="listbox"
      aria-expanded={expanded}
      aria-controls="language-list"
      aria-describedby="language-helper"
      onclick={toggle}
    >
      {chosen ?? "Choose a language"}
      <svg width="14" height="14" viewBox="0 0 14 14" aria-hidden="true">
        <path d="M3 5l4 4 4-4" fill="none" stroke="currentColor" stroke-width="1.5" />
      </svg>
    </button>
  </div>

  <p id="language-helper" class="language-helper" aria-live="polite">{helper}</p>
</fieldset>

<div
  bind:this={listEl}
  id="language-list"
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
      aria-selected={name === chosen}
      onclick={() => select(name)}
    >
      <span aria-hidden="true">{name === chosen ? "✓" : ""}</span>
      {name}
    </button>
  {/each}
</div>
