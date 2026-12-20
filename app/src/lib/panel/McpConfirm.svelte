<script lang="ts">
  import { invoke } from "@tauri-apps/api/core";
  import { listen } from "@tauri-apps/api/event";
  import { onMount, tick } from "svelte";
  import { locale, t } from "#lib/i18n.ts";
  import { appName, backupLines, errorText, formatBytes, type BackupChoice, releaseNotes, UNDO_DAYS } from "./api";
  import Dialog from "./Dialog.svelte";
  import Icon from "./Icon.svelte";

  // A request from an AI agent through Konak's MCP server. Nothing runs until the user approves this
  // exact request; Escape, closing the dialog and the backend's timeout all deny it.
  type Request = {
    id: string;
    requester: string | null;
    op: "install" | "remove" | "start" | "stop" | "restart" | "rename" | "claim" | "update" | "backup";
    app: string;
    name: string | null;
    delete_data: boolean;
    update: UpdatePlan | null;
    backup: BackupChoice | null;
    disk_bytes: number | null;
    expires_unix: number;
  };
  type Step = { from: number | null; to: number; breaking: boolean; security: boolean };
  type UpdatePlan = { from: number | null; to: number; steps: Step[]; accepted_breaking: number[]; downtime_s: number };

  // Approve is armed only after the request has been on screen this long, and every new request
  // moves focus back to Deny, so a click or key meant for one request never lands on another.
  const ARM_MS = 1500;

  let pending = $state<Request | null>(null);
  let now = $state(Date.now());
  let armed = $state(false);
  let denyButton = $state<HTMLButtonElement>();
  let answerError = $state<string | null>(null);
  // Requests were denied too often: until then the backend denies new ones without a dialog. The
  // backend sends how many denials within how many minutes cause it, for the text.
  type Pause = { until_unix: number; count: number; minutes: number };
  let paused = $state<Pause | null>(null);
  // The requester names itself (its file name), so it is cleaned and shown as unverified.
  let requester = $derived(pending?.requester ? clean(pending.requester) : null);
  let label = $derived(pending ? appName(pending.app) : "");
  let destructive = $derived(pending?.op === "remove" && pending.delete_data);
  let effectKey = $derived(destructive ? "remove_delete" : pending?.op);
  let left = $derived(pending ? Math.max(0, Math.round(pending.expires_unix - now / 1000)) : 0);
  let update = $derived(pending?.update ?? null);
  let backup = $derived(pending?.backup ? backupLines(pending.backup) : null);
  // An update is approved only once the person has ticked every breaking step themselves; the
  // agent's accept_breaking does not count here.
  let ticked = $state<number[]>([]);
  let allTicked = $derived(!update || update.steps.every((s) => !s.breaking || ticked.includes(s.to)));
  let ready = $derived(armed && allTicked);
  const revision = (r: number | null) => (r === null ? t("panel.mcp.update.unknown") : String(r));
  let countdown = $derived(`${Math.floor(left / 60)}:${String(left % 60).padStart(2, "0")}`);

  function clean(name: string): string {
    // Drop control and bidirectional formatting characters, then shorten.
    const text = name.replace(/[\p{Cc}\p{Cf}]/gu, "").trim();
    return text.length > 60 ? `${text.slice(0, 57)}...` : text;
  }

  // The arming delay counts only while the window has focus: a request that arrives while Konak is
  // behind another window is not armed until the user has been looking at it for ARM_MS.
  let focused = $state(document.hasFocus());

  // The ticks belong to one request: they reset when another request arrives, not when the window
  // regains focus (the arming effect below re-runs then). A derived id changes only with the request.
  let pendingId = $derived(pending?.id ?? null);
  $effect(() => {
    void pendingId;
    ticked = [];
  });

  $effect(() => {
    const id = pending?.id;
    armed = false;
    if (!id) return;
    tick().then(() => denyButton?.focus());
    if (!focused) return;
    const timer = setTimeout(() => pending?.id === id && (armed = true), ARM_MS);
    return () => clearTimeout(timer);
  });

  /** Sends the answer once; the dialog closing afterwards finds no pending request and does nothing. */
  function answer(approve: boolean) {
    if (!pending || (approve && !ready)) return;
    const id = pending.id;
    pending = null;
    answerError = null;
    // The ticked breaking steps go along: Konak checks them again before an update runs.
    invoke("mcp_answer", { id, approve, ticked: approve ? [...ticked] : [] }).catch((e) => {
      // Refused (a breaking step not ticked) or too late (expired or withdrawn): say which, so an
      // approval is never assumed to have gone through.
      if (approve) answerError = errorText(e).message ?? t("panel.mcp.too_late");
    });
  }

  onMount(() => {
    // The window may have been closed when the request arrived; ask for it once on start.
    invoke<Request | null>("mcp_pending").then((r) => r && (pending = r));
    const offOpen = listen<Request>("mcp-confirm", ({ payload }) => (pending = payload));
    const offClose = listen<{ id: string }>("mcp-confirm-closed", ({ payload }) => {
      if (pending?.id === payload.id) pending = null;
    });
    const offPaused = listen<Pause>("mcp-paused", ({ payload }) => (paused = payload));
    const timer = setInterval(() => (now = Date.now()), 1000);
    return () => {
      clearInterval(timer);
      offOpen.then((f) => f());
      offClose.then((f) => f());
      offPaused.then((f) => f());
    };
  });
</script>

