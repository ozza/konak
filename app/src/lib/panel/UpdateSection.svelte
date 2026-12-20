<script lang="ts">
  import { onMount } from "svelte";
  import { t, locale } from "#lib/i18n.ts";
  import StepList from "#lib/StepList.svelte";
  import { appName, asBefore, canUndo, formatBytes, releaseNotes, rowStates, undoDeadline, updateSteps, type AppInfo, type Failure, type Op, type PendingApp, type UpdateRun } from "./api";
  import Dialog from "./Dialog.svelte";
  import Icon from "./Icon.svelte";
  import UpdateDialog from "./UpdateDialog.svelte";

  // The app page's update section: an offered update, the notices for apps Konak cannot update,
  // a running update's steps and how it ended, Undo while the snapshot is kept, and the notice for an
  // app an unfinished update or Undo left offline (from `pending_updates`, so it survives a reload).
  // Says nothing for an app that is up to date with nothing to undo.
  let {
    app,
    info,
    busy,
    run,
    failure,
    onupdate,
    onundo,
    ondismiss,
  }: {
    app: AppInfo;
    info: PendingApp | undefined;
    busy: Op | undefined;
    run: UpdateRun | undefined;
    /** The failure of `run`, shown here instead of the page's generic failure note. */
    failure: Failure | undefined;
    onupdate: (args: { to: number; acceptedBreaking: number[]; expectedFrom: number | null }) => void;
    onundo: () => void;
    ondismiss: () => void;
  } = $props();

  let label = $derived(appName(app.id));
  let stopped = $derived(app.stopped || app.status === "stopped");
  let pending = $derived(info?.pending ?? { kind: "up_to_date" as const });
  let steps = $derived(updateSteps(pending));
  let last = $derived(info?.last_update ?? null);
  // The Undo window closes while the page is open: the clock is read once a minute.
  let now = $state(Date.now() / 1000);
  onMount(() => {
    const timer = setInterval(() => (now = Date.now() / 1000), 60_000);
    return () => clearInterval(timer);
  });
  let undoable = $derived(canUndo(last, now));
  let skipped = $derived(!!steps && info?.skipped_revision === steps[steps.length - 1].to);
  // While an operation runs on the app (its own update or Undo, or one the panel learned of only after a
  // reload), it may be offline on purpose; the notice is for what is left after.
  let offline = $derived(info?.offline && run?.state !== "running" && !busy ? (info.offline_cause ?? "no_snapshot") : null);
  let shown = $derived(!!offline || !!run || pending.kind !== "up_to_date" || undoable);
  let confirming = $state<PendingApp | null>(null);
  let undoing = $state(false);
  const uid = $props.id();

  const revision = (r: number | null) => (r === null ? t("panel.mcp.update.unknown") : String(r));
  const date = (unix: number) => new Date(unix * 1000).toLocaleDateString(locale, { day: "numeric", month: "short", year: "numeric" });
  function rowLabel(id: string): string {
    const [step, rev] = id.split(":");
    return rev ? t("panel.update.step.render", { rev }) : t(`panel.update.step.${step}`);
  }
  // A new app selection closes the dialogs (the status refresh hands in a new `app` every 5 s).
  let appId = $derived(app.id);
  $effect(() => {
    void appId;
    confirming = null;
    undoing = false;
  });
  $effect(() => {
    if (!undoable) undoing = false;
  });
</script>

