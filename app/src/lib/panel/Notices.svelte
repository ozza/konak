<script lang="ts">
  import { invoke } from "@tauri-apps/api/core";
  import { t } from "#lib/i18n.ts";
  import { errorText, formatBytes, type Drive, type RestoreNotice, type ScheduledRun, type WebPorts } from "./api";
  import Icon from "./Icon.svelte";

  let {
    backupChoiceLost,
    restoreNotice,
    ondismissrestore,
    lowDrive,
    networkCategory,
    firewallMissing,
    repairing,
    repairError,
    storageError,
    webPorts,
    mcpPipeOff,
    backupFailure,
    onbackup,
  }: {
    /** The name of an app just installed whose backup choice could not be saved; `null` otherwise. */
    backupChoiceLost: string | null;
    /** A restore Konak's end cut off, as Konak's start left it (`app` is the app's name); `null` otherwise. */
    restoreNotice: RestoreNotice | null;
    ondismissrestore: () => void;
    /** Konak's drive while it has little free space left; `null` otherwise. */
    lowDrive: Drive | null;
    networkCategory: string | null;
    firewallMissing: boolean;
    repairing: boolean;
    repairError: string | null;
    storageError: string | null;
    webPorts: WebPorts | null;
    /** The AI agents' write tools are off: another program holds the MCP pipe name (`taken`), or
     *  the pipe could not be created for another reason (`failed`, in the log); `null` otherwise. */
    mcpPipeOff: "taken" | "failed" | null;
    backupFailure: ScheduledRun | null;
    onbackup: () => void;
  } = $props();
  let backupReason = $derived(backupFailure ? (errorText(backupFailure.error ?? "").message ?? backupFailure.detail ?? backupFailure.error ?? "") : "");
  let repairFailure = $derived(repairError ? errorText(repairError) : null);
  // Set at start when the app storage cannot be used; Konak started no app then.
  let storageFailure = $derived(storageError ? errorText(storageError) : null);
  // The exact programs the repair gives rules, so the user can check what the UAC prompt will do.
  let programs = $state<string[]>([]);
  const leaf = (path: string) => path.split(/[\\/]/).pop() ?? path;
  $effect(() => {
    if (firewallMissing && programs.length === 0) invoke<string[]>("firewall_programs").then((p) => (programs = p)).catch(() => {});
  });
</script>

