<script lang="ts">
  import { invoke } from "@tauri-apps/api/core";
  import { listen } from "@tauri-apps/api/event";
  import { open as pickFile } from "@tauri-apps/plugin-dialog";
  import { tick } from "svelte";
  import { has, locale, t } from "#lib/i18n.ts";
  import { appName, contentApps, errorText, folderUsers, formatBytes, LIBRARIES, libraryWarning, recordStorage, restoreFolderChoices, sharedFolderOwner, withStorage, type AppInfo, type BackupManifest, type BackupProgress, type ErrorText, type FolderCheck, type FolderKind, type FolderResult, type Manifest } from "./api";
  import Dialog from "./Dialog.svelte";
  import RestoreFolder from "./RestoreFolder.svelte";
  import RestoreSummary from "./RestoreSummary.svelte";

  // Restore: pick a backup file, unlock it, choose what to bring back, confirm, follow progress.
  let { open, apps, passwordSet, onclose }: { open: boolean; apps: AppInfo[]; passwordSet: boolean; onclose: () => void } = $props();

  let file = $state<string | null>(null);
  let password = $state("");
  let manifest = $state<BackupManifest | null>(null);
  let chosen = $state<string[]>([]);
  // The apps the Replace box named when it was ticked: the consent covers exactly those, so a box
  // that names other apps (another choice, or data a refusal found) is unticked again.
  let replaceFor = $state<string[] | null>(null);
  // User files to bring back (libraries by name, apps' content by app id), none by default; the
  // "replace" lists name the chosen folders where the backed-up files take their paths.
  let libraries = $state<string[]>([]);
  let content = $state<string[]>([]);
  let replaceLibraries = $state<string[]>([]);
  let replaceContent = $state<string[]>([]);
  let ca = $state(false);
  // Where the files of each app new to this PC go (app -> content variable -> folder), from the
  // backup's suggestions; their checks by `app/var`, `n` telling a check from a newer one.
  let folders = $state<Record<string, Record<string, string>>>({});
  let checks = $state<Record<string, { path: string; n: number; result: FolderCheck | null; error: ErrorText | null; unknown?: boolean }>>({});
  // Entries (`app/var`) of a backup's definition this Konak does not know (`folder_entry_unknown`):
  // no folder can be chosen for them, their files go to the default, and they never block Restore.
  let unknownEntries = $derived(Object.entries(checks).filter(([, c]) => c.unknown).map(([k]) => k));
  // The apps restored themselves that are new here: their record keeps the folder. An installed app,
  // or one whose data a removal kept, keeps its folder; files restored without their app go to the
  // default folder its install will suggest.
  let placed = $derived(Object.keys(manifest?.folders ?? {}).filter((a) => chosen.includes(a)));
  let placedFolders = $derived(restoreFolderChoices(placed, folders, unknownEntries));
  const sharedWith = (a: string, path: string) => {
    const other = sharedFolderOwner(placedFolders, a, path);
    return other ? appName(other) : null;
  };
  let foldersReady = $derived(
    placed.every((a) =>
      Object.entries(folders[a] ?? {}).every(([v, path]) => {
        const c = checks[`${a}/${v}`];
        if (c?.unknown) return true;
        return c?.path === path && !!c.result && !c.result.problem && !sharedWith(a, path);
      }),
    ),
  );
  let error = $state<string | null>(null);
  let busy = $state(false);
  let starting = $state(false);
  let cancelling = $state(false);
  let progress = $state<BackupProgress | null>(null);
  const id = $props.id();
  let catalog = $state<Manifest[]>([]);
  // What each app in the backup mounts: its record in the file (so an app the catalog no longer has
  // counts too), else its catalog entry.
  let known = $derived(withStorage(catalog, (manifest?.apps ?? []).flatMap((a) => { const s = recordStorage(a.record); return s ? [{ id: a.id, storage: s }] : []; })));
  // Chosen apps whose files are in the backup but not chosen: their files stay as they are here.
  // An app whose backup holds no files has no such choice, so it is not named.
  let withoutFiles = $derived(contentApps(chosen, known).filter((a) => !content.includes(a) && manifest?.content[a] !== undefined));
  $effect(() => {
    invoke<Manifest[]>("list_catalog").then((c) => (catalog = c), () => {});
  });

  // Apps with data a "keep data" removal left here: the backend refused them (restore_app_data_left);
  // they need the same Replace consent as installed apps.
  let leftData = $state<string[]>([]);
  let installedClashes = $derived(chosen.filter((a) => apps.some((x) => x.id === a)));
  let dataClashes = $derived(chosen.filter((a) => leftData.includes(a) && !installedClashes.includes(a)));
  let clashes = $derived([...installedClashes, ...dataClashes]);
  let replace = $derived(!!replaceFor && replaceFor.length === clashes.length && clashes.every((a) => replaceFor!.includes(a)));
  // After a failed or cancelled run it can be started again: with the same choices when nothing
  // changed, else with the apps not restored only (see the restore-progress listener).
  let canStart = $derived(!progress || progress.state === "failed" || progress.state === "cancelled");
  let running = $derived(starting || progress?.state === "running");
  // The backup's certificate is put back only into a Konak with no apps yet (restore.rs `ca_action`).
  let caOffered = $derived(!!manifest?.ca_fingerprint && manifest.ca_valid);
  let caAllowed = $derived(apps.length === 0);
  let pct = $derived(progress?.total_bytes ? Math.min(100, Math.round(((progress.done_bytes ?? 0) / progress.total_bytes) * 100)) : null);
  const message = (e: unknown) => errorText(e).message ?? errorText(e).details;
  // A refusal the summary already lists per app is not repeated in the status line.
  const inSummary = (code: string) => !!progress?.summary?.failed.some((f) => f.error === code || f.error.startsWith(`${code}: `));
  const stepText = (step: string) => (has(`panel.backup.step.${step}`) ? t(`panel.backup.step.${step}`) : step);

  $effect(() => {
    if (!open) return;
    file = manifest = progress = error = null;
    password = "";
    ca = starting = cancelling = false;
    libraries = [];
    content = [];
    replaceLibraries = [];
    replaceContent = [];
    replaceFor = null;
    leftData = [];
    folders = {};
    checks = {};
    const off = listen<BackupProgress>("restore-progress", ({ payload }) => {
      progress = payload;
      starting = false;
      if (payload.state !== "running") cancelling = false;
      // A run that restored some apps before it failed: a new start covers only the failed ones, so
      // the restored apps are not replaced again and Photos and Media are not merged twice.
      if ((payload.state === "failed" || payload.state === "cancelled") && payload.summary?.restored.length) {
        const failedIds = payload.summary.failed.map((f) => f.id);
        chosen = chosen.filter((a) => failedIds.includes(a));
        ca = false;
      }
      // Files the run finished are not merged again (what changed since would be replaced); those it
      // did not come to the end of stay chosen.
      if (payload.state === "cancelled" || (payload.state === "failed" && payload.summary?.restored.length)) {
        const unfinished = (of?: Record<string, FolderResult>) => (k: string) => !!of?.[k]?.unfinished;
        libraries = libraries.filter(unfinished(payload.summary?.libraries));
        content = content.filter(unfinished(payload.summary?.content));
        replaceLibraries = replaceLibraries.filter((l) => libraries.includes(l));
        replaceContent = replaceContent.filter((a) => content.includes(a));
      }
      const left = payload.summary?.failed.filter((f) => f.error === "restore_app_data_left").map((f) => f.id) ?? [];
      if (left.length) leftData = [...new Set([...leftData, ...left])];
    });
    return () => void off.then((f) => f());
  });

  async function choose() {
    const f = await pickFile({ multiple: false, directory: false, filters: [{ name: "Konak", extensions: ["konakbackup"] }] });
    if (typeof f === "string") (file = f), (manifest = null);
  }

  let fromEl = $state<HTMLElement | null>(null);

  async function inspect(e: SubmitEvent) {
    e.preventDefault();
    if (!file || busy) return;
    busy = true;
    error = null;
    try {
      manifest = await invoke<BackupManifest>("inspect_backup", { path: file, password });
      chosen = manifest.apps.map((a) => a.id);
      folders = $state.snapshot(manifest.folders ?? {});
      ca = !!manifest.ca_fingerprint && manifest.ca_valid && apps.length === 0;
      // The form that held the focus is gone: the focus moves to the start of what replaced it.
      await tick();
      fromEl?.focus();
    } catch (err) {
      error = message(err);
    } finally {
      busy = false;
    }
  }

  // A folder is checked when its row shows and whenever it changes.
  $effect(() => {
    for (const a of placed) for (const [v, path] of Object.entries(folders[a] ?? {})) if (checks[`${a}/${v}`]?.path !== path) checkFolder(a, v, path);
  });

  let seq = 0;
  async function checkFolder(a: string, v: string, path: string) {
    const key = `${a}/${v}`;
    const n = ++seq;
    checks[key] = { path, n, result: null, error: null };
    try {
      const result = await invoke<FolderCheck>("check_folder", { id: a, var: v, path });
      if (checks[key]?.n === n) checks[key] = { ...checks[key], result };
    } catch (e) {
      if (checks[key]?.n === n) checks[key] = String(e) === "folder_entry_unknown" ? { ...checks[key], unknown: true } : { ...checks[key], error: errorText(e) };
    }
  }

  async function chooseFolder(a: string, v: string) {
    const dir = await pickFile({ directory: true, multiple: false, title: t("panel.wizard.folder.pick_title", { app: appName(a) }) });
    if (typeof dir === "string") folders[a] = { ...folders[a], [v]: dir };
  }

  async function cancel() {
    cancelling = true;
    try {
      await invoke("cancel_restore");
    } catch (err) {
      cancelling = false;
      // The run ended just before the click: its result is what to show.
      if (String(err) !== "restore_not_running") error = message(err);
    }
  }

  async function restore() {
    if (!file || !manifest || running) return;
    error = null;
    progress = null;
    starting = true;
    try {
      await invoke("restore_backup", {
        path: file,
        password,
        apps: chosen,
        replace: replace ? clashes : [],
        libraries,
        content,
        replaceLibraries: replaceLibraries.filter((l) => libraries.includes(l)),
        replaceContent: replaceContent.filter((a) => content.includes(a)),
        ca: ca && caAllowed,
        contentFolders: placedFolders,
      });
    } catch (err) {
      starting = false;
      error = message(err);
    }
  }
