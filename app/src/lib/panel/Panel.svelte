<script lang="ts">
  import { invoke } from "@tauri-apps/api/core";
  import { listen } from "@tauri-apps/api/event";
  import { onMount, tick } from "svelte";
  import { t } from "#lib/i18n.ts";
  import { advance, appName, errorText, failureOp, busyClock, newestOnly, offered, oneAtATime, portSuffix, runRows, updateSteps, type AppInfo, type AppProgress, type AppStats, type Check, type Failure, type HeldOp, type HostInfo, type KeptApp, type KonakUpdate, type Manifest, type Op, type PendingApp, type RestoreNotice, type ScheduledRun, type UpdateProgress, type UpdateRun, type WebPorts } from "./api";
  import AddApp from "./AddApp.svelte";
  import AppDetail from "./AppDetail.svelte";
  import Header from "./Header.svelte";
  import HostDetail from "./HostDetail.svelte";
  import SettingsPage from "./SettingsPage.svelte";
  import LogsDrawer from "./LogsDrawer.svelte";
  import McpConfirm from "./McpConfirm.svelte";
  import Notices from "./Notices.svelte";
  import RemoveDialog from "./RemoveDialog.svelte";
  import Sidebar from "./Sidebar.svelte";
  import UpdatesPage from "./UpdatesPage.svelte";

  const POLL_MS = 5000;
  const HOST_POLL_MS = 15000;
  /** The first diagnose waits for the supervisor (`host.ready`); this timeout is only a fallback. */
  const FIRST_DIAG_MS = 60000;
  /** Later runs refresh the results while the window is visible. */
  const DIAG_REFRESH_MS = 300000;
  let diagReady = $state(false);
  type Summary = { minutes: number; uac_prompts: number; reboots: number; download_mb: number };
  let {
    networkCategory,
    firewallMissing,
    repairing,
    repairError,
    storageError,
    summary,
    homeUrl,
    webPorts,
    mcpPipeOff,
  }: {
    networkCategory: string | null;
    firewallMissing: boolean;
    repairing: boolean;
    repairError: string | null;
    storageError: string | null;
    summary: Summary | null;
    homeUrl: string;
    webPorts: WebPorts | null;
    mcpPipeOff: "taken" | "failed" | null;
  } = $props();

  let apps = $state<AppInfo[] | null>(null);
  let catalog = $state<Manifest[]>([]);
  /** Apps removed with their data kept, for "Start afresh" on the Add app page. */
  let kept = $state<KeptApp[]>([]);
  let keptFailed = $state(false);
  const loadKept = () =>
    invoke<KeptApp[]>("kept_apps")
      .then((k) => ((kept = k), (keptFailed = false)))
      .catch(() => (keptFailed = true));
  let stats = $state<Record<string, AppStats>>({});
  let host = $state<HostInfo | null>(null);
  let checks = $state<Check[] | null>(null);
  let diagnosing = $state(false);
  let diagError = $state<string | null>(null);
  let busy = $state<Record<string, Op>>({});
  let failed = $state<Record<string, Failure>>({});
  /** Bumped per app when an operation finishes, so its log preview reloads. */
  let versions = $state<Record<string, number>>({});
  /** Every installed app's update state (`pending_updates`); reloaded when an operation ends. */
  let updates = $state<PendingApp[] | null>(null);
  /** The update or Undo each app runs, or the one that failed (kept until its failure is dismissed). */
  let runs = $state<Record<string, UpdateRun>>({});
  /** Konak's own update (`konak_update_status`, then the `konak-update` event). */
  let konakUpdate = $state<KonakUpdate | null>(null);
  let updateCount = $derived(updates ? updates.filter(offered).length + (konakUpdate?.offer ? 1 : 0) : null);
  const loadUpdates = () =>
    invoke<PendingApp[]>("pending_updates")
      .then((u) => (updates = u))
      .catch(() => (updates ??= []));
  /** "host", "add", "settings", "updates" or an installed app's id. */
  let view = $state<string | null>(takeReturnView());

  /** A view to reopen after a reload the panel started itself (the language switch). */
  function takeReturnView(): string | null {
    try {
      const v = sessionStorage.getItem("konak.returnView");
      sessionStorage.removeItem("konak.returnView");
      return v;
    } catch {
      return null;
    }
  }
  /** The newest run the schedule started, for the failed-backup notice. */
  let lastScheduled = $state<ScheduledRun | null>(null);
  /** An app installed without its backup choice saved (`install-note`); cleared once the backup settings are opened. */
  let backupChoiceLost = $state<string | null>(null);
  const loadScheduled = () => invoke<ScheduledRun | null>("last_scheduled_backup").then((r) => (lastScheduled = r)).catch(() => {});
  /** What Konak's start did to a restore its end cut off: the app rolled back to its earlier data,
   *  or its restore completed without its install record saved. */
  let restoreNotice = $state<RestoreNotice | null>(null);
  const loadRestoreNotice = () => invoke<RestoreNotice | null>("restore_notice").then((r) => (restoreNotice = r)).catch(() => {});
  const dismissRestoreNotice = () => {
    restoreNotice = null;
    // Only the notice shown is cleared: another one may be waiting behind it.
    invoke("dismiss_restore_notice").then(loadRestoreNotice).catch(() => {});
  };
  let logsFor = $state<AppInfo | null>(null);
  let removeFor = $state<AppInfo | null>(null);

  let showCert = $derived(catalog.some((m) => m.https) || (apps?.some((a) => a.https) ?? false));
  // Nothing picked yet, or the picked app was removed: the first app, else This PC.
  let shown = $derived(
    view === "add" || view === "host" || view === "settings" || view === "updates" || apps?.some((a) => a.id === view) ? view : apps === null ? null : (apps[0]?.id ?? "host"),
  );
  let current = $derived(apps?.find((a) => a.id === shown) ?? null);

  // Polls and the refresh after an operation overlap; a slower, older reply never replaces a newer list.
  const refresh = newestOnly(
    () => Promise.all([invoke<AppInfo[]>("list_apps"), invoke<AppStats[]>("app_stats").catch(() => [] as AppStats[])]),
    ([list, s]) => {
      apps = list;
      stats = Object.fromEntries(s.map((x) => [x.id, x]));
    },
  );

  /** `host_info` failed before it ever answered: the wizard then stops saying it is checking memory. */
  let hostFailed = $state(false);
  async function refreshHost() {
    try {
      host = await invoke<HostInfo>("host_info");
      hostFailed = false;
    } catch {
      hostFailed = true;
    }
  }

  /** After a repair: a supervisor tick (10 s) plus Caddy's start. */
  const REPAIR_DIAG_MS = 15_000;

  async function diagnose() {
    diagnosing = true;
    diagError = null;
    try {
      checks = await invoke<Check[]>("diagnose");
    } catch (e) {
      const f = errorText(e);
      diagError = f.message ?? f.details;
    } finally {
      diagnosing = false;
    }
  }

  function patch<T>(map: Record<string, T>, id: string, value: T | null): Record<string, T> {
    const { [id]: _, ...rest } = map;
    return value === null ? rest : { ...rest, [id]: value };
  }

  /** Starts an operation; its progress and result arrive as `app-progress` events. */
  async function run(id: string, op: Op, args: Record<string, unknown> = {}) {
    failed = patch(failed, id, null);
    try {
      await invoke(`${op}_app`, { id, ...args });
    } catch (e) {
      failed = patch(failed, id, { op, ...errorText(e) });
    }
  }

  const isUpdateOp = (op: Op): op is "update" | "undo" => op === "update" || op === "undo";

  /** Starts an update or an Undo; its steps arrive as `update-progress` events. */
  async function runUpdate(id: string, op: "update" | "undo", args: Record<string, unknown> = {}) {
    failed = patch(failed, id, null);
    runs = patch(runs, id, null);
    try {
      await invoke(op === "update" ? "update_app" : "undo_update", { id, ...args });
    } catch (e) {
      failed = patch(failed, id, { op, ...errorText(e) });
    }
  }

  /** Apps whose running install is a repair (they were installed when it started). */
  const repairs = new Set<string>();

  let mainEl = $state<HTMLElement>();
  /** The app the install wizard installs: its page opens once the install is done. */
  let wizardInstall: string | null = null;
  /** The app the Add app page shows after an AI agent's install was approved. */
  let addFocus = $state<string | null>(null);

  async function select(id: string) {
    // Leaving the settings: a schedule turned off there clears the failed-schedule notice.
    if (view === "settings" && id !== "settings") loadScheduled();
    view = id;
    if (id === "settings") backupChoiceLost = null;
    if (id === "updates") loadUpdates();
    // In the stacked (narrow) layout the detail sits below the sidebar: bring it into view.
    await tick();
    if (mainEl && mainEl.getBoundingClientRect().top > window.innerHeight / 2) mainEl.scrollIntoView({ block: "start" });
  }

  /** From the Updates list: the app's page, scrolled to its update section. */
  async function openUpdate(id: string) {
    await select(id);
    await tick();
    const heading = document.querySelector<HTMLElement>("#update h2");
    heading?.scrollIntoView({ block: "start" });
    heading?.focus({ preventScroll: true });
  }

  /** Apps Konak holds busy that no `app-progress` event told the panel about: after a reload, or held before
   *  the window listened (the startup recovery, a mount refresh). Read at the start and with each poll. */
  const clock = busyClock();
  const syncBusy = () => {
    const merge = clock.ask();
    return invoke<[string, HeldOp][]>("busy_apps")
      .then((held) => {
        const { next, ended } = merge(busy, held);
        busy = next;
        for (const id of ended) versions = { ...versions, [id]: (versions[id] ?? 0) + 1 };
        if (ended.length) (refresh(), loadUpdates());
      })
      .catch(() => {});
  };

  onMount(() => {
    invoke<Manifest[]>("list_catalog").then((c) => (catalog = c));
    loadKept();
    refresh();
    refreshHost();
    // The sidebar shows This PC's health from the start, not only once its page is opened. The first
    // run waits for the supervisor's first ticks (keepalive, Caddy), or it reports them as down.
    const diagTimer = setTimeout(() => (diagReady = true), FIRST_DIAG_MS);
    const diagRefresh = setInterval(() => visible() && checks !== null && !diagnosing && diagnose(), DIAG_REFRESH_MS);
    // Network category and firewall rules can change while Konak is not running; both reads are cheap.
    invoke("refresh_network");
    loadScheduled();
    loadRestoreNotice();
    loadUpdates();
    invoke<KonakUpdate>("konak_update_status").then((s) => (konakUpdate = s));
    const unlistenKonak = listen<KonakUpdate>("konak-update", ({ payload }) => (konakUpdate = payload));
    // Poll only while the window is visible; the tray keeps Konak running when it is hidden.
    const visible = () => document.visibilityState === "visible";
    // A poll still waiting for its answer (a hung distro) is not started again.
    syncBusy();
    // Each on its own: a list that hangs (a distro that does not answer) does not hold back the busy sync.
    const pollList = oneAtATime(refresh);
    const pollBusy = oneAtATime(syncBusy);
    const pollApps = () => (pollList(), pollBusy());
    const pollHost = oneAtATime(refreshHost);
    const timer = setInterval(() => visible() && pollApps(), POLL_MS);
    const hostTimer = setInterval(() => visible() && pollHost(), HOST_POLL_MS);
    const onVisible = () => visible() && (pollApps(), pollHost());
    document.addEventListener("visibilitychange", onVisible);
    const unlisten = listen<AppProgress>("app-progress", ({ payload: p }) => {
      // An install of an app that is installed already is a repair; a failed one is told as such.
      if (p.state === "running" && p.op === "install") {
        if (apps?.some((a) => a.id === p.id)) repairs.add(p.id);
        else repairs.delete(p.id);
      }
      clock.event(p.id);
      busy = patch(busy, p.id, p.state === "running" ? p.op : null);
      // An update or Undo is followed from the steps the app's chain takes (also when an AI agent
      // started it); its failure comes from `update-progress`, whose text is redacted.
      if (p.state === "running" && isUpdateOp(p.op)) {
        const info = updates?.find((u) => u.id === p.id);
        runs = patch(runs, p.id, { op: p.op, rows: runRows(p.op, info ? updateSteps(info.pending) : null), at: "check", state: "running" });
      }
      const run = isUpdateOp(p.op) ? runs[p.id] : undefined;
      // A run whose last `update-progress` event did not arrive ends here.
      if (run?.state === "running" && p.state !== "running") runs = patch(runs, p.id, p.state === "done" ? null : { ...run, state: "failed", failed: [...(run.failed ?? []), run.at] });
      if (p.state === "failed" && !(run && run.state !== "running")) failed = patch(failed, p.id, { op: failureOp(p.op, repairs.has(p.id)), ...errorText(p.error) });
      if (p.op === "install" && p.state !== "running" && p.id === wizardInstall) {
        wizardInstall = null;
        // The wizard is on the Add app page; leaving it closes the wizard.
        if (p.state === "done") refresh().then(() => {
          if (view === "add") select(p.id);
        });
      }
      if (p.state !== "running") {
        versions = { ...versions, [p.id]: (versions[p.id] ?? 0) + 1 };
        refresh();
        if (["install", "remove", "restore", "update", "undo"].includes(p.op)) loadUpdates();
        if (["install", "remove", "forget_kept", "restore"].includes(p.op)) loadKept();
        if (p.op === "restore") loadRestoreNotice();
      }
    });
    const unlistenUpdate = listen<UpdateProgress>("update-progress", ({ payload: p }) => {
      const run = runs[p.id];
      if (!run) return;
      runs = patch(runs, p.id, advance(run, p));
      if (p.state === "done") {
        // Shown as finished until the new update state is in, so the old offer does not flash back.
        loadUpdates().finally(() => runs[p.id]?.state === "done" && (runs = patch(runs, p.id, null)));
      }
      if (p.state === "failed") failed = patch(failed, p.id, { op: run.op, ...errorText(p.error) });
    });
    // After the user approves an AI agent's request, show where its progress appears: the install
    // panel for an install, the app's page for everything else.
    const unlistenApproved = listen<{ id: string; op: Op; app: string }>("mcp-approved", ({ payload: p }) => {
      // A backup belongs to no app page; its progress shows in the backup views, so nothing opens.
      if (p.op === "backup") return;
      addFocus = p.op === "install" ? p.app : null;
      select(p.op === "install" ? "add" : p.app);
    });
    const unlistenNote = listen<{ id: string; note: string }>("install-note", ({ payload: p }) => {
      if (p.note === "install_backup_choice_not_saved") backupChoiceLost = p.id;
    });
    const unlistenBackup = listen<{ state: string }>("backup-progress", ({ payload }) => payload.state !== "running" && loadScheduled());
    return () => {
      unlistenBackup.then((f) => f());
      unlistenKonak.then((f) => f());
      unlistenNote.then((f) => f());
      clearTimeout(diagTimer);
      clearInterval(diagRefresh);
      clearInterval(timer);
      clearInterval(hostTimer);
      document.removeEventListener("visibilitychange", onVisible);
      unlisten.then((f) => f());
      unlistenApproved.then((f) => f());
      unlistenUpdate.then((f) => f());
    };
  });

  $effect(() => {
    if ((diagReady || host?.ready) && checks === null && !diagnosing && !diagError) diagnose();
  });

  // Once a repair brings the firewall rules back, Caddy starts within a tick: the checks taken while
  // it was held off are stale, so they run again a little later.
  let wasMissing = false;
  $effect(() => {
    if (wasMissing && !firewallMissing && checks !== null) setTimeout(() => diagnose(), REPAIR_DIAG_MS);
    wasMissing = firewallMissing;
  });
