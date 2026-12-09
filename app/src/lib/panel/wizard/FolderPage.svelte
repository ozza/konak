<script lang="ts">
  import { t } from "$lib/i18n";
  import { appName, formatBytes, type ErrorText, type FolderCheck, type Manifest, type Storage } from "../api";
  import Icon from "../Icon.svelte";
  import { appText, folderProblemKey } from "./pages";

  let {
    entry,
    storage,
    path,
    isDefault,
    kept,
    check,
    loadError,
    onchoose,
    onreset,
    onrecheck,
    onafresh,
  }: {
    entry: Manifest;
    storage: Storage;
    /** Null until Konak said where the default folder is. */
    path: string | null;
    isDefault: boolean;
    /** The folder of data kept after a removal: fixed, the reinstall uses it. */
    kept: boolean;
    /** The check of `path`, null before it started; `result` and `error` both null while it runs.
     *  `size`: undefined while counting, null when unknown. */
    check: { result: FolderCheck | null; error: ErrorText | null; size?: number | null } | null;
    /** Why Konak could not say where the suggested folder is. */
    loadError: ErrorText | null;
    onchoose: () => void;
    onreset: () => void;
    onrecheck: () => void;
    /** "Start afresh": offered on a kept folder's page, which cannot be changed. */
    onafresh: () => void;
  } = $props();

  const uid = $props.id();
  const app = $derived(appName(entry.id));
  const result = $derived(check?.result ?? null);
</script>

<p class="text-sm">{kept ? t("panel.wizard.folder.kept_what", { app }) : appText(entry.id, `folder.${storage.var}`, "folder.what", { app })}</p>
<ul class="flex list-disc flex-col gap-1 pl-5 text-sm">
  <li>{t("panel.wizard.folder.yours")}</li>
  <li>{t("panel.wizard.folder.safe", { app })}</li>
</ul>

<section class="flex flex-col gap-2 rounded-md border border-border bg-surface p-3" aria-labelledby="{uid}-label">
  <h4 id="{uid}-label" class="label-caps">{kept ? t("panel.wizard.folder.kept_title") : isDefault ? t("panel.wizard.folder.suggested") : t("panel.wizard.folder.chosen")}</h4>
  <p class="font-mono text-[13px] break-all">{path ?? "…"}</p>
  {#if !kept}
    <div class="flex flex-wrap gap-2">
      <button type="button" class="btn" onclick={onchoose}>{t("panel.wizard.folder.choose")}</button>
      {#if !isDefault}
        <button type="button" class="btn" onclick={onreset}>{t("panel.wizard.folder.use_suggested")}</button>
      {/if}
    </div>
  {/if}

  <div aria-live="polite" class="flex flex-col gap-1.5 text-[13px]">
    {#if path === null && loadError}
      <p class="text-error">{t("panel.wizard.folder.no_default")} {loadError.message ?? loadError.details}</p>
    {:else if !result && !check?.error}
      <p class="text-muted">{t("panel.wizard.folder.checking")}</p>
    {:else if check?.error}
      <p class="text-error">{t("panel.wizard.folder.check_failed")} {check.error.message ?? check.error.details}</p>
    {:else if result?.problem}
      <p class="flex items-start gap-2 text-error">
        <span class="mt-0.5 shrink-0"><Icon name="warn" /></span>
        <span>{t(folderProblemKey(result.problem, kept), { app })}</span>
      </p>
      {#if kept}
        <!-- A kept folder cannot be changed here: what clashes is put right elsewhere, then checked again. -->
        <button type="button" class="btn self-start" onclick={onrecheck}>{t("panel.wizard.folder.recheck")}</button>
      {/if}
    {:else if result}
      {#if result.free_bytes !== null && result.total_bytes !== null}
        <p class="text-text-2">{t("panel.wizard.folder.free", { free: formatBytes(result.free_bytes), total: formatBytes(result.total_bytes) })}</p>
      {/if}
      {#if kept && !result.exists}
        <div class="flex flex-col items-start gap-2">
          <p class="flex items-start gap-2 text-error">
            <span class="mt-0.5 shrink-0"><Icon name="warn" /></span>
            <span>{t("panel.wizard.folder.kept_missing", { app })}</span>
          </p>
          <button type="button" class="btn" onclick={onrecheck}>{t("panel.wizard.folder.recheck")}</button>
        </div>
      {:else if !kept}
        <p class="text-text-2">{result.exists ? t("panel.wizard.folder.exists") : t("panel.wizard.folder.made")}</p>
      {/if}
      {#if result.cloud_synced}
        <p class="flex items-start gap-2 rounded-md bg-warn/15 px-2.5 py-2 text-text">
          <span class="mt-0.5 shrink-0 text-warn"><Icon name="warn" /></span>
          <span>{t("panel.wizard.folder.cloud_synced", { app })}</span>
        </p>
      {/if}
      {#if kept && result.holds_files}
        {#if check?.size === undefined}
          <p class="text-muted">{t("panel.wizard.folder.size_counting")}</p>
        {:else if check.size}
          <p class="text-text-2">{t("panel.wizard.folder.size", { size: formatBytes(check.size) })}</p>
        {/if}
      {:else if result.holds_files}
        <p class="flex items-start gap-2 rounded-md bg-warn/15 px-2.5 py-2 text-text">
          <span class="mt-0.5 shrink-0 text-warn"><Icon name="warn" /></span>
          <span>{t("panel.wizard.folder.holds_files", { app })}</span>
        </p>
        {#if check?.size === undefined}
          <p class="text-muted">{t("panel.wizard.folder.size_counting")}</p>
        {:else if check.size}
          <p class="text-text-2">{t("panel.wizard.folder.size", { size: formatBytes(check.size) })}</p>
        {/if}
      {/if}
    {/if}
  </div>
</section>

<p class="text-[13px] text-text-2">{t(kept ? "panel.wizard.folder.kept_fixed" : "panel.wizard.folder.later", { app })}</p>
{#if kept}
  <div class="flex flex-col items-start gap-2 rounded-md border border-border bg-surface p-3">
    <p class="text-[13px]">{t("panel.wizard.folder.afresh_hint", { app })}</p>
    <button type="button" class="btn" onclick={onafresh}>{t("panel.add.afresh")}</button>
  </div>
{/if}
