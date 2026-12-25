// Shapes of the Tauri commands the panel uses (see src-tauri/src/lib.rs and apps.rs).
import { t, has } from "#lib/i18n.ts";
import { appMeta } from "#lib/catalog.ts";

export type AppStatus = "running" | "starting" | "unhealthy" | "stopped" | "missing" | "unknown";
/** One Windows folder of an installed app (`apps::AppFolder`); a folder two entries share is listed once. */
export type AppFolder = { var: string; role: "content" | "library"; library: string | null; access: "ro" | "rw" | null; path: string };
export type AppInfo = {
  id: string;
  name: string;
  /** The `.local` URL, served on the network only once the app is claimed. Null (with `local_url`
   *  and `port`) when Konak does not know the app's port: it is not served, but can be removed. */
  url: string | null;
  /** http://127.0.0.1:<port>, reachable from this PC only; used to finish setup before claiming. */
  local_url: string | null;
  https: boolean;
  /** The app can be served by the PC's LAN IP (its definition's `lan_access`). */
  lan_access: boolean;
  /** http://<LAN IP>:<IP port> (the app port + 100) while Konak serves the app by the LAN IP; the backend decides when, never the panel. */
  lan_url: string | null;
  port: number | null;
  installed_unix: number;
  claimed: boolean;
  /** Stopped by the user; stays stopped across restarts until started again. */
  stopped: boolean;
  status: AppStatus;
  containers: { name: string; state: string; health: string | null }[];
  /** The Windows folders the app uses (content folders, then libraries), each with its own catalog entry's role; no removal deletes them. */
  folders: AppFolder[];
  /** Why the distro's last boot did not start the app (`storage_folder_missing: <folder>`), while it is not running. */
  blocked: string | null;
  /** The app's own check after Konak put its saved state back has not passed yet (it failed, or the app was stopped); it runs again when the app is started (Stop, then Start). */
  rewind_pending: boolean;
  /** The user of the app's first account while the app is not claimed (its definition's `first_login`);
   *  the password is fetched only on request (`first_login_password`). */
  first_login_user: string | null;
};
/** A content or library entry of a catalog app (`catalog::PanelStorage`): a Windows folder it uses. */
export type Storage = { var: string; role: "content" | "library"; library?: string; access?: "ro" | "rw" };
/** A catalog app as `list_catalog` gives it (`catalog::PanelApp`). */
export type Manifest = { id: string; default_name: string; https: boolean; min_ram_mb: number; claim_at_install: boolean; storage: Storage[] };

/** What the install wizard sends with `install_app` (`apps::InstallChoices`): content variable -> Windows
 *  folder (an entry left out keeps its default), the `.local` name, and whether the content goes in backups. */
export type InstallChoices = { content: Record<string, string>; name: string | null; backup_content: boolean | null }; // false takes the app's files out of backups; null leaves them as they are
/** `check_folder`: a folder chosen for a content entry; `problem` is an `errors.<code>` that blocks Install. */
/** `cloud_synced`: inside a folder a cloud app (OneDrive and the like) syncs; allowed, with a warning. */
export type FolderCheck = { exists: boolean; holds_files: boolean; free_bytes: number | null; total_bytes: number | null; problem: string | null; cloud_synced: boolean; becomes_private: boolean };

/** Konak's shared Windows folders (`catalog::LIBRARIES`); apps mount them as library storage, none owns them. */
export type FolderKind = "photos" | "media";
export const LIBRARIES: FolderKind[] = ["photos", "media"];

/** `catalog` with each app of `own` described by its own storage (its install record's, or the
 *  record in a backup), so an app the catalog lacks, or whose record differs from the catalog, is
 *  told by what it really mounts. Catalog order first; apps the catalog lacks after it. */
export function withStorage(catalog: Manifest[], own: { id: string; storage: Storage[] }[]): Manifest[] {
  const mine = (id: string) => own.find((o) => o.id === id)?.storage;
  const listed = catalog.map((m) => ({ ...m, storage: mine(m.id) ?? m.storage }));
  const extra = own.filter((o) => !catalog.some((m) => m.id === o.id)).map((o) => ({ id: o.id, default_name: o.id, https: false, min_ram_mb: 0, claim_at_install: false, storage: o.storage }));
  return [...listed, ...extra];
}

