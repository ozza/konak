<script lang="ts">
  import { invoke } from "@tauri-apps/api/core";
  import { open as pickFolder } from "@tauri-apps/plugin-dialog";
  import { onMount, tick } from "svelte";
  import { t } from "#lib/i18n.ts";
  import { appName, errorText, nameError, type AppInfo, type ErrorText, type Failure, type FolderCheck, type HostInfo, type InstallChoices, type Manifest, type Op, type Settings } from "../api";
  import Dialog from "../Dialog.svelte";
  import { backupContent, libraryName, memoryFits, pages } from "./pages";
  import IntroPage from "./IntroPage.svelte";
  import FolderPage from "./FolderPage.svelte";
  import LibraryPage from "./LibraryPage.svelte";
  import AddressPage from "./AddressPage.svelte";
  import BackupPage from "./BackupPage.svelte";
  import SummaryPage from "./SummaryPage.svelte";

  /** A folder's check; `n` tells it from a newer one. `size`: undefined while counting, null when unknown. */
  type Checked = { path: string; n: number; result: FolderCheck | null; error: ErrorText | null; size?: number | null };
  type NameResult = { value: string; checking: boolean; error: string | null };

  let {
    entry,
    apps,
    host,
    hostFailed,
    portSuffix,
    busy,
    failure,
    oninstall,
    ondismiss,
    onclose,
    onafresh,
  }: {
    entry: Manifest;
    apps: AppInfo[];
    host: HostInfo | null;
    /** `host_info` failed before it ever answered. */
    hostFailed: boolean;
    portSuffix: string;
    busy: Op | undefined;
    failure: Failure | undefined;
    oninstall: (choices: InstallChoices) => Promise<void>;
    ondismiss: () => void;
    onclose: () => void;
    /** "Start afresh" from a kept folder's page: delete the kept data instead of reinstalling over it.
     *  `folders`: the kept content folders this wizard knows, for the confirmation's list. */
    onafresh: (folders: string[]) => void;
  } = $props();

  const uid = $props.id();
  const app = $derived(appName(entry.id));
  // A reinstall over kept data renders the kept record: a content entry it lacks (a newer revision
  // added it) has no folder from the backend and gets no page; its update gives it its default.
  const list = $derived(pages(entry).filter((p) => !(kept && p.kind === "folder" && !(p.storage.var in defaults))));
  let index = $state(0);
  const page = $derived(list[index]);
  const last = $derived(index === list.length - 1);

  let defaults = $state<Record<string, string>>({});
  /** The app was removed with its data kept: its content folders are fixed (the reinstall uses them). */
  let kept = $state(false);
  let folders = $state<Record<string, string>>({});
  let checks = $state<Record<string, Checked>>({});
  let loadError = $state<ErrorText | null>(null);
  /** Konak answered where the folders are (or failed to). */
  let loaded = $state(false);
  /** The backup settings, for what the backup page says; null until read (or when they cannot be).
   *  While null, Install leaves the app's backup choice as it is (it sends `backup_content: null`). */
  let backupSettings = $state<Settings["backup"] | null>(null);
  /** Reading the settings failed: the backup page offers no choice then. */
  let settingsUnread = $state(false);
  // svelte-ignore state_referenced_locally
  let name = $state(entry.default_name);
  let nameResult = $state<NameResult | null>(null);
  /** Starts ticked only when the app's files are already in the backups (a removal leaves that choice). */
  let backup = $state(false);
  let backupBefore = $state(false);
  let starting = $state(false);
  const installing = $derived(starting || busy === "install");

  onMount(async () => {
    // The dialog's showModal() puts focus on its first button; the first page's heading gets it, as every later page's does.
    tick().then(() => document.getElementById(`${uid}-heading`)?.focus());
    invoke<Settings>("get_settings").then((s) => {
      backupSettings = s.backup;
      backup = backupBefore = s.backup.include.content.includes(entry.id);
    }, () => (settingsUnread = true));
    // The default name may be taken (another app, another device): start from the first free one.
    invoke<string | null>("suggest_name", { id: entry.id }).then((free) => {
      if (!free || name !== entry.default_name) return;
      name = free;
      nameResult = { value: free, checking: false, error: null };
      nameCheck = { value: free, done: Promise.resolve(true) };
    }, () => {});
    try {
      ({ folders: defaults, kept } = await invoke<{ folders: Record<string, string>; kept: boolean }>("default_folders", { id: entry.id }));
    } catch (e) {
      loadError = errorText(e);
    }
    loaded = true;
    folders = { ...defaults };
    if (page.kind === "folder") checkFolder(page.storage.var);
  });

  let seq = 0;
  /** Checks the folder, then counts its files' size apart (a large folder takes long; Next does not
   *  wait for it). A newer check of the same entry drops the results of an older one. */
  async function checkFolder(v: string) {
    const path = folders[v];
    if (!path) return;
    const n = ++seq;
    const current = () => checks[v]?.n === n;
    checks[v] = { path, n, result: null, error: null };
    try {
      const result = await invoke<FolderCheck>("check_folder", { id: entry.id, var: v, path });
      if (!current()) return;
      const count = result.holds_files && !result.problem;
      checks[v] = { ...checks[v], result, size: count ? undefined : 0 };
      if (!count) return;
      const size = await invoke<number | null>("folder_size", { path }).catch(() => null);
      if (current()) checks[v] = { ...checks[v], size };
    } catch (e) {
      if (current()) checks[v] = { ...checks[v], error: errorText(e) };
    }
  }

  async function chooseFolder(v: string) {
    const dir = await pickFolder({ directory: true, multiple: false, title: t("panel.wizard.folder.pick_title", { app }) });
    if (typeof dir !== "string") return;
    folders[v] = dir;
    checkFolder(v);
  }

  function resetFolder(v: string) {
    folders[v] = defaults[v];
    checkFolder(v);
  }

  /** Local rules first, then the LAN (`check_name`). Blur and Next share a check that runs or passed;
   *  a name that failed is asked again, as the LAN may have changed. */
  let nameCheck: { value: string; done: Promise<boolean> } | null = null;
  function checkName(): Promise<boolean> {
    const value = name.trim();
    name = value;
    if (nameCheck?.value !== value || nameResult?.error) nameCheck = { value, done: askName(value) };
    return nameCheck.done;
  }
  async function askName(value: string): Promise<boolean> {
    const local = nameError(value, "", apps);
    if (local) {
      nameResult = { value, checking: false, error: local };
      return false;
    }
    nameResult = { value, checking: true, error: null };
    let error: string | null = null;
    await invoke("check_name", { name: value }).catch((e) => (error = String(e)));
    if (nameResult?.value === value) nameResult = { value, checking: false, error };
    return !error;
  }

  const folderReady = (v: string) => {
    const c = checks[v];
    // A kept folder that is gone cannot be made again (its files are elsewhere, or its disk is gone).
    return !!c && c.path === folders[v] && !!c.result && !c.result.problem && (!kept || c.result.exists);
  };
  const canNext = $derived.by(() => {
    if (page.kind === "intro") return memoryFits(entry, host?.pc_memory_bytes ?? null, host?.memory?.total_bytes ?? null) !== "low";
    if (page.kind === "folder") return folderReady(page.storage.var);
    return true;
  });

  async function go(to: number) {
    index = to;
    const p = list[to];
    if (p.kind === "folder" && checks[p.storage.var]?.path !== folders[p.storage.var]) checkFolder(p.storage.var);
    await tick();
    document.getElementById(`${uid}-heading`)?.focus();
  }

  async function next(e: SubmitEvent) {
    e.preventDefault();
    if (!canNext || installing) return;
    if (page.kind === "address" && !(await checkName())) return;
    if (!last) return go(index + 1);
    const content = Object.fromEntries(Object.entries(folders).filter(([v, f]) => list.some((p) => p.kind === "folder" && p.storage.var === v) && f !== defaults[v]));
    starting = true;
    const backup_content = backupContent(backupSettings, list, backup);
    await oninstall({ content, name, backup_content }).finally(() => (starting = false));
  }

  function title(): string {
    if (page.kind === "folder") return t("panel.wizard.titles.folder", { app });
    if (page.kind === "library") return t("panel.wizard.titles.library", { folder: libraryName(page.storage.library) });
    return t(`panel.wizard.titles.${page.kind}`, { app });
  }
