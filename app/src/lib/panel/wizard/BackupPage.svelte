<script lang="ts">
  import { t } from "#lib/i18n.ts";
  import { appName, formatBytes, type Manifest, type Settings } from "../api";
  import { backupMode } from "./pages";

  // Only the app's own content folders are offered here, unticked; Konak's shared folders are
  // chosen in Settings > Backups. The page says what Konak's backups do today: none set up, every
  // app, or only the apps the user picked (ticking the box adds this app to them).
  let {
    entry,
    checked = $bindable(),
    before,
    settings,
    unread,
    sizes,
  }: {
    entry: Manifest;
    checked: boolean;
    /** The app's files were already in the backups before this install. */
    before: boolean;
    /** Null while they are read, or when they cannot be. */
    settings: Settings["backup"] | null;
    /** The settings could not be read: no choice is offered (Install leaves it as it is). */
    unread: boolean;
    /** Each content folder's size: undefined while counting, null when unknown. */
    sizes: (number | null | undefined)[];
  } = $props();

  const uid = $props.id();
  const app = $derived(appName(entry.id));
  // A selection that already names the app (kept after its removal) backs up its settings and databases.
  const backups = $derived.by(() => {
    const mode = backupMode(settings);
    return mode === "some" && settings?.include.apps.includes(entry.id) ? "some_in" : mode;
  });
  const counting = $derived(sizes.some((s) => s === undefined));
  const size = $derived(sizes.reduce<number>((sum, s) => sum + (s ?? 0), 0));
</script>

{#if unread}
  <!-- Without the settings no choice can be applied: none is offered. -->
  <p class="text-sm">{t("panel.wizard.backup.state_unread", { app })}</p>
{:else}
{#if backups}
  <p class="text-sm">{t(`panel.wizard.backup.state_${backups}`, { app })}</p>
{/if}

{#if before}
  <p class="text-sm">{t("panel.wizard.backup.before", { app })}</p>
{/if}

<div class="flex items-start gap-3 rounded-md border border-border bg-surface p-3">
  <input id="{uid}-include" type="checkbox" bind:checked disabled={!settings} aria-describedby="{uid}-cost" class="mt-0.5 size-4 shrink-0 accent-accent" />
  <div class="flex flex-col gap-1">
    <label for="{uid}-include" class="text-sm font-medium">{t("panel.wizard.backup.include", { app })}</label>
    <p id="{uid}-cost" class="text-[13px] text-text-2">
      {counting ? t("panel.wizard.backup.size_counting") : size > 0 ? t("panel.wizard.backup.size_now", { size: formatBytes(size) }) : t("panel.wizard.backup.size_empty")}
    </p>
  </div>
</div>

<ul class="flex list-disc flex-col gap-1 pl-5 text-[13px] text-text-2">
  <li>{t("panel.wizard.backup.leave_off")}</li>
  <li>{t("panel.wizard.backup.libraries")}</li>
  <li>{t("panel.wizard.backup.later")}</li>
</ul>
{/if}
