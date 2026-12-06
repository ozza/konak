<script lang="ts">
  import { t } from "$lib/i18n";
  import { appName, formatBytes, releaseNotes, UNDO_DAYS, updateSteps, type PendingApp } from "./api";
  import Dialog from "./Dialog.svelte";
  import Icon from "./Icon.svelte";

  // Confirms one update: every step of the chain, a checkbox the person ticks for each breaking
  // step, and what Konak does to keep the app safe. Nothing starts until Update is clicked.
  let {
    update,
    onclose,
    onconfirm,
  }: {
    update: PendingApp | null;
    onclose: () => void;
    onconfirm: (args: { to: number; acceptedBreaking: number[]; expectedFrom: number | null }) => void;
  } = $props();

  const uid = $props.id();
  let steps = $derived(update ? (updateSteps(update.pending) ?? []) : []);
  let label = $derived(update ? appName(update.id) : "");
  let ticked = $state<number[]>([]);
  let allTicked = $derived(steps.every((s) => !s.breaking || ticked.includes(s.to)));
  const revision = (r: number | null) => (r === null ? t("panel.mcp.update.unknown") : String(r));

  // Each time the dialog opens, every breaking step starts unticked.
  let openFor = $derived(update?.id ?? null);
  $effect(() => {
    void openFor;
    ticked = [];
  });

  function confirm() {
    if (!allTicked || steps.length === 0) return;
    // The chain starts where the person saw it start; the backend refuses when the app has moved since.
    onconfirm({ to: steps[steps.length - 1].to, acceptedBreaking: steps.filter((s) => s.breaking).map((s) => s.to), expectedFrom: steps[0].from });
  }
</script>

<Dialog open={!!update && steps.length > 0} title={t("panel.update.dialog.title", { app: label })} {onclose}>
  {#if update && steps.length > 0}
    <p class="text-sm">{t("panel.update.dialog.intro", { app: label, from: revision(steps[0].from), to: String(steps[steps.length - 1].to) })}</p>
    <ol class="flex flex-col divide-y divide-border rounded-lg border border-border bg-raised text-sm" aria-label={t("panel.update.dialog.steps")}>
      {#each steps as step (step.to)}
        {@const notes = releaseNotes(update.id, step.to)}
        <li class="flex flex-col gap-1.5 px-3 py-2.5">
          <span class="font-medium">{t("panel.mcp.update.step", { from: revision(step.from), to: String(step.to) })}</span>
          {#if step.security}<span class="text-[13px] text-muted">{t("panel.mcp.update.security")}</span>{/if}
          <p class="text-[13px] {notes ? '' : 'text-muted'}">{notes ?? t("panel.update.notes_none")}</p>
          {#if step.breaking}
            <p class="flex items-start gap-1.5 text-[13px] text-error"><span class="mt-0.5"><Icon name="warn" size={14} /></span>{t("panel.mcp.update.breaking")}</p>
            <label class="flex items-center gap-2 text-[13px] font-medium">
              <input
                type="checkbox"
                checked={ticked.includes(step.to)}
                onchange={(e) => (ticked = e.currentTarget.checked ? [...ticked, step.to] : ticked.filter((r) => r !== step.to))}
                class="size-4 shrink-0 accent-accent"
                aria-describedby="{uid}-tick"
              />
              {t("panel.mcp.update.accept")}
            </label>
          {/if}
        </li>
      {/each}
    </ol>
    <p class="text-sm">{t("panel.update.dialog.snapshot")} {t("panel.update.dialog.undo", { days: UNDO_DAYS })}</p>
    <p class="text-[13px] text-muted">
      {#if update.estimate.downtime_s !== null}{t("panel.mcp.update.downtime", { minutes: String(Math.max(1, Math.ceil(update.estimate.downtime_s / 60))) })}{/if}
      {update.estimate.disk_bytes === null ? t("panel.mcp.update.disk_unknown") : t("panel.mcp.update.disk", { size: formatBytes(update.estimate.disk_bytes) })}
    </p>
    <p id="{uid}-tick" class="text-sm font-medium" aria-live="polite">{allTicked ? "" : t("panel.update.dialog.tick_all")}</p>
  {/if}
  {#snippet actions()}
    <!-- svelte-ignore a11y_autofocus -->
    <button type="button" class="btn" autofocus onclick={onclose}>{t("panel.update.dialog.cancel")}</button>
    <button type="button" class="btn-primary" disabled={!allTicked} onclick={confirm}>{t("panel.update.dialog.confirm")}</button>
  {/snippet}
</Dialog>
