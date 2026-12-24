<script lang="ts">
  import { tick } from "svelte";
  import LanguagePicker from "./LanguagePicker.svelte";
  import { LANGUAGES, type LanguageName, type Mode } from "./types";

  interface Props {
    mode: Mode;
    inputLanguage: LanguageName;
    secondLanguage: LanguageName | null;
    outputLanguage: LanguageName;
    pauseMs: number;
    onModeChange: () => void;
  }

  let {
    mode = $bindable(),
    inputLanguage = $bindable(),
    secondLanguage = $bindable(),
    outputLanguage = $bindable(),
    pauseMs = $bindable(),
    onModeChange,
  }: Props = $props();

  const MODES: ReadonlyArray<{ value: Mode; label: string }> = [
    { value: "converse", label: "Converse" },
    { value: "translate", label: "Translate" },
  ];

  // Milliseconds of silence that end a turn. A stored value matching neither is left alone.
  const PAUSES: ReadonlyArray<{ value: number; label: string }> = [
    { value: 288, label: "Normal" },
    { value: 1000, label: "Longer" },
  ];

  const translating = $derived(mode === "translate");
  // Translating into the spoken language is no translation, so it counts as nothing chosen.
  const chosen = $derived(
    translating && outputLanguage === inputLanguage ? null : outputLanguage,
  );
  const outputOptions = $derived(
    LANGUAGES.filter((name) => !translating || name !== inputLanguage),
  );
  const secondOptions = $derived(
    secondLanguage === null ? LANGUAGES.filter((name) => name !== inputLanguage) : LANGUAGES,
  );
  const title = $derived(translating ? "Translate into" : "Reply in");
  const helper = $derived.by(() => {
    if (!translating) {
      if (secondLanguage !== null) {
        return `Use ${inputLanguage} or ${secondLanguage} each turn. Voice Agent replies in ${outputLanguage}.`;
      }
      return `Speak in ${inputLanguage}. Voice Agent answers you in ${outputLanguage}.`;
    }
    return chosen === null
      ? `Choose a language other than ${inputLanguage}.`
      : `Speak in ${inputLanguage}. When you pause, you’ll hear your words in ${chosen}.`;
  });

  let outputPicker: LanguagePicker | undefined;

  async function openOnClash(): Promise<void> {
    await tick();
    if (chosen === null) {
      outputPicker?.open();
    }
  }

  function changeMode(next: Mode): void {
    mode = next;
    onModeChange();
    void openOnClash();
  }

  function selectInput(name: LanguageName): void {
    if (name === inputLanguage) {
      return;
    }
    if (name === secondLanguage) {
      secondLanguage = translating ? null : inputLanguage;
    }
    inputLanguage = name;
    void openOnClash();
  }

  function selectSecond(name: LanguageName): void {
    if (name === inputLanguage) {
      if (secondLanguage === null) {
        return;
      }
      inputLanguage = secondLanguage;
    }
    secondLanguage = name;
  }
</script>

<fieldset class="language-fields">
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
            onchange={() => changeMode(option.value)}
          />
          {option.label}
        </label>
      {/each}
    </div>
  </div>

  <div class="spoken-pair" class:single={translating}>
    <LanguagePicker
      id="input-language"
      listId="input-language-list"
      title="I speak"
      options={LANGUAGES}
      value={inputLanguage}
      onSelect={selectInput}
    />
    {#if !translating}
      <div class="extra">
        <LanguagePicker
          id="second-language"
          listId="second-language-list"
          title="Second language"
          options={secondOptions}
          value={secondLanguage}
          onSelect={selectSecond}
          add={{ text: "+ Add language", name: "Add language" }}
          remove={{
            text: "Remove second language",
            onRemove: () => (secondLanguage = null),
          }}
        />
      </div>
    {/if}
  </div>

  <LanguagePicker
    bind:this={outputPicker}
    id="output-language"
    listId="output-language-list"
    {title}
    options={outputOptions}
    value={chosen}
    onSelect={(name) => (outputLanguage = name)}
  />

  <p id="language-helper" class="language-helper" aria-live="polite">{helper}</p>

  <div class="field-row">
    <span id="pause-label">Pause length</span>
    <div
      class="levels"
      role="radiogroup"
      aria-labelledby="pause-label"
      aria-describedby="pause-help"
    >
      {#each PAUSES as option (option.value)}
        <label>
          <input
            type="radio"
            name="pause"
            value={option.value}
            checked={pauseMs === option.value}
            onchange={() => (pauseMs = option.value)}
          />
          {option.label}
        </label>
      {/each}
    </div>
  </div>
  <p id="pause-help" class="language-helper">
    Longer gives you time to think, but replies start a little later.
  </p>
</fieldset>
