<script lang="ts">
  import { invoke } from "@tauri-apps/api/core";
  import { open as pickFolder } from "@tauri-apps/plugin-dialog";
  import { onMount, tick } from "svelte";
  import { t } from "$lib/i18n";
  import { appName, errorText, nameError, type AppInfo, type ErrorText, type Failure, type FolderCheck, type HostInfo, type InstallChoices, type Manifest, type Op } from "../api";
  import Dialog from "../Dialog.svelte";
  import { libraryName, memoryFits, pages } from "./pages";
  import IntroPage from "./IntroPage.svelte";
  import FolderPage from "./FolderPage.svelte";
  import LibraryPage from "./LibraryPage.svelte";
  import AddressPage from "./AddressPage.svelte";
  import BackupPage from "./BackupPage.svelte";
  import SummaryPage from "./SummaryPage.svelte";

  type Checked = { path: string; result: FolderCheck | null; error: ErrorText | null };
  type NameResult = { value: string; checking: boolean; error: string | null };

  let {
    entry,
    apps,
    host,
    portSuffix,
    busy,
    failure,
    oninstall,
    ondismiss,
    onclose,
  }: {
    entry: Manifest;
    apps: AppInfo[];
    host: HostInfo | null;
    portSuffix: string;
    busy: Op | undefined;
    failure: Failure | undefined;
    oninstall: (choices: InstallChoices) => Promise<void>;
    ondismiss: () => void;
    onclose: () => void;
  } = $props();

  const uid = $props.id();
  const app = $derived(appName(entry.id));
  const list = $derived(pages(entry));
  let index = $state(0);
  const page = $derived(list[index]);
  const last = $derived(index === list.length - 1);

  let defaults = $state<Record<string, string>>({});
  let folders = $state<Record<string, string>>({});
  let checks = $state<Record<string, Checked>>({});
  // svelte-ignore state_referenced_locally
  let name = $state(entry.default_name);
  let nameResult = $state<NameResult | null>(null);
  let backup = $state(false);
  let starting = $state(false);
  const installing = $derived(starting || busy === "install");

  onMount(async () => {
    defaults = await invoke<Record<string, string>>("default_folders", { id: entry.id }).catch(() => ({}));
    folders = { ...defaults };
    if (page.kind === "folder") checkFolder(page.storage.var);
  });

  async function checkFolder(v: string) {
    const path = folders[v];
    if (!path) return;
    checks[v] = { path, result: null, error: null };
    try {
      const result = await invoke<FolderCheck>("check_folder", { id: entry.id, var: v, path });
      if (folders[v] === path) checks[v] = { path, result, error: null };
    } catch (e) {
      if (folders[v] === path) checks[v] = { path, result: null, error: errorText(e) };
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
    return !!c && c.path === folders[v] && !!c.result && !c.result.problem;
  };
  const canNext = $derived.by(() => {
    if (page.kind === "intro") return memoryFits(entry, host?.memory?.total_bytes ?? null) !== false;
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
    await oninstall({ content, name, backup_content: backup }).finally(() => (starting = false));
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
      <IntroPage {entry} {host} />
    {:else if page.kind === "folder"}
      {@const v = page.storage.var}
      <FolderPage {entry} storage={page.storage} path={folders[v] ?? null} isDefault={folders[v] === defaults[v]} check={checks[v]?.path === folders[v] ? checks[v] : null} onchoose={() => chooseFolder(v)} onreset={() => resetFolder(v)} />
    {:else if page.kind === "library"}
      <LibraryPage {entry} storage={page.storage} path={defaults[page.storage.var] ?? null} />
    {:else if page.kind === "address"}
      <AddressPage {entry} bind:name result={nameResult} {portSuffix} oncheck={checkName} />
    {:else if page.kind === "backup"}
      <BackupPage {entry} bind:checked={backup} sizes={Object.entries(checks).filter(([v, c]) => c.path === folders[v]).map(([, c]) => c.result?.size_bytes ?? null)} />
    {:else}
      <SummaryPage {entry} {list} {folders} {name} {portSuffix} {backup} {installing} {failure} {ondismiss} />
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
