<script lang="ts">
  import { t } from "$lib/i18n";
  import { appName, errorText, type Manifest } from "../api";
  import Icon from "../Icon.svelte";
  import { appText } from "./pages";

  let {
    entry,
    name = $bindable(),
    result,
    portSuffix,
    oncheck,
  }: {
    entry: Manifest;
    name: string;
    /** The last check: of which name, whether it still runs, and its error code. */
    result: { value: string; checking: boolean; error: string | null } | null;
    portSuffix: string;
    oncheck: () => void;
  } = $props();

  const uid = $props.id();
  const app = $derived(appName(entry.id));
  // A result is shown only for the name in the box.
  const shown = $derived(result && result.value === name.trim() ? result : null);
  const error = $derived(shown?.error ? errorText(shown.error) : null);
</script>

<p class="text-sm">{appText(entry.id, "address", "address.intro", { app })}</p>

<div class="flex flex-col gap-1.5">
  <label for="{uid}-name" class="text-sm font-medium">{t("panel.wizard.address.label")}</label>
  <div class="flex min-w-0 items-center rounded-md border bg-surface focus-within:outline-2 focus-within:outline-accent {error ? 'border-error' : 'border-border'}">
    <input
      id="{uid}-name"
      bind:value={name}
      onblur={oncheck}
      autocomplete="off"
      spellcheck="false"
      maxlength="63"
      aria-invalid={error ? "true" : undefined}
      aria-describedby="{uid}-hint {uid}-status"
      class="min-w-0 flex-1 bg-transparent px-2 py-1.5 font-mono text-sm outline-none"
    />
    <span class="pr-2 font-mono text-sm text-muted" aria-hidden="true">.local{portSuffix}</span>
  </div>
  <p id="{uid}-hint" class="text-xs text-muted">{t("panel.wizard.address.hint")}</p>
  <div id="{uid}-status" aria-live="polite" class="text-[13px]">
    {#if shown?.checking}
      <p class="text-muted">{t("panel.wizard.address.checking")}</p>
    {:else if error}
      <p role="alert" class="text-error">{error.message ?? error.details}</p>
    {:else if shown}
      <p class="flex items-center gap-1.5 text-ok"><Icon name="check" />{t("panel.wizard.address.free", { url: `${shown.value}.local${portSuffix}` })}</p>
    {/if}
  </div>
</div>

<section class="flex flex-col gap-1.5" aria-labelledby="{uid}-who">
  <h4 id="{uid}-who" class="label-caps">{t("panel.wizard.address.who_title")}</h4>
  {#if entry.claim_at_install}
    <p class="text-sm">{t("panel.wizard.address.who_at_once", { app })}</p>
  {:else}
    <ol class="flex list-decimal flex-col gap-1 pl-5 text-sm">
      <li>{t("panel.wizard.address.who_first", { app })}</li>
      <li>{t("panel.wizard.address.who_after", { app })}</li>
    </ol>
  {/if}
  <p class="text-[13px] text-text-2">{t("panel.wizard.address.who_private")}</p>
</section>

<p class="text-[13px] text-text-2">{t("panel.wizard.address.later")}</p>