/** An installed app's storage from its Windows folders (`AppInfo.folders`, from its install record). */
export const folderStorage = (folders: AppFolder[]): Storage[] =>
  folders.map((f) => (f.role === "library" ? { var: f.var, role: "library", library: f.library ?? undefined, access: f.access ?? undefined } : { var: f.var, role: "content" }));

/** The content and library entries of a backup's install record (`definition.storage`, read
 *  leniently: any format); null when the record has none. */
export function recordStorage(record: unknown): Storage[] | null {
  const storage = (record as { definition?: { storage?: unknown } } | null | undefined)?.definition?.storage;
  if (!storage || typeof storage !== "object") return null;
  const out: Storage[] = [];
  for (const [v, e] of Object.entries(storage as Record<string, { role?: unknown; library?: unknown; access?: unknown }>)) {
    if (e?.role === "content") out.push({ var: v, role: "content" });
    else if (e?.role === "library" && typeof e.library === "string") out.push({ var: v, role: "library", library: e.library, access: e.access === "ro" || e.access === "rw" ? e.access : undefined });
  }
  return out;
}

/** The apps among `ids` whose catalog entry writes to the `kind` folder (their files there cannot be had again). */
export function folderWriters(kind: FolderKind, ids: string[], catalog: Manifest[]): string[] {
  return catalog.filter((m) => ids.includes(m.id) && m.storage.some((s) => s.role === "library" && s.library === kind && s.access === "rw")).map((m) => m.id);
}

/** Settings > Backups, "Only these apps": the chosen apps after a tick or untick; null when the
 *  untick would empty the list, which means "all apps" (the user picks "All installed apps" instead). */
export function appsAfterToggle(chosen: string[], id: string, on: boolean): string[] | null {
  if (on) return [...new Set([...chosen, id])];
  const rest = chosen.filter((a) => a !== id);
  return rest.length ? rest : null;
}

/** Settings > Backups: the apps among `withContent` (in the backups, with a content folder) whose own
 *  files are not ticked. */
export const contentLeftOut = (withContent: string[], ticked: string[]) => withContent.filter((a) => !ticked.includes(a));

/** The apps among `ids` with a content folder of their own. */
export function contentApps(ids: string[], catalog: Manifest[]): string[] {
  return catalog.filter((m) => ids.includes(m.id) && m.storage.some((s) => s.role === "content")).map((m) => m.id);
}

/** `user_file_sizes`: bytes each user-file choice adds to a backup now; null when the folder does not exist. */
export type UserFileSizes = { libraries: Record<string, number | null>; content: Record<string, number | null> };

/** The apps among `ids` whose catalog entry mounts the `kind` folder, in catalog order. */
export function folderUsers(kind: FolderKind, ids: string[], catalog: Manifest[]): string[] {
  return catalog.filter((m) => ids.includes(m.id) && m.storage.some((s) => s.role === "library" && s.library === kind)).map((m) => m.id);
}
export type CaInfo = { path: string; fingerprint: string };
/** `kept_apps`: an app removed with its data kept, and its Windows content folders (which stay);
 *  `default_folders`: those a new install suggests again, with the earlier files still in them. */
export type KeptApp = { id: string; folders: string[]; default_folders: string[] };

/** The app keeps everything the user made in it inside Konak (no content folder in Windows), so
 *  deleting its kept data deletes that too. An app the catalog does not know is told as this worst case. */
export const dataOnlyInKonak = (m: Manifest | undefined): boolean => !m?.storage.some((s) => s.role === "content");
export type Op = "install" | "remove" | "forget_kept" | "rename" | "restart" | "claim" | "stop" | "start" | "backup" | "restore" | "update" | "undo" | HeldOp;
/** What `busy_apps` says of an app the panel saw no `app-progress` event for: working, or finishing an interrupted run. */
export type HeldOp = "busy" | "recover";

/** `busy` with the apps Konak holds (`busy_apps`) that it missed (a reload, a window opened late) added, and
 *  those it added that are no longer held dropped (`ended`: their result came as no event). Operations
 *  followed by their events stay as they are. */