</script>

<!-- One user-file choice: its box, and once ticked, whether the backed-up files take their paths. -->
{#snippet files(label: string, key: string, list: string[], set: (v: string[]) => void, replaced: string[], setReplaced: (v: string[]) => void)}
  <div class="flex flex-col gap-1">
    <label class="flex items-center gap-2.5 text-sm">
      <input
        type="checkbox"
        checked={list.includes(key)}
        onchange={(e) => {
          const on = e.currentTarget.checked;
          set(on ? [...list, key] : list.filter((k) => k !== key));
          // The Replace consent belongs to this choice: unticking it withdraws the consent too.
          if (!on) setReplaced(replaced.filter((k) => k !== key));
        }}
        class="size-4 accent-accent"
      />{label}
    </label>
    {#if list.includes(key)}
      <label class="ml-7 flex items-start gap-2.5 text-xs">
        <input type="checkbox" checked={replaced.includes(key)} onchange={(e) => setReplaced(e.currentTarget.checked ? [...replaced, key] : replaced.filter((k) => k !== key))} class="mt-0.5 size-3.5 shrink-0 accent-accent" />
        <span class="flex flex-col gap-0.5">{t("panel.restore.replace_files")}<span class="text-muted">{t("panel.restore.replace_files_hint")}</span></span>
      </label>
    {/if}
  </div>
{/snippet}

<Dialog {open} title={t("panel.restore.title")} dismissable={!running} onclose={() => !running && onclose()}>
  {#if !manifest}
    <form class="flex flex-col gap-3" onsubmit={inspect}>
      <p class="text-sm">{t("panel.restore.intro")}</p>
      <div class="flex flex-wrap items-center gap-2">
        <span class="min-w-0 flex-1 truncate rounded-lg border border-border bg-raised px-3 py-2 font-mono text-xs" title={file ?? undefined}>{file ?? t("panel.restore.no_file")}</span>
        <button type="button" class="btn" onclick={choose}>{t("panel.restore.choose")}</button>
      </div>
      <label class="flex flex-col gap-1 text-sm" for="{id}-pw">{t("panel.restore.password")}
        <input id="{id}-pw" type="password" autocomplete="off" bind:value={password} aria-describedby="{id}-pw-hint" class="h-10 rounded-lg border border-control bg-surface px-3" />
      </label>
      <p id="{id}-pw-hint" class="text-xs text-muted">{passwordSet ? t("panel.restore.password_hint") : t("panel.restore.password_needed")}</p>
      <p class="text-sm text-muted" role="status">{busy ? t("panel.restore.opening") : ""}</p>
      {#if error}<p class="text-sm text-error" role="alert">{error}</p>{/if}
      <button type="submit" class="btn-primary self-start" disabled={!file || busy || (!passwordSet && !password)}>{t("panel.restore.open")}</button>
    </form>
  {:else}
    <p bind:this={fromEl} tabindex="-1" class="text-sm focus:outline-none">{t("panel.restore.from", { date: new Date(manifest.created_unix * 1000).toLocaleString(locale) })}</p>
    <fieldset class="flex flex-col gap-2" disabled={running}>
      <legend class="mb-1 text-sm font-medium">{t("panel.restore.what")}</legend>
      {#each manifest.apps as a (a.id)}
        <label class="flex items-center gap-2.5 text-sm">
          <input type="checkbox" value={a.id} bind:group={chosen} class="size-4 accent-accent" />
          {appName(a.id)} <span class="text-xs text-muted">{a.name}.local · {formatBytes(a.size_bytes)}</span>
        </label>
      {/each}
      {#each LIBRARIES.filter((l) => manifest!.libraries[l] !== undefined) as l (l)}
        {@render files(t(`panel.restore.${l}`, { size: formatBytes(manifest.libraries[l]) }), l, libraries, (v) => (libraries = v), replaceLibraries, (v) => (replaceLibraries = v))}
      {/each}
      {#each Object.keys(manifest.content) as a (a)}
        {@render files(t("panel.restore.content", { app: appName(a), size: formatBytes(manifest.content[a]) }), a, content, (v) => (content = v), replaceContent, (v) => (replaceContent = v))}
      {/each}
      {#each manifest.apps.filter((a) => a.older_than_installed && chosen.includes(a.id)) as a (a.id)}
        <p class="rounded-md border border-warn-border bg-warn-bg p-2.5 text-xs text-warn-text" role="status">{t("panel.restore.older_than_installed", { app: appName(a.id) })}</p>
      {/each}
      <!-- A backup made elsewhere brings its apps' data as its maker left it (it can hold code an app runs). -->
      {#if !manifest.own && chosen.length}
        <p class="rounded-md border border-warn-border bg-warn-bg p-2.5 text-xs text-warn-text" role="status">{t("panel.restore.made_elsewhere")}</p>
      {/if}
      {#if libraries.length || content.length}<p class="text-xs text-muted">{t("panel.restore.folders_merge")}</p>{/if}
      {#each placed as a (a)}
        {const vars = $derived(Object.keys(folders[a] ?? {}))}
        <p class="mt-1 text-xs text-muted">{t("panel.restore.where_hint", { app: appName(a) })}</p>
        {#each vars as v, i (v)}
          <RestoreFolder
            app={appName(a)}
            label={vars.length > 1 ? t("panel.restore.where_n", { app: appName(a), n: i + 1, total: vars.length }) : t("panel.restore.where", { app: appName(a) })}
            path={folders[a][v]}
            isDefault={folders[a][v] === manifest.folders[a]?.[v]}
            check={checks[`${a}/${v}`] ?? null}
            restoringFiles={content.includes(a)}
            sharedWith={sharedWith(a, folders[a][v])}
            disabled={running}
            onchoose={() => chooseFolder(a, v)}
            onreset={() => (folders[a] = { ...folders[a], [v]: manifest!.folders[a][v] })}
          />
        {/each}
      {/each}
      <!-- Apps that mount a shared folder keep files there their data refers to (some will not even start without them). -->
      {#each LIBRARIES as kind (kind)}
        {const needing = $derived(folderUsers(kind as FolderKind, chosen, known))}
        {const warning = $derived(libraryWarning(needing, manifest.libraries[kind] !== undefined, libraries.includes(kind)))}
        {#if warning}
          <p class="rounded-md border border-warn-border bg-warn-bg p-2.5 text-xs text-warn-text" role="status">{t(`panel.restore.${warning}_${kind}`, { apps: needing.map(appName).join(", ") })}</p>
        {/if}
      {/each}
      {#if withoutFiles.length}
        <p class="text-xs text-muted" role="status">{t("panel.restore.content_not_chosen", { apps: withoutFiles.map(appName).join(", ") })}</p>
      {/if}
      {#if caOffered}
        <label class="flex items-start gap-2.5 text-sm">
          <input type="checkbox" bind:checked={ca} disabled={!caAllowed} aria-describedby="{id}-ca-hint" class="mt-0.5 size-4 shrink-0 accent-accent" />
          <span class="flex min-w-0 flex-col gap-0.5">
            {t("panel.restore.ca")}
            <span id="{id}-ca-hint" class="text-xs text-muted">{caAllowed ? t("panel.restore.ca_hint") : t("panel.restore.ca_not_empty")}</span>
            {#if caAllowed}<span class="text-xs text-muted">{t("panel.restore.ca_windows")}</span>{/if}
            <span class="font-mono text-[11px] break-all text-muted">{t("panel.restore.ca_fingerprint", { fp: manifest.ca_fingerprint ?? "" })}</span>
          </span>
        </label>
      {:else if manifest.ca_fingerprint}
        <p class="text-xs text-muted">{t("panel.restore.note.restore_ca_invalid")}</p>
      {/if}
    </fieldset>
    {#if clashes.length > 0 && (canStart || running)}
      <label class="flex items-start gap-2.5 rounded-lg border border-error-border bg-error-bg p-3 text-sm">
        <input type="checkbox" checked={replace} onchange={(e) => (replaceFor = e.currentTarget.checked ? [...clashes] : null)} disabled={running} class="mt-0.5 size-4 shrink-0 accent-error" />
        <span class="flex flex-col gap-1">
          <span class="font-semibold">{t("panel.restore.replace_title", { apps: clashes.map(appName).join(", ") })}</span>
          {#if installedClashes.length}<span>{t("panel.restore.replace", { apps: installedClashes.map(appName).join(", ") })}</span>{/if}
          {#if dataClashes.length}<span>{t("panel.restore.replace_data_left", { apps: dataClashes.map(appName).join(", ") })}</span>{/if}
        </span>
      </label>
    {/if}
    <div class="flex flex-col gap-1.5 text-sm" role="status">
      {#if starting && !progress}{t("panel.restore.starting")}
      {:else if progress?.state === "running" && cancelling}{t("panel.restore.cancelling")}
      {:else if progress?.state === "running"}{stepText(progress.step)}{#if progress.app} · {appName(progress.app)}{/if}
      {:else if progress?.state === "done"}<span class="text-ok">{t("panel.restore.done")}</span>
      {:else if progress?.state === "cancelled"}<span class="text-muted">{t("panel.restore.cancelled")}</span>
      {:else if progress}<span class="text-error">{t("panel.restore.failed")} {progress.error && !inSummary(progress.error) ? message(progress.error) : ""}</span>
        {#if progress.detail}<details class="mt-1 text-xs"><summary class="cursor-pointer text-muted">{t("errors.details")}</summary><pre class="mt-1 font-mono break-all whitespace-pre-wrap">{progress.detail}</pre></details>{/if}{/if}
      {#if progress?.state === "running"}
        <div class="h-1.5 overflow-hidden rounded-full bg-border" role="progressbar" aria-label={stepText(progress.step)} aria-valuemin={0} aria-valuemax={100} aria-valuenow={pct ?? undefined}>
          <div class="h-full rounded-full bg-accent {pct === null ? 'w-1/3 animate-pulse motion-reduce:animate-none' : ''}" style:width={pct === null ? undefined : `${pct}%`}></div>
        </div>
      {/if}
    </div>
    {#if running}<p class="text-xs text-muted">{t("panel.restore.keep_open")}</p>{/if}
    {#if progress?.summary}<RestoreSummary summary={progress.summary} />{/if}
    {#if error}<p class="text-sm text-error" role="alert">{error}</p>{/if}
  {/if}
  {#snippet actions()}
    <button type="button" class="btn" disabled={running && (cancelling || !progress)} onclick={running ? cancel : onclose}>
      {running ? t("panel.restore.cancel") : progress ? t("panel.logs.close") : t("panel.rename.cancel")}
    </button>
    {#if manifest && (canStart || running)}
      <button type="button" class={clashes.length ? "btn-danger" : "btn-primary"} disabled={running || chosen.length + libraries.length + content.length === 0 || (clashes.length > 0 && !replace) || !foldersReady} onclick={restore}>
        {t("panel.restore.start")}
      </button>
    {/if}
  {/snippet}
</Dialog>