<Dialog open={!!pending} title={pending ? t(`panel.mcp.title.${pending.op}`, { app: label }) : ""} onclose={() => answer(false)}>
  {#if pending}
    <p class="flex items-start gap-2 text-sm">
      <span class="mt-0.5 text-link"><Icon name="pulse" /></span>
      <span>
        {t("panel.mcp.intro")}
        {#if requester}{t("panel.mcp.requester", { requester })}{/if}
      </span>
    </p>
    <p
      class="rounded-lg border p-3 text-sm {destructive ? 'border-error-border bg-error-bg' : 'border-border bg-raised'}"
      role={destructive ? "alert" : undefined}
    >
      {#if destructive}<span aria-hidden="true" class="mr-1">⚠</span>{/if}{t(`panel.mcp.effect.${effectKey}`, { app: label, name: pending.name ?? "", from: revision(update?.from ?? null), to: String(update?.to ?? "") })}
    </p>
    {#if backup}
      <!-- Exactly what this run holds, as the backend resolved it. -->
      <ul class="list-inside list-disc space-y-1 text-sm">
        {#each backup.items as item, i (i)}<li>{item}</li>{/each}
      </ul>
      {#if backup.estimate}<p class="text-sm text-muted">{backup.estimate}</p>{/if}
      <p class="text-sm">{backup.source}</p>
      <p class="text-sm text-muted">{t("panel.mcp.backup.always")}</p>
    {/if}
    {#if update}
      <!-- Every step the update takes, each breaking and security one named in words. -->
      <ul class="space-y-1 text-sm">
        {#each update.steps as step (step.to)}
          {const notes = $derived(pending ? releaseNotes(pending.app, step.to) : null)}
          <li>
            <span class="font-medium">{t("panel.mcp.update.step", { from: revision(step.from), to: String(step.to) })}</span>
            <span class="block text-[13px] {notes ? '' : 'text-muted'}">{notes ?? t("panel.update.notes_none")}</span>
            {#if step.breaking}
              <span class="block text-error">⚠ {t("panel.mcp.update.breaking")}</span>
              <label class="mt-1 flex items-center gap-2">
                <input
                  type="checkbox"
                  checked={ticked.includes(step.to)}
                  onchange={(e) => (ticked = e.currentTarget.checked ? [...ticked, step.to] : ticked.filter((r) => r !== step.to))}
                  class="size-4 accent-accent"
                />
                {t("panel.mcp.update.accept")}
              </label>
            {/if}
            {#if step.security}<span class="block text-muted">{t("panel.mcp.update.security")}</span>{/if}
          </li>
        {/each}
      </ul>
      <p class="text-sm">{t("panel.update.dialog.undo", { days: UNDO_DAYS })}</p>
      <p class="text-sm text-muted">
        {t("panel.mcp.update.downtime", { minutes: String(Math.max(1, Math.ceil(update.downtime_s / 60))) })}
        {pending.disk_bytes === null ? t("panel.mcp.update.disk_unknown") : t("panel.mcp.update.disk", { size: formatBytes(pending.disk_bytes) })}
      </p>
      {#if !allTicked}<p class="text-sm font-medium">{t("panel.mcp.update.tick_all")}</p>{/if}
    {/if}
    <p class="text-sm font-medium">{t("panel.mcp.check")}</p>
    <p class="text-xs text-muted" aria-live="off">{t("panel.mcp.countdown", { time: countdown })}</p>
  {/if}
  {#snippet actions()}
    <!-- New button nodes for every request, so a mouse button held down on one request's Approve
         cannot release onto the next one's. Deny takes the focus, so a stray Enter never approves. -->
    {#key pending?.id}
      <!-- svelte-ignore a11y_autofocus -->
      <button type="button" class="btn" autofocus bind:this={denyButton} onclick={() => answer(false)}>{t("panel.mcp.deny")}</button>
      <button type="button" class={destructive ? "btn-danger" : "btn-primary"} disabled={!ready} onclick={() => answer(true)}>{t("panel.mcp.approve")}</button>
    {/key}
  {/snippet}
</Dialog>

<svelte:window onfocus={() => (focused = true)} onblur={() => (focused = false)} />

{#if paused !== null && paused.until_unix * 1000 > now}
  <div role="status" class="fixed bottom-4 left-4 z-30 flex max-w-sm items-start gap-3 rounded-xl border border-border bg-raised p-4 text-sm shadow-lg">
    <span class="mt-0.5 text-link"><Icon name="pulse" /></span>
    <p class="flex-1">
      {t("panel.mcp.paused", { count: paused.count, minutes: paused.minutes, time: new Date(paused.until_unix * 1000).toLocaleTimeString(locale, { hour: "2-digit", minute: "2-digit" }) })}
    </p>
    <button type="button" class="text-xs underline focus-visible:outline-2 focus-visible:outline-link" onclick={() => (paused = null)}>{t("panel.dismiss")}</button>
  </div>
{/if}

{#if answerError}
  <div role="alert" class="fixed right-4 bottom-4 z-30 flex max-w-sm items-start gap-3 rounded-xl border border-error-border bg-error-bg p-4 text-sm shadow-lg">
    <span class="mt-0.5 text-error"><Icon name="warn" /></span>
    <p class="flex-1">{answerError}</p>
    <button type="button" class="text-xs underline focus-visible:outline-2 focus-visible:outline-link" onclick={() => (answerError = null)}>{t("panel.dismiss")}</button>
  </div>
{/if}
