<script lang="ts">
  import { invoke } from "@tauri-apps/api/core";
  import { revealItemInDir } from "@tauri-apps/plugin-opener";
  import { t } from "$lib/i18n";
  import { appName, type AppInfo, type Manifest, type Settings } from "./api";
  import Icon from "./Icon.svelte";
  import { appFolders, backupCoverage, backupMode, libraryName } from "./wizard/pages";

  // The app's own choices from the install wizard: where its folders are, whether they are in
  // backups, and the address. Each line says where the choice can be changed (or that it cannot yet).
  let { app, entry, onsettings }: { app: AppInfo; entry: Manifest | undefined; onsettings: () => void } = $props();

  let settings = $state<Settings["backup"] | null>(null);
  let openFailed = $state<string | null>(null);
  const label = $derived(appName(app.id));
  const host = $derived(app.url.replace(/^https?:\/\//, ""));
  const folders = $derived(entry ? appFolders(entry, app.folders) : []);
  const content = $derived(folders.filter((f) => f.storage.role === "content"));
  const libraries = $derived(folders.filter((f) => f.storage.role === "library"));
  const mode = $derived(backupMode(settings));
  const coverage = $derived(backupCoverage(settings, app));

  // Read again for each app, so the page never shows another app's backup state.
  $effect(() => {
    void app.id;
    openFailed = null;
    invoke<Settings>("get_settings").then((s) => (settings = s.backup), () => (settings = null));
  });

  async function reveal(path: string) {
    openFailed = null;
    try {
      await revealItemInDir(path);
    } catch {
      openFailed = path;
    }
  }
</script>

<section class="card" aria-labelledby="files-title">
  <h2 id="files-title" class="label-caps">{t("panel.detail.files.title")}</h2>

  {#each content as f (f.storage.var)}
    <div class="flex flex-col gap-1.5 border-t border-border pt-3 first:border-t-0 first:pt-0">
      <h3 class="text-sm font-medium">{t("panel.wizard.summary.folder", { app: label })}</h3>
      <div class="flex flex-wrap items-center gap-2">
        <p class="min-w-0 flex-[1_1_260px] font-mono text-[13px] break-all">{f.path}</p>
        <button type="button" class="btn" onclick={() => reveal(f.path)}><Icon name="external" />{t("panel.detail.files.open")}</button>
      </div>
      {#if openFailed === f.path}<p class="text-[13px] text-error" role="status">{t("panel.detail.files.open_failed")}</p>{/if}
      <p class="text-[13px] text-text-2">{t("panel.detail.files.content_fixed", { app: label })}</p>
    </div>
  {/each}

  {#each libraries as f (f.storage.library)}
    {@const folder = libraryName(f.storage.library)}
    <div class="flex flex-col gap-1.5 border-t border-border pt-3 first:border-t-0 first:pt-0">
      <h3 class="text-sm font-medium">{t("panel.wizard.summary.library", { folder })}</h3>
      <div class="flex flex-wrap items-center gap-2">
        <p class="min-w-0 flex-[1_1_260px] font-mono text-[13px] break-all">{f.path}</p>
        <button type="button" class="btn" onclick={() => reveal(f.path)}><Icon name="external" />{t("panel.detail.files.open")}</button>
      </div>
      {#if openFailed === f.path}<p class="text-[13px] text-error" role="status">{t("panel.detail.files.open_failed")}</p>{/if}
      <p class="text-[13px] text-text-2">{f.storage.access === "rw" ? t("panel.wizard.library.access_rw", { app: label }) : t("panel.wizard.library.access_ro", { app: label })}</p>
      <p class="text-[13px] text-text-2">{t("panel.wizard.library.shared", { app: label, folder })} {t("panel.wizard.library.fixed")}</p>
    </div>
  {/each}

  <div class="flex flex-col gap-1.5 border-t border-border pt-3 first:border-t-0 first:pt-0">
    <h3 class="text-sm font-medium">{t("panel.detail.files.backups")}</h3>
    {#if !coverage}
      <p class="text-[13px] text-text-2">{t("panel.detail.files.backup_unknown")}</p>
    {:else}
      <p class="text-sm">
        {#if mode === "none"}
          {t("panel.detail.files.backup_none")}
        {:else if !coverage.app}
          {t("panel.detail.files.backup_app_out", { app: label })}
        {:else if content.length === 0}
          {t("panel.detail.files.backup_app_only", { app: label })}
        {:else if coverage.files}
          {t("panel.detail.files.backup_all", { app: label })}
        {:else}
          {t("panel.detail.files.backup_no_files", { app: label })}
        {/if}
      </p>
    {/if}
    <p class="text-[13px] text-text-2">
      {t("panel.detail.files.backup_where")}
      <button type="button" class="rounded text-link hover:underline focus-visible:outline-2 focus-visible:outline-link" onclick={onsettings}>{t("panel.detail.files.backup_link")}</button>
    </p>
  </div>

  <div class="flex flex-col gap-1.5 border-t border-border pt-3">
    <h3 class="text-sm font-medium">{t("panel.detail.address")}</h3>
    <p class="font-mono text-[13px] break-all">{host}</p>
    <p class="text-[13px] text-text-2">{t("panel.detail.files.address_where")}</p>
  </div>
</section>
