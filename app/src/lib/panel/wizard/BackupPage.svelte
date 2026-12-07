<script lang="ts">
  import { t } from "$lib/i18n";
  import { appName, formatBytes, type Manifest, type Settings } from "../api";

  // Only the app's own content folders are offered here, unticked; Konak's shared folders are
  // chosen in Settings > Backups. The page says what Konak's backups do today: none set up, every
  // app, or only the apps the user picked (ticking the box adds this app to them).
  let {
    entry,
    checked = $bindable(),
    settings,
    sizes,
  }: {
    entry: Manifest;
    checked: boolean;
    /** Null while they are read, or when they cannot be. */
    settings: Settings["backup"] | null;
    /** Each content folder's size: undefined while counting, null when unknown. */
    sizes: (number | null | undefined)[];
  } = $props();

  const uid = $props.id();
  const app = $derived(appName(entry.id));
  const backups = $derived(!settings ? null : !settings.location || !settings.password_set ? "none" : settings.include.apps.length === 0 ? "all" : "some");
  const counting = $derived(sizes.some((s) => s === undefined));
  const size = $derived(sizes.reduce<number>((sum, s) => sum + (s ?? 0), 0));
</script>

{#if backups}
  <p class="text-sm">{t(`panel.wizard.backup.state_${backups}`, { app })}</p>
{/if}

<div class="flex items-start gap-3 rounded-md border border-border bg-surface p-3">
  <input id="{uid}-include" type="checkbox" bind:checked aria-describedby="{uid}-cost" class="mt-0.5 size-4 shrink-0 accent-accent" />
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
