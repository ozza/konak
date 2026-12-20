<script lang="ts">
  import { t } from "#lib/i18n.ts";
  import { appName, type Failure, type Manifest } from "../api";
  import FailureNote from "../FailureNote.svelte";
  import { libraryName, type Page } from "./pages";

  let {
    entry,
    list,
    folders,
    name,
    portSuffix,
    backup,
    installing,
    failure,
    ondismiss,
  }: {
    entry: Manifest;
    list: Page[];
    folders: Record<string, string>;
    name: string;
    portSuffix: string;
    /** Null while the backup settings are not read: Install leaves the choice as it is. */
    backup: boolean | null;
    installing: boolean;
    failure: Failure | undefined;
    ondismiss: () => void;
  } = $props();

  const app = $derived(appName(entry.id));
  // Every choice in the order of the pages.
  const rows = $derived(
    list.flatMap((p): { key: string; label: string; value: string; mono?: boolean }[] => {
      const key = p.id;
      if (p.kind === "folder") return [{ key, label: t("panel.wizard.summary.folder", { app }), value: folders[p.storage.var] ?? "…", mono: true }];
      if (p.kind === "library") {
        const access = t(p.storage.access === "rw" ? "panel.wizard.summary.reads_writes" : "panel.wizard.summary.reads");
        return [{ key, label: t("panel.wizard.summary.library", { folder: libraryName(p.storage.library) }), value: `${folders[p.storage.var] ?? "…"} (${access})`, mono: true }];
      }
      if (p.kind === "address") return [{ key, label: t("panel.wizard.summary.address"), value: `${name}.local${portSuffix}`, mono: true }];
      if (p.kind === "backup") return [{ key, label: t("panel.wizard.summary.backup"), value: t(backup === null ? "panel.wizard.summary.backup_unchanged" : backup ? "panel.wizard.summary.backup_yes" : "panel.wizard.summary.backup_no") }];
      return [];
    }),
  );
</script>

<p class="text-sm">{t("panel.wizard.summary.intro")}</p>

<dl class="flex flex-col rounded-md border border-border bg-surface">
  {#each rows as r (r.key)}
    <div class="flex flex-col gap-0.5 border-b border-border-soft px-3 py-2.5 last:border-0">
      <dt class="text-xs text-muted">{r.label}</dt>
      <dd class="text-[13px] break-all {r.mono ? 'font-mono' : ''}">{r.value}</dd>
    </div>
  {/each}
</dl>

{#if failure}
  <FailureNote {failure} {ondismiss} />
{/if}

{#if installing}
  <div role="status" class="flex flex-col gap-2">
    <p class="text-[13px] font-medium">{t("install.running")}</p>
    <div class="h-1.5 overflow-hidden rounded-full bg-border"><div class="h-full w-1/3 animate-pulse rounded-full motion-reduce:animate-none bg-accent"></div></div>
    <p class="text-xs text-muted">{t("panel.wizard.summary.installing")}</p>
  </div>
{:else}
  <p class="text-[13px] text-text-2">{t("panel.wizard.summary.after", { app })}</p>
{/if}
