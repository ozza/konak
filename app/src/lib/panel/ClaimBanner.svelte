<script lang="ts">
  import { openUrl } from "@tauri-apps/plugin-opener";
  import { t } from "$lib/i18n";
  import { firstLoginUser, setupText, type AppInfo } from "./api";
  import FirstLogin from "./FirstLogin.svelte";
  import Icon from "./Icon.svelte";

  // An unclaimed app is reachable from this PC only until its admin account exists.
  // Shown only for an app with a known port (`local_url` set).
  let { app, disabled, onclaim }: { app: AppInfo; disabled: boolean; onclaim: () => void } = $props();
  const localUrl = $derived(app.local_url ?? "");
  // An app whose first account Konak set up at install: its sign-in details, until the claim.
  const user = $derived(firstLoginUser(app));
  // The app's own words on finishing its first sign-in (a default account to change), until the claim.
  const setup = $derived(setupText(app));
</script>

<div class="flex flex-wrap items-center gap-4 rounded-xl border border-warn-border bg-warn-bg px-[18px] py-4">
  <span class="inline-flex size-9 shrink-0 items-center justify-center rounded-full bg-warn-icon text-warn-title"><Icon name="lock" size={18} /></span>
  <div class="flex min-w-0 flex-[1_1_320px] flex-col gap-0.5">
    <p class="font-semibold text-warn-title">{t("panel.claim.title")}</p>
    <p class="text-[13px] text-warn-text">{t(user ? "panel.first_login.notice" : "panel.claim.notice")} {t("panel.claim.local_only", { url: localUrl })}</p>
    {#if setup}
      <p class="mt-1 text-[13px] text-warn-text">{setup}</p>
    {/if}
    {#if user}
      <!-- Keyed: another app's page never shows this one's password. -->
      {#key app.id}
        <div class="mt-2"><FirstLogin id={app.id} {user} /></div>
      {/key}
    {/if}
  </div>
  <div class="flex flex-wrap gap-2">
    <button type="button" class="btn-primary" onclick={() => openUrl(localUrl)}>{t("panel.claim.open_setup")}</button>
    <button type="button" class="btn" {disabled} onclick={onclaim}>{t("panel.claim.done")}</button>
  </div>
</div>
