<script lang="ts">
  import { invoke } from "@tauri-apps/api/core";
  import { onMount } from "svelte";
  import { openUrl, revealItemInDir } from "@tauri-apps/plugin-opener";
  import { t } from "$lib/i18n";
  import { applyTheme, loadTheme, THEMES, type Theme } from "$lib/theme";
  import type { KonakUpdate, Language, Settings } from "./api";

  // Theme lives in this browser profile (localStorage); language and autostart are Konak settings.
  let { settings, onsave }: { settings: Settings; onsave: (patch: (s: Settings) => Settings) => Promise<string | null> } = $props();

  let theme = $state<Theme>(loadTheme());
  $effect(() => applyTheme(theme));

  // The list only picks; "Apply" saves and reloads, so moving through the list with the arrow keys
  // does not reload the window on the first key press.
  // svelte-ignore state_referenced_locally
  let language = $state<Language>(settings.language);
  let languageError = $state<string | null>(null);
  let autostartError = $state<string | null>(null);
  let autoUpdateError = $state<string | null>(null);
  let updateCheckError = $state<string | null>(null);
  let version = $state<string | null>(null);
  onMount(() => {
    invoke<KonakUpdate>("konak_update_status").then((s) => (version = s.current));
  });

  async function applyLanguage() {
    languageError = await onsave((s) => ({ ...s, language }));
    if (languageError) return;
    try {
      sessionStorage.setItem("konak.returnView", "settings");
    } catch {
      // Without storage the window reopens on its default page; the language still switches.
    }
    location.reload();
  }

  async function setAutostart(input: HTMLInputElement) {
    const on = input.checked;
    autostartError = await onsave((s) => ({ ...s, autostart: on }));
    if (autostartError) input.checked = settings.autostart;
  }

  async function setUpdateCheck(input: HTMLInputElement) {
    const on = input.checked;
    updateCheckError = await onsave((s) => ({ ...s, konak_update_check: on }));
    if (updateCheckError) input.checked = settings.konak_update_check;
  }

  async function setAutoUpdate(input: HTMLInputElement) {
    const on = input.checked;
    autoUpdateError = await onsave((s) => ({ ...s, konak_auto_update: on }));
    if (autoUpdateError) input.checked = settings.konak_auto_update;
  }
</script>

<section aria-labelledby="general-title" class="card gap-5">
  <h2 id="general-title" class="text-base font-semibold">{t("panel.settings.general")}</h2>

  <fieldset class="flex flex-col gap-1.5">
    <legend class="mb-1.5 text-sm font-medium">{t("panel.header.theme")}</legend>
    <div class="flex flex-wrap gap-2">
      {#each THEMES as option (option)}
        <label class="flex min-h-10 cursor-pointer items-center gap-2 rounded-lg border border-control px-3 text-sm has-[:checked]:border-accent has-[:checked]:bg-accent/10">
          <input type="radio" name="theme" value={option} bind:group={theme} class="size-4 accent-accent" />
          {t(`panel.header.theme_${option}`)}
        </label>
      {/each}
    </div>
  </fieldset>

  <div class="flex flex-col gap-1.5">
    <label for="language" class="text-sm font-medium">{t("panel.settings.language")}</label>
    <div class="flex flex-wrap items-center gap-2">
      <select
        id="language"
        bind:value={language}
        aria-describedby="language-hint"
        class="h-10 w-full max-w-xs rounded-lg border border-control bg-surface px-3 text-sm focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-link"
      >
        <option value="system">{t("panel.settings.language_system")}</option>
        <option value="tr">Türkçe</option>
        <option value="en">English</option>
      </select>
      {#if language !== settings.language}
        <button type="button" class="btn-primary" onclick={applyLanguage}>{t("panel.settings.language_apply")}</button>
      {/if}
    </div>
    <p id="language-hint" class="text-xs text-muted">{t("panel.settings.language_hint")}</p>
    {#if languageError}<p class="text-xs text-error" role="alert">{languageError}</p>{/if}
  </div>

  <div class="flex flex-col gap-1.5">
    <label class="flex items-start gap-3 text-sm">
      <input type="checkbox" checked={settings.autostart} onchange={(e) => setAutostart(e.currentTarget as HTMLInputElement)} class="mt-0.5 size-4 shrink-0 accent-accent" />
      <span class="flex flex-col gap-0.5">
        <span class="font-medium">{t("panel.settings.autostart")}</span>
        <span class="text-xs text-muted">{t("panel.settings.autostart_hint")}</span>
      </span>
    </label>
    {#if autostartError}<p class="text-xs text-error" role="alert">{autostartError}</p>{/if}
  </div>

  <div class="flex flex-col gap-1.5">
    <label class="flex items-start gap-3 text-sm">
      <input type="checkbox" checked={settings.konak_update_check} onchange={(e) => setUpdateCheck(e.currentTarget as HTMLInputElement)} class="mt-0.5 size-4 shrink-0 accent-accent" />
      <span class="flex flex-col gap-0.5">
        <span class="font-medium">{t("panel.settings.konak_update_check")}</span>
        <span class="text-xs text-muted">{t("panel.settings.konak_update_check_hint")}</span>
      </span>
    </label>
    {#if updateCheckError}<p class="text-xs text-error" role="alert">{updateCheckError}</p>{/if}
  </div>

  <div class="flex flex-col gap-1.5">
    <label class="flex items-start gap-3 text-sm">
      <input type="checkbox" checked={settings.konak_auto_update} onchange={(e) => setAutoUpdate(e.currentTarget as HTMLInputElement)} class="mt-0.5 size-4 shrink-0 accent-accent" />
      <span class="flex flex-col gap-0.5">
        <span class="font-medium">{t("panel.settings.konak_auto_update")}</span>
        <span class="text-xs text-muted">{t("panel.settings.konak_auto_update_hint")}</span>
      </span>
    </label>
    {#if autoUpdateError}<p class="text-xs text-error" role="alert">{autoUpdateError}</p>{/if}
  </div>

  <div class="flex flex-col gap-1.5 text-xs text-muted">
    {#if version}<p>{t("panel.settings.version", { version })}</p>{/if}
    <p>{t("panel.settings.license")}</p>
    <div class="flex flex-wrap gap-x-4 gap-y-1">
      <button type="button" class="rounded text-link hover:underline focus-visible:outline-2 focus-visible:outline-link" onclick={() => openUrl("https://github.com/ozza/konak")}>{t("panel.settings.source")}</button>
      <button type="button" class="rounded text-link hover:underline focus-visible:outline-2 focus-visible:outline-link" onclick={() => invoke<string>("notices_path").then((p) => revealItemInDir(p))}>{t("panel.settings.notices")}</button>
    </div>
  </div>
</section>