export function mergeBusy(busy: Record<string, Op>, held: [string, HeldOp][]): { next: Record<string, Op>; ended: string[] } {
  const ids = new Set(held.map(([id]) => id));
  const next: Record<string, Op> = {};
  const ended: string[] = [];
  for (const [id, op] of Object.entries(busy)) {
    if ((op === "busy" || op === "recover") && !ids.has(id)) ended.push(id);
    else next[id] = op;
  }
  for (const [id, op] of held) next[id] ??= op;
  return { next, ended };
}
/** Orders `busy_apps` answers against `app-progress` events. `ask()` when the request is sent; its merge
 *  (`mergeBusy`) leaves alone an app whose own event came since: the answer may predate the event's end. */
export function busyClock() {
  let now = 0;
  const seen = new Map<string, number>();
  return {
    event: (id: string) => void seen.set(id, ++now),
    ask: () => {
      const asked = now;
      return (busy: Record<string, Op>, held: [string, HeldOp][]) => mergeBusy(busy, held.filter(([id]) => (seen.get(id) ?? 0) <= asked));
    },
  };
}
export type AppStats = { id: string; cpu_percent: number; mem_bytes: number };
type Usage = { used_bytes: number; total_bytes: number };
/** A Windows drive (`letter` such as `D:`, null when Konak's folder has none) and its free room. */
/** `low`: Konak's drive has under 10 GiB free (diag::LOW_DRIVE_BYTES). */
export type Drive = { letter: string | null; free_bytes: number; total_bytes: number; low?: boolean };
export type HostInfo = {
  /** The supervisor runs (fresh heartbeat with keepalive and Caddy up): diagnostics are meaningful. */
  ready?: boolean;
  distro: { name: string; running: boolean };
  /** Inside Konak's distro; null while it is not running. */
  memory: Usage | null;
  /** The PC's own memory; an install is refused only when this is below the app's need. */
  pc_memory_bytes?: number | null;
  /** Konak's drive, which holds the distro's disk: its real free room (not the disk's virtual size). */
  data_drive: Drive | null;
  /** Each other drive that holds a folder of an installed app. */
  folder_drives: Drive[];
  network: { lan_ip: string | null; adapter: string | null; category: string | null; firewall_ok: boolean; konak_owns_port80: boolean };
};
/** `code` and `args` pick the panel's text from the locale files; `evidence` and `fix` are technical English. */
export type Check = { check: string; status: "ok" | "warn" | "fail"; evidence: string; fix: string; code: string; args?: Record<string, string> };
export type AppProgress = { id: string; op: Op; state: "running" | "done" | "failed"; error: string | null };
/** A backend error: `message` when it is a known error code, otherwise `details` holds technical text. */
export type ErrorText = { message: string | null; details: string | null };
/** `repair`: an install of an app that was installed already (an AI agent's install re-renders it). */
export type Failure = ErrorText & { op: Op | "repair" };

/** A poll that is skipped while its previous call has not answered: a hung distro would otherwise
 *  gain a stuck call (a wsl.exe and a thread in Konak) at every tick. */
export function oneAtATime<A extends unknown[]>(f: (...args: A) => Promise<unknown>): (...args: A) => Promise<void> {
  let running = false;
  return async (...args: A) => {
    if (running) return;
    running = true;
    try {
      await f(...args);
    } finally {
      running = false;
    }
  };
}

/** `apply(await fetch())`, where a reply older than the last one applied is dropped: calls that
 *  overlap (a poll and a refresh after an operation) may answer out of order. */
export function newestOnly<T>(fetch: () => Promise<T>, apply: (value: T) => void): () => Promise<void> {
  let started = 0;
  let applied = 0;
  return async () => {
    const n = ++started;
    const value = await fetch();
    if (n < applied) return;
    applied = n;
    apply(value);
  };
}

/** The operation a failure is told as: an install of an app installed when it started is a repair. */
export const failureOp = (op: Op, wasInstalled: boolean): Failure["op"] => (op === "install" && wasInstalled ? "repair" : op);