{#if storageFailure}
  <section class="flex flex-wrap items-start gap-4 rounded-xl border border-error-border bg-error-bg px-[18px] py-4" role="alert" aria-labelledby="storage-title">
    <div class="flex min-w-0 flex-[1_1_320px] flex-col gap-1.5">
      <h2 id="storage-title" class="font-semibold text-error">{t("errors.title")}</h2>
      <!-- A failure without a code of its own still says what failed and what to try. -->
      <p class="text-[13px]">{storageFailure.message ?? t("errors.storage_failed")}</p>
      {#if storageFailure.details}
        <details class="text-[13px]">
          <summary class="cursor-pointer">{t("errors.details")}</summary>
          <pre class="mt-2 text-xs whitespace-pre-wrap">{storageFailure.details}</pre>
        </details>
      {/if}
    </div>
    <!-- An older Konak's layout does not change by trying again; the text says what to do. -->
    {#if storageError !== "storage_legacy_layout"}
      <button type="button" class="btn ml-auto shrink-0" onclick={() => invoke("retry_storage")}>{t("panel.storage.retry")}</button>
    {/if}
  </section>
{/if}

{#if mcpPipeOff}
  <section class="flex items-start gap-4 rounded-xl border border-warn-border bg-warn-bg px-[18px] py-4" aria-labelledby="mcp-pipe-title">
    <span class="inline-flex size-9 shrink-0 items-center justify-center rounded-full bg-warn-icon text-warn-title"><Icon name="warn" size={18} /></span>
    <div class="flex min-w-0 flex-col gap-1.5">
      <h2 id="mcp-pipe-title" class="font-semibold text-warn-title">{t("panel.mcp_pipe_off.title")}</h2>
      <p class="text-[13px] text-warn-text">{t(mcpPipeOff === "taken" ? "panel.mcp_pipe_off.body" : "panel.mcp_pipe_off.failed")}</p>
    </div>
  </section>
{/if}

{#if webPorts && webPorts.http !== 80}
  <section class="flex items-start gap-4 rounded-xl border border-warn-border bg-warn-bg px-[18px] py-4" aria-labelledby="port-title">
    <span class="inline-flex size-9 shrink-0 items-center justify-center rounded-full bg-warn-icon text-warn-title"><Icon name="warn" size={18} /></span>
    <div class="flex min-w-0 flex-col gap-1.5">
      <h2 id="port-title" class="font-semibold text-warn-title">{t("panel.port80.title")}</h2>
      <p class="text-[13px] text-warn-text">
        {webPorts.port80_owner ? t("panel.port80.owner", { owner: webPorts.port80_owner }) : t("panel.port80.owner_unknown")}
        {t("panel.port80.body", { port: webPorts.http })}
      </p>
      <p class="text-[13px] text-warn-text">{t("panel.port80.restart_note")}</p>
    </div>
  </section>
{/if}

{#if firewallMissing}
  <section class="flex flex-wrap items-start gap-4 rounded-xl border border-warn-border bg-warn-bg px-[18px] py-4" aria-labelledby="repair-title">
    <span class="inline-flex size-9 shrink-0 items-center justify-center rounded-full bg-warn-icon text-warn-title"><Icon name="warn" size={18} /></span>
    <div class="flex min-w-0 flex-[1_1_320px] flex-col gap-1.5">
      <h2 id="repair-title" class="font-semibold text-warn-title">{t("panel.repair.title")}</h2>
      <p class="text-[13px] text-warn-text">{t("panel.repair.body")}</p>
      <details class="text-[13px] text-warn-text">
        <summary class="cursor-pointer font-medium">{t("panel.repair.details")}</summary>
        <div class="mt-2 flex flex-col gap-2">
          <p>{t("panel.repair.details_intro")}</p>
          <ul class="flex flex-col gap-2">
            {#each programs as prog (prog)}
              <li>
                <span class="font-mono text-xs break-all">{prog}</span>
                <ul class="mt-1 list-disc pl-5">
                  <li>{t("panel.repair.rule_allow", { name: `Konak ${leaf(prog)} (Private allow)` })}</li>
                  <li>{t("panel.repair.rule_block", { name: `Konak ${leaf(prog)} (Public block)` })}</li>
                </ul>
              </li>
            {/each}
          </ul>
          <p>{t("panel.repair.details_old")}</p>
          <p>{t("panel.repair.details_nothing_else")}</p>
        </div>
      </details>
      {#if repairFailure}
        <div class="text-[13px] text-error" role="alert">
          <p class="font-medium">{t("panel.repair.failed")}</p>
          {#if repairFailure.message}
            <p>{repairFailure.message}</p>
          {:else}
            <details>
              <summary class="cursor-pointer">{t("errors.details")}</summary>
              <pre class="mt-2 text-xs whitespace-pre-wrap">{repairFailure.details}</pre>
            </details>
          {/if}
        </div>
      {/if}
    </div>
    <button type="button" class="btn-primary" disabled={repairing} onclick={() => invoke("repair_network")}>
      {repairing ? t("panel.repair.running") : t("panel.repair.button")}
    </button>
    {#if repairing}<p class="sr-only" role="status">{t("panel.repair.running")}</p>{/if}
  </section>
{/if}

{#if lowDrive}
  <p class="flex items-start gap-3 rounded-xl border border-warn-border bg-warn-bg px-[18px] py-3.5 text-[13px] text-warn-text" role="status">
    <span class="mt-0.5 text-warn-title"><Icon name="warn" /></span>{t("panel.notice.drive_low", { free: formatBytes(lowDrive.free_bytes), drive: lowDrive.letter ?? "" })}
  </p>
{/if}

{#if networkCategory === "Public"}
  <p class="flex items-start gap-3 rounded-xl border border-warn-border bg-warn-bg px-[18px] py-3.5 text-[13px] text-warn-text" role="status">
    <span class="mt-0.5 text-warn-title"><Icon name="warn" /></span>{t("panel.network.public")}
  </p>
{/if}

{#if backupChoiceLost}
  <section class="flex flex-wrap items-start gap-4 rounded-xl border border-warn-border bg-warn-bg px-[18px] py-4" aria-labelledby="backup-choice-title">
    <span class="inline-flex size-9 shrink-0 items-center justify-center rounded-full bg-warn-icon text-warn-title"><Icon name="warn" size={18} /></span>
    <p id="backup-choice-title" class="min-w-0 flex-[1_1_320px] text-[13px] text-warn-text">{t("panel.notice.backup_choice_not_saved", { app: backupChoiceLost })}</p>
    <button type="button" class="btn" onclick={onbackup}>{t("panel.notice.backup_open")}</button>
  </section>
{/if}

{#if restoreNotice}
  <section class="flex flex-wrap items-start gap-4 rounded-xl border border-warn-border bg-warn-bg px-[18px] py-4" aria-labelledby="restore-notice-title">
    <span class="inline-flex size-9 shrink-0 items-center justify-center rounded-full bg-warn-icon text-warn-title"><Icon name="warn" size={18} /></span>
    <p id="restore-notice-title" class="min-w-0 flex-[1_1_320px] text-[13px] text-warn-text">
      {restoreNotice.kind === "record_not_saved" ? t("panel.notice.restore_record_not_saved", { app: restoreNotice.app }) : t("panel.notice.restore_rolled_back", { app: restoreNotice.app })}
    </p>
    <button type="button" class="btn" onclick={ondismissrestore}>{t("panel.dismiss")}</button>
  </section>
{/if}

{#if backupFailure}
  <section class="flex flex-wrap items-start gap-4 rounded-xl border border-warn-border bg-warn-bg px-[18px] py-4" aria-labelledby="backup-failed-title">
    <span class="inline-flex size-9 shrink-0 items-center justify-center rounded-full bg-warn-icon text-warn-title"><Icon name="warn" size={18} /></span>
    <p id="backup-failed-title" class="min-w-0 flex-[1_1_320px] text-[13px] text-warn-text">
      {backupFailure.status === "partial" ? t("panel.notice.backup_partial", { count: backupFailure.skipped }) : t("panel.notice.backup_failed", { reason: backupReason })}
    </p>
    <button type="button" class="btn" onclick={onbackup}>{t("panel.notice.backup_open")}</button>
  </section>
{/if}
