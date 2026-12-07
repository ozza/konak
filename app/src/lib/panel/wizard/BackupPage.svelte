<script lang="ts">
  import { t } from "$lib/i18n";
  import { appName, formatBytes, type Manifest } from "../api";
  import { appText } from "./pages";

  // Only the app's own content folders are offered here, unticked; Konak's shared folders are
  // chosen in Settings > Backups. App settings and databases are always in the backups.
  let { entry, checked = $bindable(), sizes }: { entry: Manifest; checked: boolean; sizes: (number | null)[] } = $props();

  const uid = $props.id();
  const app = $derived(appName(entry.id));
  const size = $derived(sizes.reduce<number>((sum, s) => sum + (s ?? 0), 0));
</script>

<p class="text-sm">{appText(entry.id, "backup", "backup.intro", { app })}</p>

<div class="flex items-start gap-3 rounded-md border border-border bg-surface p-3">
  <input id="{uid}-include" type="checkbox" bind:checked aria-describedby="{uid}-cost" class="mt-0.5 size-4 shrink-0 accent-accent" />
  <div class="flex flex-col gap-1">
    <label for="{uid}-include" class="text-sm font-medium">{t("panel.wizard.backup.include", { app })}</label>
    <p id="{uid}-cost" class="text-[13px] text-text-2">
      {size > 0 ? t("panel.wizard.backup.size_now", { size: formatBytes(size) }) : t("panel.wizard.backup.size_empty")}
    </p>
  </div>
</div>

<ul class="flex list-disc flex-col gap-1 pl-5 text-[13px] text-text-2">
  <li>{t("panel.wizard.backup.leave_off")}</li>
  <li>{t("panel.wizard.backup.libraries")}</li>
  <li>{t("panel.wizard.backup.later")}</li>
</ul>
