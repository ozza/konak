<script lang="ts">
  import { t } from "$lib/i18n";
  import type { KeptApp } from "./api";
  import Dialog from "./Dialog.svelte";

  // "Start afresh": what Konak deletes of an app removed with its data kept, and the Windows
  // folders that stay. Nothing runs until the user confirms.
  let { kept, name, onclose, onconfirm }: { kept: KeptApp | null; name: string; onclose: () => void; onconfirm: () => void } = $props();
</script>

<Dialog open={!!kept} title={t("panel.afresh.title", { name })} {onclose}>
  <div class="text-sm">
    <p>{t("panel.afresh.body", { name })}</p>
    <ul class="mt-1 list-disc pl-5">
      <li>{t("panel.afresh.deleted_data")}</li>
      <li>{t("panel.afresh.deleted_copies")}</li>
      <li>{t("panel.afresh.deleted_rest")}</li>
    </ul>
  </div>
  <p class="rounded-md border border-error-border bg-error-bg p-3 text-sm">
    <span aria-hidden="true" class="mr-1">⚠</span>{t("panel.afresh.warning", { name })}
  </p>
  {#if kept?.folders.length}
    <div class="text-sm">
      <p>{t("panel.afresh.folders")}</p>
      <ul class="mt-1 list-disc pl-5 font-mono text-[13px] break-all">
        {#each kept.folders as folder (folder)}<li>{folder}</li>{/each}
      </ul>
    </div>
  {:else}
    <p class="text-sm">{t("panel.afresh.no_folders")}</p>
  {/if}
  <p class="text-sm text-muted">{t("panel.afresh.after", { name })}</p>
  {#snippet actions()}
    <!-- svelte-ignore a11y_autofocus -->
    <button type="button" class="btn" autofocus onclick={onclose}>{t("panel.afresh.cancel")}</button>
    <button type="button" class="btn-danger" onclick={onconfirm}>{t("panel.afresh.confirm")}</button>
  {/snippet}
</Dialog>