// Settings and backups: these types mirror `Settings` in src-tauri/src/settings.rs and the backup types in backup.rs.
export type Language = "system" | "tr" | "en";
export type Schedule = { kind: "off" | "daily" | "weekly"; time: string; weekday: number };
export type Settings = {
  language: Language;
  autostart: boolean;
  /** Install Konak's own updates at night (03:00-05:00). */
  konak_update_check: boolean;
  konak_auto_update: boolean;
  backup: {
    location: string | null;
    schedule: Schedule;
    keep: number;
    /** `apps` empty = every installed app. User files (libraries, apps' content) only when listed; none by default. */
    include: { apps: string[]; libraries: string[]; content: string[] };
    /** Read-only: whether a backup password is stored. */
    password_set: boolean;
  };
};
export type BackupEntry = {
  file: string;
  created_unix: number;
  size_bytes: number;
  apps: string[];
  /** location_not_lan: the saved location is a share off the local network; its files are not listed. */
  status: "ok" | "partial" | "failed" | "cancelled" | "unverified" | "other_password" | "location_not_lan";
  error: string | null;
  /** A failed run's technical text, beside `error`'s locale code. */
  detail?: string | null;
  /** How many items were left out, and the first notes on them (as the backend wrote them). */
  skipped?: number;
  notes?: string[];
};
/** What Konak's start did to a restore its end cut off (`restore_notice`); `app` is the app's id. */
export type RestoreNotice = { app: string; kind: "rolled_back" | "record_not_saved" };
/** The newest run the schedule started (`last_scheduled_backup`). */
export type ScheduledRun = {
  created_unix: number;
  status: "ok" | "partial" | "failed" | "cancelled";
  error: string | null;
  detail: string | null;
  skipped: number;
};
/** Konak's own version and update (`konak_update_status`, the `konak-update` event). */
export type KonakUpdate = {
  current: string;
  offer: { version: string; notes: string | null } | null;
  checked_at: number | null;
  /** An `errors.*` code from the last check or install. */
  error: string | null;
  installing: boolean;
};
/** What runs now (`backup_status`): "recover" is the startup recovery of an interrupted run, "forget" is Start afresh. */
export type BackupStatus = { running: "backup" | "restore" | "update" | "recover" | "forget" | "konak-update" | null };
export type BackupManifest = {
  format: number;
  konak_version: string;
  created_unix: number;
  /** `older_than_installed`: the app's revision in the backup is older than the one installed here (absent: false).
   *  `record`: the app's install record in the file (any format; absent in older files). */
  apps: { id: string; name: string; claimed: boolean; stopped: boolean; size_bytes: number; older_than_installed?: boolean; record?: unknown }[];
  /** The user files in the backup and their sizes: libraries by name, content by app id. */
  libraries: Record<string, number>;
  content: Record<string, number>;
  /** Konak files in the backup, e.g. "ca/root.crt". */
  konak_files: string[];
  /** SHA-256 of the backup root certificate, when it has one; `ca_valid`: it passes the restore check. */
  ca_fingerprint: string | null;
  ca_valid: boolean;
  /** App -> content variable -> the folder suggested for each app new to this PC; the user may choose another. */
  folders: Record<string, Record<string, string>>;
  /** Made by this Konak install; else the restore dialog says apps restored from it run its data. */
  own: boolean;
};

/** The other app in `folders` (app -> variable -> folder) with a folder that is `path`, lies inside it
 *  or holds it (Windows paths: case and a trailing `\` do not count); null when none. */
export function sharedFolderOwner(folders: Record<string, Record<string, string>>, app: string, path: string): string | null {
  const norm = (p: string) => p.replace(/\\+$/, "").toLowerCase();
  const a = norm(path);
  const overlap = (b: string) => a === b || a.startsWith(`${b}\\`) || b.startsWith(`${a}\\`);
  const hit = Object.entries(folders).find(([other, f]) => other !== app && Object.values(f).some((p) => overlap(norm(p))));
  return hit ? hit[0] : null;
}

/** The `content_folders` a restore sends: the folders of the `placed` apps, without the entries
 *  (`app/var`) this Konak does not know (`folder_entry_unknown`), whose files go to the default. */
export function restoreFolderChoices(placed: string[], folders: Record<string, Record<string, string>>, unknown: string[]): Record<string, Record<string, string>> {
  const out: Record<string, Record<string, string>> = {};
  for (const a of placed) {
    const known = Object.entries(folders[a] ?? {}).filter(([v]) => !unknown.includes(`${a}/${v}`));
    if (known.length) out[a] = Object.fromEntries(known);
  }
  return out;
}