{#if shown}
  <section id="update" aria-labelledby="{uid}-title" class="card">
    <h2 id="{uid}-title" tabindex="-1" class="label-caps focus-visible:outline-2 focus-visible:outline-link">{t("panel.update.title")}</h2>

    {#if offline}
      <p class="flex items-start gap-2 rounded-md border border-error-border bg-error-bg p-3 text-sm" role="alert">
        <span class="mt-0.5 text-error"><Icon name="warn" /></span>{t(`panel.update.offline.${offline}`, { app: label })}
      </p>
    {/if}

    {#if run}
      <div class="flex flex-col gap-2">
        <p class="text-sm font-medium" role="status">
          {t(`panel.update.run.${run.op}.${run.state}`)}
          {#if asBefore(run) && !offline}{t("panel.update.run.update.as_before")}{/if}
        </p>
        {#if failure && run.state === "failed"}
          <div class="rounded-md border border-error-border bg-error-bg p-3 text-sm" role="alert">
            {#if failure.message}
              <p>{failure.message}</p>
            {:else if failure.details}
              <details>
                <summary class="cursor-pointer">{t("errors.details")}</summary>
                <pre class="mt-2 text-xs break-all whitespace-pre-wrap">{failure.details}</pre>
              </details>
            {/if}
            <button type="button" class="mt-2 text-xs underline focus-visible:outline-2 focus-visible:outline-accent" onclick={ondismiss}>{t("panel.dismiss")}</button>
          </div>
        {/if}
        <StepList steps={rowStates(run)} label={rowLabel} />
      </div>
    {/if}

    {#if steps && run?.state !== "running"}
      {const target = $derived(steps[steps.length - 1])}
      <div class="flex flex-col gap-2.5">
        <div class="flex flex-wrap items-center gap-2">
          <p class="text-sm font-semibold">{t(skipped ? "panel.update.skipped_heading" : "panel.update.available", { from: revision(steps[0].from), to: String(target.to) })}</p>
          {#if steps.some((s) => s.security)}
            <span class="inline-flex items-center gap-1 rounded-full bg-ok-bg px-2.5 py-0.5 text-xs font-semibold text-ok"><Icon name="lock" size={12} />{t("panel.update.badge.security")}</span>
          {/if}
          {#if steps.some((s) => s.breaking)}
            <span class="inline-flex items-center gap-1 rounded-full bg-error/15 px-2.5 py-0.5 text-xs font-semibold text-error"><Icon name="warn" size={12} />{t("panel.update.badge.breaking")}</span>
          {/if}
        </div>
        {#if pending.kind === "unknown_version"}<p class="text-[13px]">{t("panel.update.unknown_version", { to: String(target.to) })}</p>{/if}
        {#if skipped}<p class="text-[13px] text-muted">{t("panel.update.skipped")}</p>{/if}
        <details class="text-[13px]">
          <summary class="cursor-pointer font-medium text-link">{t("panel.update.notes")}</summary>
          <ul class="mt-2 flex flex-col gap-2">
            {#each steps as step (step.to)}
              {const notes = $derived(releaseNotes(app.id, step.to))}
              <li>
                <span class="font-medium">{t("panel.mcp.update.step", { from: revision(step.from), to: String(step.to) })}</span>
                <p class={notes ? "" : "text-muted"}>{notes ?? t("panel.update.notes_none")}</p>
              </li>
            {/each}
          </ul>
        </details>
        <p class="text-[13px] text-muted">
          {#if info?.estimate.downtime_s != null}{t("panel.mcp.update.downtime", { minutes: String(Math.max(1, Math.ceil(info.estimate.downtime_s / 60))) })}{/if}
          <!-- An offer with steps always has its disk estimate (`updates::pending_apps`). -->
          {#if info?.estimate.disk_bytes != null}{t("panel.mcp.update.disk", { size: formatBytes(info.estimate.disk_bytes) })}{/if}
        </p>
        {#if stopped}<p id="{uid}-stopped" class="text-[13px] text-muted">{t("panel.update.stopped")}</p>{/if}
        <div>
          <button type="button" class="btn-primary" disabled={!!busy || stopped || !!offline} aria-describedby={stopped ? `${uid}-stopped` : undefined} onclick={() => (confirming = info ?? null)}>
            <Icon name="restart" />{t("panel.update.button", { to: String(target.to) })}
          </button>
        </div>
      </div>
    {:else if pending.kind === "no_path"}
      <p class="text-[13px]">{t("panel.update.no_path", { rev: String(pending.installed) })}</p>
    {:else if pending.kind === "record_newer"}
      <p class="text-[13px]">{t("panel.update.record_newer")}</p>
    {:else if pending.kind === "not_in_catalog"}
      <p class="text-[13px]">{t("panel.update.not_in_catalog")}</p>
    {/if}

    {#if undoable && last}
      <div class="flex flex-wrap items-center gap-3 {offline || run || pending.kind !== 'up_to_date' ? 'border-t border-border pt-3.5' : ''}">
        <p class="min-w-0 flex-[1_1_280px] text-[13px]">
          {t("panel.update.undo.available", { from: revision(last.from), to: String(last.to), date: date(last.unix), until: undoDeadline(last, locale) })}
        </p>
        <button type="button" class="btn" disabled={!!busy || !!offline} onclick={() => (undoing = true)}><Icon name="back" />{t("panel.update.undo.button")}</button>
      </div>
    {/if}
  </section>
{/if}

<UpdateDialog
  update={confirming}
  onclose={() => (confirming = null)}
  onconfirm={(args) => {
    confirming = null;
    onupdate(args);
  }}
/>

<Dialog open={undoing} title={t("panel.update.undo.title", { app: label })} onclose={() => (undoing = false)}>
  {#if last}
    <p class="text-sm">{t("panel.update.undo.body", { app: label, from: revision(last.from) })}</p>
    <p class="rounded-md border border-error-border bg-error-bg p-3 text-sm">
      <span aria-hidden="true" class="mr-1">⚠</span>{t("panel.update.undo.warning")}
    </p>
    {#if stopped}<p class="text-sm font-medium">{t("panel.update.undo.stopped")}</p>{/if}
  {/if}
  {#snippet actions()}
    <!-- svelte-ignore a11y_autofocus -->
    <button type="button" class="btn" autofocus onclick={() => (undoing = false)}>{t("panel.update.undo.cancel")}</button>
    <button
      type="button"
      class="btn-danger"
      onclick={() => {
        undoing = false;
        onundo();
      }}>{t("panel.update.undo.confirm")}</button
    >
  {/snippet}
</Dialog>
