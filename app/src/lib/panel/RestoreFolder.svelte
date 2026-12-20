<script lang="ts">
  import { t } from "#lib/i18n.ts";
  import { formatBytes, type ErrorText, type FolderCheck } from "./api";
  import Icon from "./Icon.svelte";
  import { folderProblemKey } from "./wizard/pages";

  // Where one content entry of an app new to this PC goes in a restore: the folder, the way to change
  // it, and its check (the install wizard's texts).
  let {
    app,
    label,
    path,
    isDefault,
    check,
    sharedWith,
    restoringFiles,
    disabled,
    onchoose,
    onreset,
  }: {
    /** The app's display name. */
    app: string;
    label: string;
    path: string;
    isDefault: boolean;
    /** The check of `path`; `result` and `error` both null while it runs; `unknown`: this Konak
     *  does not know the entry, so nothing can be chosen and its files go to the default. */
    check: { result: FolderCheck | null; error: ErrorText | null; unknown?: boolean } | null;
    /** Another app of this restore whose chosen folder overlaps this one. */
    sharedWith: string | null;
    /** The app's backed-up files go into this folder too. */
    restoringFiles: boolean;
    disabled: boolean;
    onchoose: () => void;
    onreset: () => void;
  } = $props();

  const uid = $props.id();
  const result = $derived(check?.result ?? null);
</script>

<section class="flex flex-col gap-2 rounded-md border border-border bg-surface p-3" aria-labelledby="{uid}-label">
  <h4 id="{uid}-label" class="text-sm font-medium">{label}</h4>
  {#if check?.unknown}
    <p class="text-[13px] text-text-2" role="status">{t("errors.folder_entry_unknown")}</p>
  {:else}
    <p class="text-xs text-muted">{isDefault ? t("panel.wizard.folder.suggested") : t("panel.wizard.folder.chosen")}</p>
    <p class="font-mono text-[13px] break-all">{path}</p>
    <div class="flex flex-wrap gap-2">
      <button type="button" class="btn" {disabled} onclick={onchoose}>{t("panel.wizard.folder.choose")}</button>
      {#if !isDefault}
        <button type="button" class="btn" {disabled} onclick={onreset}>{t("panel.wizard.folder.use_suggested")}</button>
      {/if}
    </div>
    <div aria-live="polite" class="flex flex-col gap-1.5 text-[13px]">
      {#if sharedWith}
        <p class="flex items-start gap-2 text-error">
          <span class="mt-0.5 shrink-0"><Icon name="warn" /></span>
          <span>{t("panel.restore.where_shared", { other: sharedWith })}</span>
        </p>
      {:else if !result && !check?.error}
        <p class="text-muted">{t("panel.wizard.folder.checking")}</p>
      {:else if check?.error}
        <p class="text-error">{t("panel.wizard.folder.check_failed")} {check.error.message ?? check.error.details}</p>
      {:else if result?.problem}
        <p class="flex items-start gap-2 text-error">
          <span class="mt-0.5 shrink-0"><Icon name="warn" /></span>
          <span>{t(folderProblemKey(result.problem, false), { app })}</span>
        </p>
      {:else if result}
        {#if result.free_bytes !== null && result.total_bytes !== null}
          <p class="text-text-2">{t("panel.wizard.folder.free", { free: formatBytes(result.free_bytes), total: formatBytes(result.total_bytes) })}</p>
        {/if}
        <p class="text-text-2">{result.exists ? t("panel.wizard.folder.exists") : t("panel.restore.where_made")}</p>
        {#if result.cloud_synced}
          <p class="flex items-start gap-2 rounded-md bg-warn/15 px-2.5 py-2 text-text">
            <span class="mt-0.5 shrink-0 text-warn"><Icon name="warn" /></span>
            <span>{t("panel.wizard.folder.cloud_synced", { app })}</span>
          </p>
        {/if}
        {#if result.holds_files}
          <p class="flex items-start gap-2 rounded-md bg-warn/15 px-2.5 py-2 text-text">
            <span class="mt-0.5 shrink-0 text-warn"><Icon name="warn" /></span>
            <span>{restoringFiles ? t("panel.restore.where_holds_files", { app }) : t("panel.wizard.folder.holds_files", { app })}</span>
          </p>
        {/if}
      {/if}
    </div>
  {/if}
</section>