export type FolderResult = { written: number; identical: number; kept_both: number; replaced: number; failed: number; error: string | null; incomplete: number; unfinished?: boolean };
export type BackupProgress = {
  state: "running" | "done" | "failed" | "cancelled";
  step: string;
  app: string | null;
  done_bytes: number | null;
  total_bytes: number | null;
  /** A locale code (`errors.<code>`); the technical text is in `detail`. */
  error: string | null;
  detail?: string | null;
  /** Backup, on the final `done` event: items left out and notes on them. */
  skipped?: number | null;
  notes?: string[] | null;
  /** Restore only, on the final event. */
  summary?: {
    restored: { id: string; name: string; renamed_from: string | null }[];
    /** `log`: a saved, redacted container log of the failed app. */
    failed: { id: string; error: string; detail: string | null; log: string | null }[];
    libraries: Record<string, FolderResult>;
    content: Record<string, FolderResult>;
    notes: string[];
    /** Apps whose user folders here got nothing from the restore and are empty. */
    files_missing: { id: string; folder: string }[];
  };
};

/** Ports Caddy serves on. `http` is not 80 while another program holds port 80 (`port80_owner`). */
export type WebPorts = { http: number; https: number; port80_owner: string | null };
/** Used until the backend reports the home page URL, which carries the port on the fallback. */
export const DEFAULT_HOME_URL = "http://konak.local";
export const certUrl = (home: string) => `${home}/konak-root.crt`;
/** What the app page shows under the `.local` address: the IP address while it is served, or why a
 *  claimed app can never have one. Nothing for an app that could have one but has no live site now
 *  (stopped, no LAN IP, its site dropped), nor before the app is claimed. */
export type IpAccess = { url: string } | { reason: "https" | "name_only" } | null;
export function ipAccess(app: AppInfo): IpAccess {
  if (app.lan_url) return { url: app.lan_url };
  if (!app.claimed || !app.url) return null;
  if (app.https) return { reason: "https" };
  if (!app.lan_access) return { reason: "name_only" };
  return null;
}
/** The first account's user to show on the app page: only while the app is not claimed. */
export const firstLoginUser = (app: AppInfo): string | null => (app.claimed ? null : (app.first_login_user ?? null));

/** The app's own setup text (`setup` in its locale files: how to finish its first sign-in, such as a
 *  default account to change), shown only while the app is not claimed. */
export function setupText(app: AppInfo): string | null {
  if (app.claimed) return null;
  const key = `apps.${app.id}.setup`;
  const text = t(key);
  return text === key ? null : text;
}

/** The claim banner's opening lines, before "only this PC can open it": the generic first-visitor
 *  sentence only for an app with neither a first login (its account exists already) nor its own
 *  setup text, which each replace it. */
export function claimLines(app: AppInfo): string[] {
  const setup = setupText(app);
  const lines = [firstLoginUser(app) ? t("panel.first_login.notice") : null, setup].filter((l): l is string => l !== null);
  return lines.length ? lines : [t("panel.claim.notice")];
}

/** A value fetched only when first asked for, then kept by its holder (a component instance) until
 *  `forget`; a failed fetch keeps nothing. */