</script>

<Dialog open={true} wide title={t("panel.wizard.title", { app })} {onclose}>
  <form id="{uid}-form" class="flex flex-col gap-4" onsubmit={next} novalidate>
    <div class="flex flex-col gap-1">
      <p class="label-caps">{t("panel.wizard.step", { n: index + 1, total: list.length })}</p>
      <h3 id="{uid}-heading" tabindex="-1" class="text-base font-semibold outline-none">{title()}</h3>
    </div>
    {#if page.kind === "intro"}
      <IntroPage {entry} {host} {hostFailed} />
    {:else if page.kind === "folder"}
      {const v = $derived(page.storage.var)}
      <FolderPage {entry} storage={page.storage} path={folders[v] ?? null} isDefault={folders[v] === defaults[v]} {kept} check={checks[v]?.path === folders[v] ? checks[v] : null} {loadError} onafresh={() => onafresh(Object.entries(defaults).filter(([dv]) => list.some((p) => p.kind === "folder" && p.storage.var === dv)).map(([, f]) => f))} onchoose={() => chooseFolder(v)} onreset={() => resetFolder(v)} onrecheck={() => checkFolder(v)} />
    {:else if page.kind === "library"}
      <LibraryPage {entry} storage={page.storage} path={defaults[page.storage.var] ?? null} {loaded} {loadError} />
    {:else if page.kind === "address"}
      <AddressPage {entry} bind:name result={nameResult} {portSuffix} oncheck={checkName} />
    {:else if page.kind === "backup"}
      <BackupPage {entry} bind:checked={backup} unread={settingsUnread} before={backupBefore} settings={backupSettings} sizes={Object.entries(checks).filter(([v, c]) => c.path === folders[v]).map(([, c]) => c.size)} />
    {:else}
      <SummaryPage {entry} {list} {folders} {name} {portSuffix} backup={backupSettings ? backup : null} {installing} {failure} {ondismiss} />
    {/if}
  </form>
  {#snippet actions()}
    <button type="button" class="btn mr-auto" onclick={onclose}>{t("panel.wizard.cancel")}</button>
    {#if index > 0}
      <button type="button" class="btn" disabled={installing} onclick={() => go(index - 1)}>{t("panel.wizard.back")}</button>
    {/if}
    <button type="submit" form="{uid}-form" class="btn-primary" disabled={!canNext || installing}>
      {last ? t("panel.catalog.install_label", { name: app }) : t("panel.wizard.next")}
    </button>
  {/snippet}
</Dialog>