</script>

<div class="flex min-h-dvh flex-col">
  <Header
    engineRunning={host ? host.distro.running : null}
    {networkCategory}
    {homeUrl}
    settingsOpen={shown === "settings"}
    onadd={() => select("add")}
    onsettings={() => select("settings")}
  />

  <div class="flex flex-1 flex-wrap items-stretch">
    <Sidebar {apps} selected={shown ?? ""} {host} {checks} {busy} {updateCount} onselect={select} />

    <main bind:this={mainEl} class="flex min-w-0 flex-[999_1_480px] flex-col gap-5 px-4 pt-6 pb-8 sm:px-7">
      <Notices backupChoiceLost={backupChoiceLost ? appName(backupChoiceLost) : null} restoreNotice={restoreNotice ? { ...restoreNotice, app: appName(restoreNotice.app) } : null} ondismissrestore={dismissRestoreNotice} lowDrive={host?.data_drive?.low ? host.data_drive : null} {networkCategory} {firewallMissing} {repairing} {repairError} {storageError} {webPorts} {mcpPipeOff} backupFailure={(lastScheduled?.status === "failed" || lastScheduled?.status === "partial") && shown !== "settings" ? lastScheduled : null} onbackup={() => select("settings")} />

      {#if shown === "add"}
        <AddApp
          {catalog}
          apps={apps ?? []}
          {kept}
          {keptFailed}
          onretrykept={loadKept}
          {busy}
          {failed}
          {host}
          {hostFailed}
          {networkCategory}
          portSuffix={portSuffix(webPorts)}
          focus={addFocus}
          onfocused={() => (addFocus = null)}
          oninstall={(id, choices) => {
            wizardInstall = id;
            return run(id, "install", { choices });
          }}
          onforget={(id) => run(id, "forget_kept")}
          onopen={select}
          ondismiss={(id) => (failed = patch(failed, id, null))}
        />
      {:else if shown === "updates"}
        <UpdatesPage {updates} konak={konakUpdate} onopen={openUpdate} />
      {:else if shown === "settings"}
        <SettingsPage apps={apps ?? []} />
      {:else if shown === "host"}
        <HostDetail {host} {checks} {diagnosing} {diagError} appCount={apps?.length ?? 0} {showCert} {summary} {homeUrl} ondiagnose={diagnose} />
      {:else if current && apps}
        <AppDetail
          app={current}
          {apps}
          stats={stats[current.id]}
          busy={busy[current.id]}
          failed={failed[current.id]}
          version={versions[current.id] ?? 0}
          onop={(op) => run(current.id, op)}
          onlogs={() => (logsFor = current)}
          onremove={() => (removeFor = current)}
          ondismiss={() => {
            failed = patch(failed, current.id, null);
            if (runs[current.id]?.state !== "running") runs = patch(runs, current.id, null);
          }}
          update={updates?.find((u) => u.id === current.id)}
          run={runs[current.id]}
          onupdate={(args) => runUpdate(current.id, "update", args)}
          onundo={() => runUpdate(current.id, "undo")}
          onsettings={() => select("settings")}
        />
      {:else}
        <p class="text-sm text-muted" role="status">{t("panel.loading")}</p>
      {/if}
    </main>
  </div>
</div>

<McpConfirm />
<LogsDrawer app={logsFor} name={logsFor ? appName(logsFor.id) : ""} onclose={() => (logsFor = null)} />
<RemoveDialog
  app={removeFor}
  name={removeFor ? appName(removeFor.id) : ""}
  onclose={() => (removeFor = null)}
  onconfirm={(deleteData) => {
    const id = removeFor!.id;
    removeFor = null;
    run(id, "remove", { deleteData });
  }}
/>
