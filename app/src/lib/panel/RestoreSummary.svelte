<script lang="ts">
  import { has, t } from "#lib/i18n.ts";
  import { appName, errorText, type BackupProgress, type FolderResult } from "./api";

  // What a finished restore brought back, renamed, skipped or could not restore.
  let { summary }: { summary: NonNullable<BackupProgress["summary"]> } = $props();

  const message = (e: string) => errorText(e).message ?? errorText(e).details;
  const note = (code: string) => (has(`panel.restore.note.${code}`) ? t(`panel.restore.note.${code}`) : code);
  // Empty user folders: shown next to the app's failure, or on their own for a restored app.
  const missing = $derived(summary.files_missing ?? []);
  const failedIds = $derived(summary.failed.map((f) => f.id));
  const count = (r: FolderResult) => r.written + r.identical + r.kept_both + r.replaced + r.failed;
  const folder = (r: FolderResult) => r.unfinished && !count(r) ? t("panel.restore.folder_not_restored") : t("panel.restore.folder_result", { written: r.written, identical: r.identical, kept: r.kept_both, replaced: r.replaced, failed: r.failed });
</script>

<div class="flex flex-col gap-2 text-sm">
  {#if summary.restored.length}
    <ul class="flex flex-col gap-1">
      {#each summary.restored as r (r.id)}
        <li><span class="text-ok" aria-hidden="true">● </span>{appName(r.id)} · <span class="font-mono text-xs">{r.name}.local</span>
          {#if r.renamed_from}<span class="block pl-4 text-xs text-muted">{t("panel.restore.renamed", { from: r.renamed_from, to: r.name })}</span>{/if}
        </li>
      {/each}
    </ul>
  {/if}
  {#if summary.failed.length}
    <ul class="flex flex-col gap-1">
      {#each summary.failed as f (f.id)}
        <li>
          <!-- An app a cancel left as it was is not an error. -->
          {const tone = $derived(f.error === "restore_cancelled" ? "text-muted" : "text-error")}
          <span class={tone} aria-hidden="true">{f.error === "restore_cancelled" ? "–" : "✕"} </span>{appName(f.id)}: <span class={tone}>{message(f.error)}</span>
          {#each missing.filter((m) => m.id === f.id) as m (m.folder)}<span class="block pl-4 text-xs">{t("panel.restore.files_missing", { app: appName(m.id) })} <span class="font-mono break-all select-all">{m.folder}</span></span>{/each}
          {const files = $derived(summary.content[f.id])}
          {#if files && files.written + files.kept_both + files.replaced > 0}<span class="block pl-4 text-xs text-muted">{t("panel.restore.files_stay")}</span>{/if}
          {#if f.detail || f.log}
            <details class="mt-1 pl-4 text-xs">
              <summary class="cursor-pointer text-muted">{t("errors.details")}</summary>
              {#if f.detail}<pre class="mt-1 font-mono break-all whitespace-pre-wrap">{f.detail}</pre>{/if}
              {#if f.log}<p class="mt-1">{t("panel.restore.log_saved")} <span class="font-mono break-all select-all">{f.log}</span></p>{/if}
            </details>
          {/if}
        </li>
      {/each}
    </ul>
  {/if}
  {#each Object.entries(summary.libraries) as [l, r] (l)}<p>{has(`panel.restore.${l}_done`) ? t(`panel.restore.${l}_done`) : l}: {folder(r)}{#if r.unfinished && count(r)} <span class="block text-xs text-warn-text">{t("panel.restore.folder_unfinished")}</span>{/if}{#if r.error} <span class="block text-xs text-error">{message(r.error)}</span>{/if}</p>{/each}
  {#each Object.entries(summary.content) as [a, r] (a)}<p>{t("panel.restore.content_done", { app: appName(a) })}: {folder(r)}{#if r.unfinished && count(r)} <span class="block text-xs text-warn-text">{t("panel.restore.folder_unfinished")}</span>{/if}{#if r.error} <span class="block text-xs text-error">{message(r.error)}</span>{/if}</p>{/each}
  {#each missing.filter((m) => !failedIds.includes(m.id)) as m (m.id + m.folder)}<p class="text-xs">{t("panel.restore.files_missing", { app: appName(m.id) })} <span class="font-mono break-all select-all">{m.folder}</span></p>{/each}
  {#each summary.notes as n (n)}<p class="text-xs text-muted">{note(n)}</p>{/each}
</div>
