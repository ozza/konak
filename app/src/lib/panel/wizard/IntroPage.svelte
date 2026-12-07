<script lang="ts">
  import { t } from "$lib/i18n";
  import { appDescription, appName, formatBytes, type HostInfo, type Manifest } from "../api";
  import Icon from "../Icon.svelte";
  import { contentOf, libraryName, librariesOf, memoryFits } from "./pages";

  let { entry, host }: { entry: Manifest; host: HostInfo | null } = $props();

  const app = $derived(appName(entry.id));
  const need = $derived(formatBytes(entry.min_ram_mb * 1_048_576));
  const total = $derived(host?.memory?.total_bytes ?? null);
  const pc = $derived(host?.pc_memory_bytes ?? null);
  const fits = $derived(memoryFits(entry, pc, total));
  const memoryText = $derived(
    host === null
      ? t("panel.wizard.intro.memory_checking")
      : fits === "low"
      ? t("panel.wizard.intro.memory_low", { app, need, total: formatBytes(pc ?? 0) })
      : fits === null
      ? t("panel.wizard.intro.memory_unknown", { app, need })
      : t(fits === "fits" ? "panel.wizard.intro.memory_ok" : "panel.wizard.intro.memory_wsl_short", { app, need, total: formatBytes(total ?? 0) }),
  );
  const setup = $derived([
    t("panel.wizard.intro.setup_address", { app, name: entry.default_name }),
    ...contentOf(entry).map(() => t("panel.wizard.intro.setup_folder", { app })),
    ...librariesOf(entry).map((s) => t("panel.wizard.intro.setup_library", { folder: libraryName(s.library) })),
  ]);
</script>

{#if appDescription(entry.id)}
  <p class="text-sm">{appDescription(entry.id)}</p>
{/if}

<section class="flex flex-col gap-1.5" aria-labelledby="intro-memory">
  <h4 id="intro-memory" class="label-caps">{t("panel.wizard.intro.memory_title")}</h4>
  {#if fits === "low"}
    <div role="alert" class="flex items-start gap-2.5 rounded-md border border-error-border bg-error-bg p-3 text-sm">
      <span class="mt-0.5 shrink-0 text-error"><Icon name="warn" /></span>
      <div class="flex flex-col gap-1">
        <p class="font-medium">{t("panel.wizard.intro.refused", { app })}</p>
        <p>{memoryText}</p>
      </div>
    </div>
  {:else}
    <p class="flex items-start gap-2 text-sm">
      {#if fits === "wsl_short"}
        <span class="mt-0.5 shrink-0 text-warn-title"><Icon name="warn" /></span>
      {:else}
        <span class="mt-0.5 shrink-0 {fits ? 'text-ok' : 'text-muted'}"><Icon name="check" /></span>
      {/if}
      <span>{memoryText}</span>
    </p>
  {/if}
</section>

{#if fits !== "low"}
  <section class="flex flex-col gap-1.5" aria-labelledby="intro-setup">
    <h4 id="intro-setup" class="label-caps">{t("panel.wizard.intro.setup_title")}</h4>
    <ul class="flex list-disc flex-col gap-1 pl-5 text-sm">
      {#each setup as line, i (i)}<li>{line}</li>{/each}
    </ul>
  </section>
  <p class="rounded-md bg-raised px-3 py-2.5 text-[13px] text-text-2">{t("panel.wizard.intro.nothing_yet")}</p>
{/if}