export function onRequest(fetch: () => Promise<string>): { get: () => Promise<string>; forget: () => void } {
  let value: string | null = null;
  return {
    get: async () => (value ??= await fetch()),
    forget: () => {
      value = null;
    },
  };
}
export const hostOf = (url: string) => url.replace(/^https?:\/\//, "");
/** ":18080" while Caddy is on its fallback port, "" on port 80. */
export const portSuffix = (ports: WebPorts | null) => (ports && ports.http !== 80 ? `:${ports.http}` : "");

/** Display name from the app's catalog folder. Every catalog app has one (the tests check it); the id
 *  stands in only for an app this Konak's catalog does not have (a kept or removed app). */
export function appName(id: string): string {
  const key = `apps.${id}.name`;
  const text = t(key);
  return text === key ? id : text;
}

/** What a backup an AI agent asks for holds (`confirm::BackupChoice`). */
export type BackupChoice = { apps: string[]; libraries: string[]; content: string[]; estimate_bytes: number | null; from_settings: boolean };

/** The dialog's lines for such a backup: its apps, shared folders and app files, then the estimate and where the choice comes from. */
export function backupLines(b: BackupChoice): { items: string[]; estimate: string | null; source: string } {
  const items = [
    ...b.apps.map(appName),
    ...(b.libraries.includes("photos") ? [t("panel.settings.include_photos")] : []),
    ...(b.libraries.includes("media") ? [t("panel.settings.include_media")] : []),
    ...b.content.map((id) => t("panel.mcp.backup.files_of", { app: appName(id) })),
  ];
  const hasFiles = b.libraries.length > 0 || b.content.length > 0;
  const estimate = !hasFiles ? null : b.estimate_bytes === null ? t("panel.mcp.backup.estimate_unknown") : t("panel.mcp.backup.estimate", { size: formatBytes(b.estimate_bytes) });
  return { items, estimate, source: t(b.from_settings ? "panel.mcp.backup.from_settings" : "panel.mcp.backup.this_run") };
}

export function appDescription(id: string): string | null {
  const key = `apps.${id}.description`;
  const text = t(key);
  return text === key ? null : text;
}

/** Tile color behind an app's initial, from its meta.json; white text passes 4.5:1 on each. */
export const tileColor = (id: string) => appMeta[id]?.color ?? "#475569";

/** `p`'s value, or `fallback` when it fails or takes longer than `ms` (a call the panel must not wait on forever). */
export function within<T, F>(p: Promise<T>, ms: number, fallback: F): Promise<T | F> {
  return Promise.race([p.catch(() => fallback), new Promise<F>((resolve) => setTimeout(() => resolve(fallback), ms))]);
}

/** `get_settings`' answer, or the text to show when it fails or does not come within `ms` (a hang would
 *  leave the Settings page loading, with no theme control). */
export function settingsWithin(p: Promise<Settings>, ms: number): Promise<{ settings: Settings } | { error: string | null }> {
  const answer = p.then(
    (settings) => ({ settings }),
    (e) => ({ error: errorText(e).message ?? errorText(e).details }),
  );
  return within(answer, ms, { error: t("panel.settings.not_answering") });
}

/** Why an app's update section says it is offline, or null. Not while its update runs or Konak holds it (after a
 *  reload): it may be offline on purpose then; the notice is for what is left after. */
export function offlineCause(info: PendingApp | undefined, run: UpdateRun | undefined, busy: Op | undefined): NonNullable<PendingApp["offline_cause"]> | null {
  return info?.offline && run?.state !== "running" && !busy ? (info.offline_cause ?? "no_snapshot") : null;
}

/** The restore's note for a shared folder (Photos, Media) the apps `needing` it keep files in: "needs" when the
 *  backup holds it but it is not chosen, "absent" when the backup does not hold it, null otherwise. */
export function libraryWarning(needing: string[], inBackup: boolean, chosen: boolean): "needs" | "absent" | null {
  if (!needing.length) return null;
  if (!inBackup) return "absent";
  return chosen ? null : "needs";
}

/** 1536 MiB -> "1.5 GB", 300 MiB -> "300 MB" (binary units, shown with the usual short names). */
export function formatBytes(bytes: number): string {
  if (bytes < 1_048_576) return `${bytes > 0 ? Math.max(1, Math.round(bytes / 1024)) : 0} KB`;
  const mb = bytes / 1_048_576;
  if (mb < 1024) return `${Math.round(mb)} MB`;
  const gb = mb / 1024;
  return `${gb < 10 ? Math.round(gb * 10) / 10 : Math.round(gb)} GB`;
}

/** Problems for This PC: diagnostics that did not pass, plus missing firewall rules (no diagnostic covers
 *  them). Null until either is known. */
export function hostProblems(host: HostInfo | null, checks: Check[] | null): number | null {
  if (!host && !checks) return null;
  return (checks?.filter((c) => c.status !== "ok").length ?? 0) + (host && !host.network.firewall_ok ? 1 : 0);
}

export function errorText(error: unknown): ErrorText {
  const e = String(error);
  if (has(`errors.${e}`)) return { message: t(`errors.${e}`), details: null };
  // A code with the folder it is about: `storage_folder_missing: C:\...`.
  const m = /^(storage_folder_missing|storage_folder_invalid|install_folder_invalid|install_folder_moved|install_folder_conflict|install_folder_not_writable|install_folder_no_case|install_folder_sensitive): (.+)$/s.exec(e);
  if (m) return { message: t(`errors.${m[1]}`, { folder: m[2] }), details: null };
  // An update's failure that also says the state rewind's hook failed (`<reason>; update_after_state_rewind_failed`):
  // the reason as usual, then the note's text.
  const n = /^(.*); (update_after_state_rewind_failed)$/s.exec(e);
  if (n) {
    const base = errorText(n[1]);
    return { message: [base.message, t(`errors.${n[2]}`)].filter(Boolean).join(" "), details: base.details ?? (base.message ? null : n[1]) };
  }
  // An earlier restore turn that did not finish, with the app it was for: the way out names that app.
  const r = /^restore_aside_exists: ([a-z0-9][a-z0-9-]*): (.+)$/s.exec(e);
  if (r) return { message: t("errors.restore_aside_exists_app", { app: appName(r[1]) }), details: r[2] };
  // Any other code with what it is about after it (`storage_folder_missing: <folder>`): the text,
  // and the rest for the details.
  const c = /^([a-z][a-z0-9_]*): (.+)$/s.exec(e);
  if (c && has(`errors.${c[1]}`)) return { message: t(`errors.${c[1]}`), details: c[2] };
  return { message: null, details: e };
}

// Same rule as catalog::valid_label, used by apps::validate_name: a lower-case DNS label.
const LABEL = /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/;

/** Local checks of apps::validate_name; returns an error code or null. */
export function nameError(name: string, id: string, apps: AppInfo[]): string | null {
  if (!LABEL.test(name)) return "invalid_name";
  if (name === "konak") return "name_reserved";
  if (apps.some((a) => a.id !== id && a.name === name)) return "name_in_use";
  return null;
}

// Updates: the contract of `pending_updates`, `update_app`, `undo_update` and `update-progress`
// (src-tauri/src/updates.rs, update.rs, lib.rs).
/** One step of a chain; `from` is null only for the single step of an unknown installed revision. */
export type UpdateStep = { from: number | null; to: number; breaking: boolean; security: boolean };
export type Pending =
  | { kind: "up_to_date" }
  | { kind: "steps"; steps: UpdateStep[] }
  | { kind: "no_path"; installed: number }
  | { kind: "unknown_version"; steps: UpdateStep[] }
  | { kind: "record_newer" }
  | { kind: "not_in_catalog" };
/** The last update, kept for Undo until its snapshot expires. */
export type LastUpdate = { from: number | null; to: number; unix: number };
export type PendingApp = {
  id: string;
  pending: Pending;
  last_update: LastUpdate | null;
  /** The revision the user undid: not offered again, but a newer one is. */
  skipped_revision: number | null;
  estimate: { downtime_s: number | null; disk_bytes: number | null };
  /** The route is closed after an update or Undo that did not finish; Konak tries again at its next start. */
  offline: boolean;
  /** update / undo: the app's snapshot is kept; no_snapshot: none was taken; stuck: Konak cannot finish or roll it back. Null when only the route is known paused. */
  offline_cause: "update" | "undo" | "no_snapshot" | "stuck" | null;
};
/** `step` is the engine's (`check`, `pull`, `render:<rev>`, `rollback`, ...); `state` says when it ends. */
export type UpdateProgress = { id: string; step: string; state: "running" | "done" | "failed"; error: string | null };
/** An update or Undo the panel follows: the rows it shows, the step it is at, and how it ended. */
export type UpdateRun = { op: "update" | "undo"; rows: string[]; at: string; state: UpdateProgress["state"]; failed?: string[]; end?: string };

/** `update::UNDO_DAYS`: how long an update can be undone. */
export const UNDO_DAYS = 7;
export const undoUntil = (last: LastUpdate) => last.unix + UNDO_DAYS * 86400;
export const canUndo = (last: LastUpdate | null, nowUnix = Date.now() / 1000) => !!last && nowUnix <= undoUntil(last);
/** Apps an install is under way for that the app list does not hold yet (`null`: not loaded). */
export const pendingInstalls = (apps: AppInfo[] | null, busy: Record<string, Op>) =>
  apps === null ? [] : Object.keys(busy).filter((id) => busy[id] === "install" && !apps.some((a) => a.id === id));

/** A certificate fingerprint (`AB:0C:...`) as `certutil -dump` prints its `Cert Hash(sha256)`. */
export const certutilHash = (fingerprint: string) => fingerprint.replaceAll(":", "").toLowerCase();

/** When Undo ends, with the time: the button goes at that second, not at the end of the day. */
export const undoDeadline = (last: LastUpdate, locale: string, timeZone?: string) =>
  new Date(undoUntil(last) * 1000).toLocaleString(locale, { day: "numeric", month: "short", year: "numeric", hour: "numeric", minute: "2-digit", timeZone });

/** The steps an update would take, or null when there is nothing to update. */
export function updateSteps(p: Pending): UpdateStep[] | null {
  return p.kind === "steps" || p.kind === "unknown_version" ? p.steps : null;
}

/** Offered updates: steps whose target the user has not undone. */
export function offered(p: PendingApp): boolean {
  const steps = updateSteps(p.pending);
  return !!steps && p.skipped_revision !== steps[steps.length - 1].to;
}

/** An app's release notes for one revision, or null when the catalog has none. */
export function releaseNotes(id: string, rev: number): string | null {
  const key = `apps.${id}.notes.${rev}`;
  const text = t(key);
  return text === key ? null : text;
}

/** The rows an update shows while it runs, from the chain it takes; Undo checks, then restores. */
export function runRows(op: "update" | "undo", steps: UpdateStep[] | null): string[] {
  if (op === "undo") return ["check", "undo"];
  return ["check", "preflight", "pull", "stop", "snapshot", ...(steps ?? []).map((s) => `render:${s.to}`), "commit"];
}

/** A run after one `update-progress` event. A step the rows do not name is put after the current one.
 *  A rollback follows a failed row: that row is marked failed and the rows it no longer reaches go.
 *  On the end, the current row fails too, unless it is a rollback that worked. */
export function advance(run: UpdateRun, p: UpdateProgress): UpdateRun {
  const failed = run.failed ?? [];
  if (p.state !== "running") {
    if (p.state !== "failed") return { ...run, state: p.state };
    const rolledBack = run.at === "rollback" && p.step !== "rollback";
    return { ...run, state: p.state, failed: rolledBack ? failed : [...failed, run.at], end: p.step };
  }
  if (p.step === "done") return run;
  const at = run.rows.indexOf(run.at);
  if (p.step === "rollback") return { ...run, rows: [...run.rows.slice(0, at + 1), "rollback"], at: p.step, failed: [...failed, run.at] };
  const rows = run.rows.includes(p.step) ? run.rows : [...run.rows.slice(0, at + 1), p.step, ...run.rows.slice(at + 1)];
  return { ...run, rows, at: p.step, state: "running" };
}

/** A failed update that was put back: it got past its check (a refusal there changed nothing, and can
 *  follow an earlier update that left the app offline), and neither its rollback nor the restart of the
 *  old app failed. */
export const asBefore = (run: UpdateRun) =>
  run.op === "update" && run.state === "failed" && run.end !== "check" && run.end !== "rollback" && run.end !== "restart_old";

/** Each row's state, for StepList. */
export function rowStates(run: UpdateRun): { id: string; state: "pending" | "running" | "done" | "failed" }[] {
  const at = run.rows.indexOf(run.at);
  return run.rows.map((id, i) => {
    if (run.failed?.includes(id)) return { id, state: "failed" };
    if (i < at) return { id, state: "done" };
    if (i === at) return { id, state: run.state === "running" ? "running" : "done" };
    return { id, state: "pending" };
  });
}

/** Search text folded for matching: lower case in the UI's language, with dotted and dotless I as one
 * letter (Turkish "İ", "ı" and English "I", "i"), so either spelling finds an app. */
const fold = (s: string, lang: string) => s.toLocaleLowerCase(lang).normalize("NFD").replace(/̇/g, "").replace(/ı/g, "i");

/** Whether `text` contains the search `query` (blank matches everything). */
export function matchesQuery(text: string, query: string, lang: string): boolean {
  return fold(text, lang).includes(fold(query.trim(), lang));
}

/** The header's label key for a Windows network category; a domain network has its own, and an
 * unknown one (no connection profile) none. */
export function networkKey(category: string): string | null {
  if (category === "Public") return "panel.header.network_public";
  if (category === "Private") return "panel.header.network_private";
  if (category === "DomainAuthenticated") return "panel.header.network_domain";
  return null;
}
