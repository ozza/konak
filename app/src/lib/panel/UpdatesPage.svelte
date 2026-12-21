<script lang="ts">
  import { t } from "#lib/i18n.ts";
  import { appName, offered, updateSteps, type KonakUpdate, type PendingApp } from "./api";
  import AppTile from "./AppTile.svelte";
  import Icon from "./Icon.svelte";
  import KonakUpdateCard from "./KonakUpdateCard.svelte";

  // Every app with an update to offer, newest information from `pending_updates`; picking one opens
  // the update section of its page. Updates the user undid are listed last, marked as such.
  let { updates, konak, onopen }: { updates: PendingApp[] | null; konak: KonakUpdate | null; onopen: (id: string) => void } = $props();

  let listed = $derived((updates ?? []).filter((u) => updateSteps(u.pending)).sort((a, b) => Number(offered(b)) - Number(offered(a))));
  const revision = (r: number | null) => (r === null ? t("panel.mcp.update.unknown") : String(r));
</script>

<section aria-labelledby="updates-title" class="flex flex-col gap-5">
  <div class="flex flex-col gap-1">
    <h1 id="updates-title" class="text-2xl font-bold tracking-tight">{t("panel.updates.title")}</h1>
    <p class="text-[13px] text-muted">{t("panel.updates.intro")}</p>
  </div>

  <KonakUpdateCard status={konak} />

  {#if updates === null}
    <p class="text-sm text-muted" role="status">{t("panel.loading")}</p>
  {:else if listed.length === 0}
    <p class="card text-[13px] text-muted">{konak?.offer ? t("panel.updates.none_apps") : t("panel.updates.none")}</p>
  {:else}
    <ul class="flex flex-col gap-2">
      {#each listed as u (u.id)}
        {const steps = $derived(updateSteps(u.pending) ?? [])}
        <li>
          <button
            type="button"
            class="flex w-full items-center gap-3 rounded-xl border border-border bg-panel px-4 py-3 text-left shadow-card hover:bg-raised focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-link"
            onclick={() => onopen(u.id)}
          >
            <AppTile id={u.id} />
            <span class="flex min-w-0 flex-1 flex-col gap-0.5">
              <span class="text-sm font-semibold">{appName(u.id)}</span>
              <span class="text-xs text-muted">
                {t("panel.mcp.update.step", { from: revision(steps[0].from), to: String(steps[steps.length - 1].to) })}
                {#if steps.some((s) => s.security)} · {t("panel.update.badge.security")}{/if}
                {#if steps.some((s) => s.breaking)} · {t("panel.update.badge.breaking")}{/if}
                {#if !offered(u)} · {t("panel.updates.undone")}{/if}
              </span>
            </span>
            <span class="text-muted"><Icon name="forward" /></span>
          </button>
        </li>
      {/each}
    </ul>
  {/if}
</section>
