// Dev-only stand-in for the Tauri backend, so the UI can be viewed in a plain browser with `npm run dev`.
// Loaded from +layout.ts only when import.meta.env.DEV is true and the page is not inside Tauri; the
// production build drops it. URL flags: ?setup (first-run flow), ?public (Public network notice),
// ?empty (no apps installed), ?storage (storage failed, Try again clears it), ?held (an app held busy by the startup recovery for 6 s), ?port80 (port 80 taken, fallback port), ?firewall (missing firewall rules), ?stale (a failing diagnostic), ?mcp=<op> (an AI agent request waiting for confirmation, e.g. ?mcp=remove; ?mcp=backup shows a backup, add &run for a per-run choice; ?mcp=update shows the step list), ?noport (Vaultwarden's port unknown). Vaultwarden starts unclaimed (claim it to see an HTTPS app's page); newly installed apps are unclaimed too. Memos stands in for an app whose first account Konak set up at install (`first_login`): unclaimed, it shows the user and the password (Show, Copy; ?firstloginfail makes the read fail, ?clipboardbusy the copy) until it is claimed. Vaultwarden carries a `setup` text (an app's own words on its first sign-in, shown until the claim), added to its texts by this mock only. App page by IP address: Jellyfin has a live IP address, Nextcloud works only with its name. Rename to "taken" to see the LAN conflict error. ?showcase: eight apps set up and running (the README's screenshots).
// Updates: Jellyfin has an update (a security step, then a breaking one), Nextcloud (running) and
// Immich (stopped, and it stays stopped) can undo theirs, Vaultwarden has no path. ?upd=<kind> gives Jellyfin another state
// (unknown_version, record_newer, not_in_catalog, up_to_date, skipped); ?updfail fails the update and
// rolls it back, ?updrollback fails the rollback too (the offline notice), ?updrestart fails the restart of
// the old app before a snapshot (offline, no snapshot), ?undofail fails an Undo there. ?offline starts with
// Jellyfin offline after a failed update (as after a reload).
// Konak's own update: ?konakupd offers Konak 0.2.0 (Install now fails with ?konakfail, else it "restarts" the page).
// Install wizard (use ?empty to install any app): ?lowram (3 GB, too little for Immich), ?holdsfiles (the
// suggested folder already holds files), ?folderproblem (every folder overlaps another), ?nametaken (the
// suggested name is taken on the LAN, so the wizard starts from <name>-2; any name "taken" is too), ?settingsfail (the settings
// cannot be read: the backup page offers no choice), ?settingshang (they never answer), ?installfail (the install fails). A folder
// picked in the wizard holds files (its size takes 3 s to count). ?someapps: backups include only Jellyfin;
// ?nobackup: backups not set up; ?contentbackup: Nextcloud's files are in them. ?keptdata: Nextcloud was removed
// with its data kept, its files in D:\Cloud (?keptmissing: that folder is gone; ?keptsensitive: that folder is now
// refused as one holding secrets). "Start afresh…" deletes the kept data (?forgetfail: refused, an update is pending;
// ?keptdefault: the kept folder is the default one; ?keptvault: Vaultwarden, whose data is all inside Konak, kept too;
// ?keptlistfail: the list of kept apps cannot be read). App page: ?bothfolders gives Nextcloud a Photos library as well (content and library). ?lang=tr or ?lang=en sets the language.
import { emit } from "@tauri-apps/api/event";
import { mockIPC } from "@tauri-apps/api/mocks";
import { appMeta, appTexts } from "#lib/catalog.ts";
import type { AppFolder, AppInfo, Manifest, Op, PendingApp, UpdateStep } from "#lib/panel/api.ts";

/** How many restore notices were dismissed since the page loaded (`restore_notice`). */
let restoreNoticesDismissed = 0;

const q = new URLSearchParams(location.search);
const port = q.has("port80") ? ":18080" : "";
const wait = (ms: number) => new Promise((r) => setTimeout(r, ms));

// In panel order, as `list_catalog` gives it: (`order` in the app's meta.json, id).
const catalog: Manifest[] = [
  { id: "jellyfin", default_name: "jellyfin", https: false, min_ram_mb: 2048, claim_at_install: false, storage: [{ var: "MEDIA_DIR", role: "library", library: "media", access: "ro" }] },
  { id: "immich", default_name: "photos", https: false, min_ram_mb: 6144, claim_at_install: false, storage: [{ var: "UPLOAD_LOCATION", role: "library", library: "photos", access: "rw" }] },
  { id: "vaultwarden", default_name: "vault", https: true, min_ram_mb: 256, claim_at_install: true, storage: [] },
  { id: "memos", default_name: "memos", https: false, min_ram_mb: 256, claim_at_install: false, storage: [] },
  { id: "nextcloud", default_name: "cloud", https: false, min_ram_mb: 1024, claim_at_install: false, storage: [{ var: "NC_FILES", role: "content" }, ...(q.has("bothfolders") ? [{ var: "PHOTOS_DIR", role: "library" as const, library: "photos", access: "ro" as const }] : [])] },
  { id: "paperless-ngx", default_name: "paperless", https: false, min_ram_mb: 2048, claim_at_install: false, storage: [{ var: "PAPERLESS_CONSUME", role: "content" }] },
  { id: "mealie", default_name: "mealie", https: false, min_ram_mb: 512, claim_at_install: false, storage: [] },
  { id: "actual-budget", default_name: "actual", https: true, min_ram_mb: 512, claim_at_install: false, storage: [] },
  { id: "audiobookshelf", default_name: "audiobooks", https: false, min_ram_mb: 512, claim_at_install: false, storage: [{ var: "MEDIA_DIR", role: "library", library: "media", access: "ro" }] },
  { id: "vikunja", default_name: "vikunja", https: false, min_ram_mb: 256, claim_at_install: false, storage: [] },
  { id: "linkding", default_name: "linkding", https: false, min_ram_mb: 256, claim_at_install: false, storage: [] },
  { id: "uptime-kuma", default_name: "uptime-kuma", https: false, min_ram_mb: 384, claim_at_install: false, storage: [] },
];
catalog.sort((a, b) => appMeta[a.id].order - appMeta[b.id].order || a.id.localeCompare(b.id));

// Container names as compose shows them; health only where the image defines a check.
const containers: Record<string, AppInfo["containers"]> = {
  jellyfin: [{ name: "jellyfin-1", state: "running", health: "healthy" }],
  immich: [
    { name: "server-1", state: "exited", health: null },
    { name: "machine-learning-1", state: "exited", health: null },
    { name: "database-1", state: "exited", health: null },
    { name: "redis-1", state: "exited", health: null },
  ],
  nextcloud: [
    { name: "app-1", state: "running", health: "starting" },
    { name: "db-1", state: "running", health: "healthy" },
    { name: "redis-1", state: "running", health: null },
    { name: "cron-1", state: "running", health: null },
  ],
  vaultwarden: [{ name: "vaultwarden-1", state: "running", health: "healthy" }],
  memos: [{ name: "memos-1", state: "running", health: null }],
  "paperless-ngx": [
    { name: "paperless-ngx", state: "running", health: "healthy" },
    { name: "broker-1", state: "running", health: null },
  ],
  mealie: [{ name: "mealie", state: "running", health: null }],
  "actual-budget": [{ name: "actual-budget", state: "running", health: null }],
  audiobookshelf: [{ name: "audiobookshelf", state: "running", health: null }],
};
/** The apps with a first account set up at install (`first_login`): their user. */
const firstLogin: Record<string, string> = { memos: "admin" };

const GB = 1024 ** 3;
/** The content root: an app's suggested content folder is `<DATA><default name>`. */
const DATA = "C:\\Users\\you\\Konak\\Data\\";
/** Nextcloud's folder kept after a removal (?keptdata). */
const KEPT = "D:\\Cloud";
/** Nextcloud was removed with its data kept, until "Start afresh" deletes it. */
let keptData = q.has("keptdata") || q.has("keptmissing") || q.has("keptsensitive");
/** ?keptdefault: Nextcloud's kept folder is its default one; ?keptvault: Vaultwarden (no Windows folder) was removed with its data kept. */
let keptDefault = q.has("keptdefault");
let keptVault = q.has("keptvault");
const hostInfo = () => ({
  ready: true,
  distro: { name: "konak-podman", running: true },
  pc_memory_bytes: q.has("lowram") ? 4 * GB : 64 * GB,
  memory: q.has("lowram") ? { used_bytes: 1.1 * GB, total_bytes: 3 * GB } : { used_bytes: 7.4 * GB, total_bytes: 64 * GB },
  data_drive: { letter: "C:", free_bytes: 412 * GB, total_bytes: 953 * GB },
  folder_drives: [{ letter: "D:", free_bytes: 1210 * GB, total_bytes: 1863 * GB }],
  network: { lan_ip: "192.168.1.20", adapter: "Ethernet", category: q.has("public") ? "Public" : "Private", firewall_ok: !firewallMissing, konak_owns_port80: true },
});
const checks = () => [
  { check: "forward_policy", status: "ok", evidence: "no FORWARD chain with a DROP policy", fix: "", code: "forward_policy.ok" },
  { check: "stale_netavark", status: q.has("stale") ? "fail" : "ok", evidence: q.has("stale") ? "DNAT jump for port 17104 points at a dead network" : "every netavark rule belongs to a live network", fix: "In Konak's distro as root, delete only that network's rules, then run `podman network reload --all`.", code: q.has("stale") ? "stale_netavark.foreign" : "stale_netavark.ok", args: q.has("stale") ? { ports: "17104" } : { containers: "6", open: "5" } },
  { check: "keepalive", status: "ok", evidence: "keepalive pid 1234 alive, distro konak-podman running", fix: "", code: "keepalive.ok" },
  { check: "port80_owner", status: "ok", evidence: "Konak's caddy (pid 4321) listens on 192.168.1.20:80", fix: "", code: "port80_owner.ok" },
  { check: "lan_adapter", status: "ok", evidence: "LAN IP 192.168.1.20 on Ethernet (Intel Ethernet)", fix: "", code: "lan_adapter.ok", args: { ip: "192.168.1.20", adapter: "Ethernet" } },
];

/** An app's Windows folders as `apps::windows_folders` lists them: content folders, then libraries (a shared one once). */
function folderPaths(m: Manifest, name: string): AppFolder[] {
  const library: Record<string, string> = { media: "C:\\Users\\you\\Konak\\Media", photos: "C:\\Users\\you\\Konak\\Photos" };
  const content = m.storage.filter((s) => s.role === "content").map((s): AppFolder => ({ var: s.var, role: "content", library: null, access: null, path: `${DATA}${name}` }));
  const libs = m.storage.filter((s) => s.role === "library").map((s): AppFolder => ({ var: s.var, role: "library", library: s.library!, access: s.access ?? "ro", path: library[s.library!] }));
  return [...content, ...libs];
}

function info(id: string, name: string, status: AppInfo["status"], claimed = true): AppInfo {
  const m = catalog.find((c) => c.id === id)!;
  const url = m.https ? `https://${name}.local${port && ":18443"}` : `http://${name}.local${port}`;
  // The port Konak gave the app at install (the catalog has none).
  // ?noport: Vaultwarden's install record is unreadable, so Konak does not know its port.
  const known = !(q.has("noport") && id === "vaultwarden");
  const appPort = known ? 17101 + catalog.indexOf(m) : null;
  const local_url = known ? `http://127.0.0.1:${appPort}` : null;
  // Stands in for the backend's `apps::live_lan_url`: one HTTP app is served by the LAN IP while it runs.
  const lan_access = id === "jellyfin";
  const lan_url = lan_access && known && claimed && status !== "stopped" ? `http://192.168.1.20:${(appPort ?? 0) + 100}` : null;
  return { id, name, url: known ? url : null, local_url, https: m.https, lan_access, lan_url, port: appPort, installed_unix: 1763800000, claimed, stopped: status === "stopped", status, containers: status === "stopped" ? [] : (containers[id] ?? []), folders: folderPaths(m, name), blocked: null, rewind_pending: q.has("rewindpending") && id === "nextcloud", first_login_user: claimed ? null : (firstLogin[id] ?? null) };
}

// ?showcase: a household's apps, all set up and running, for the README's screenshots.
let apps: AppInfo[] = q.has("empty")
  ? []
  : q.has("showcase")
  ? [info("jellyfin", "movies", "running"), info("immich", "photos", "running"), info("nextcloud", "cloud", "running"), info("vaultwarden", "vault", "running"), info("paperless-ngx", "documents", "running"), info("mealie", "recipes", "running"), info("actual-budget", "budget", "running"), info("audiobookshelf", "audiobooks", "running")]
  : [info("jellyfin", "movies", "running"), info("nextcloud", "cloud", "starting"), info("vaultwarden", "vault", "running", false), info("immich", "photos", "stopped"), info("memos", "notes", "running", false)];

const logs = [
  "jellyfin  | [10:41:02] [INF] Jellyfin version: 10.11.2",
  "jellyfin  | [10:41:03] [INF] Startup complete 0:00:04.21",
  "jellyfin  | [10:41:03] [INF] Kestrel is listening on http://0.0.0.0:8096",
  "jellyfin  | [10:42:17] [INF] Scanning library /media: 1,284 items",
  "jellyfin  | [10:42:19] [WRN] Slow query detected in library scan (412 ms)",
  "jellyfin  | [10:43:00] [INF] API_KEY=[redacted] loaded from environment",
].join("\n");

const chain: UpdateStep[] = [
  { from: 1, to: 2, breaking: false, security: true },
  { from: 2, to: 3, breaking: true, security: false },
];
const nowUnix = () => Math.floor(Date.now() / 1000);
const pend = (id: string, pending: PendingApp["pending"], extra: Partial<PendingApp> = {}): PendingApp => ({
  id,
  pending,
  last_update: null,
  skipped_revision: null,
  estimate: "steps" in pending ? { downtime_s: 420, disk_bytes: 1.2 * 1024 ** 3 } : { downtime_s: null, disk_bytes: null },
  offline: false,
  offline_cause: null,
  ...extra,
});
function jellyfinUpdate(): PendingApp {
  switch (q.get("upd")) {
    case "unknown_version":
      return pend("jellyfin", { kind: "unknown_version", steps: [{ from: null, to: 3, breaking: true, security: false }] });
    case "record_newer":
      return pend("jellyfin", { kind: "record_newer" });
    case "not_in_catalog":
      return pend("jellyfin", { kind: "not_in_catalog" });
    case "up_to_date":
      return pend("jellyfin", { kind: "up_to_date" });
    case "skipped":
      return pend("jellyfin", { kind: "steps", steps: chain }, { skipped_revision: 3 });
    default:
      return pend("jellyfin", { kind: "steps", steps: chain }, q.has("offline") ? { offline: true, offline_cause: "update" } : {});
  }
}
let updates: PendingApp[] = [
  jellyfinUpdate(),
  pend("nextcloud", { kind: "up_to_date" }, { last_update: { from: 1, to: 2, unix: nowUnix() - 2 * 86400 } }),
  pend("vaultwarden", { kind: "no_path", installed: 4 }),
  pend("immich", { kind: "up_to_date" }, { last_update: { from: 1, to: 2, unix: nowUnix() - 86400 } }),
];
const setUpdate = (id: string, patch: Partial<PendingApp>) => (updates = updates.map((u) => (u.id === id ? { ...u, ...patch } : u)));

/** Emits an update's or Undo's steps one per `ms`, then its end (`failAt`: the step it fails at). */
function updateRun(id: string, op: "update" | "undo", steps: string[], failAt: string | null, error: string | null, after: () => void, ms = 1200, failed: () => void = () => {}) {
  emit("app-progress", { id, op, state: "running", error: null });
  steps.forEach((step, i) => setTimeout(() => emit("update-progress", { id, step, state: "running", error: null }), i * ms));
  setTimeout(() => {
    emit("update-progress", { id, step: failAt ?? "done", state: failAt ? "failed" : "done", error });
    if (!failAt) after();
    else failed();
    emit("app-progress", { id, op, state: failAt ? "failed" : "done", error });
  }, steps.length * ms);
}

let firewallMissing = q.has("firewall");
let repairing = false;
// ?storage: Konak's storage could not be prepared (a raw failure text, so the generic message shows); "Try again" clears it.
let storageError: string | null = q.has("storage") ? "mount failed: /mnt/konak: device busy" : null;
const steps = ["preflight", "admin", "reboot", "distro", "systemd", "engine", "network"];
const status = () => ({
  steps: steps.map((id) => ({ id, state: q.has("setup") ? "pending" : "done" })),
  running: false,
  error: null,
  reboot_needed: false,
  done: !q.has("setup"),
  url: `http://konak.local${port}`,
  web_ports: port ? { http: 18080, https: 18443, port80_owner: "httpd.exe (pid 4120)" } : { http: 80, https: 443, port80_owner: null },
  network_category: q.has("public") ? "Public" : "Private",
  firewall_missing: firewallMissing,
  repairing,
  repair_error: null,
  storage_error: storageError,
  // `?pipeoff` (another program holds the name) or `?pipeoff=failed`.
  mcp_pipe_off: q.has("pipeoff") ? (q.get("pipeoff") === "failed" ? "failed" : "taken") : null,
  summary: q.has("setup") ? null : { minutes: 11.4, uac_prompts: 1, reboots: 1, download_mb: 612 },
});

let konakUpdate = {
  current: "0.1.0",
  offer: q.has("konakupd") ? { version: "0.2.0", notes: "Konak can now update itself.\nFaster backups." } : null,
  checked_at: Math.floor(Date.now() / 1000) - 3600,
  error: null as string | null,
  installing: false,
};

let settings = {
  language: q.get("lang") ?? "system",
  autostart: true,
  konak_update_check: true,
  konak_auto_update: false,
  backup: {
    location: q.has("nobackup") ? null : "D:\\Backups\\Konak",
    schedule: { kind: "daily", time: "03:00", weekday: 1 },
    keep: 7,
    include: { apps: q.has("someapps") ? ["jellyfin"] : ([] as string[]), libraries: q.has("showcase") ? ["photos"] : ([] as string[]), content: q.has("contentbackup") ? ["nextcloud"] : q.has("showcase") ? ["nextcloud", "paperless-ngx"] : ([] as string[]) },
    password_set: !q.has("nobackup"),
  },
};
const day = 86400;
const household = ["jellyfin", "immich", "nextcloud", "vaultwarden", "paperless-ngx", "mealie", "actual-budget", "audiobookshelf"];
let backups = q.has("showcase")
  ? [0, 1, 2].map((n) => ({ file: `konak-2026112${5 - n}-030000.konakbackup`, created_unix: new Date(2026, 10, 25 - n, 3, 0).getTime() / 1000, size_bytes: (14.2 - n * 0.3) * GB, apps: household, status: "ok", error: null }))
  : [
  { file: "konak-20261125-030000.konakbackup", created_unix: 1795575600, size_bytes: 3.2 * GB, apps: ["jellyfin", "nextcloud", "vaultwarden"], status: "ok", error: null },
  { file: "", created_unix: 1795575600 - day, size_bytes: 0, apps: ["jellyfin", "nextcloud"], status: "failed", error: "backup_no_space", detail: "write D:\\Backups\\konak.partial: There is not enough space on the disk. (os error 112)" },
  { file: "konak-20261120-030000.konakbackup", created_unix: 1795575600 - 5 * day, size_bytes: 2.9 * GB, apps: ["jellyfin"], status: "unverified", error: null },
  ];

function progress(event: string, steps: [string, string | null][], ms = 600) {
  return [
    ...steps.map(([step, app], i) =>
      setTimeout(() => emit(event, { state: "running", step, app, done_bytes: i, total_bytes: steps.length, error: null }), i * ms),
    ),
    setTimeout(() => emit(event, { state: "done", step: "done", app: null, done_bytes: null, total_bytes: null, error: null }), steps.length * ms),
  ];
}

// The running mock restore, for `cancel_restore`.
let restoreRun: { ids: string[]; timers: ReturnType<typeof setTimeout>[] } | null = null;

function op(id: string, name: Op, work: () => string | null, ms = 1500) {
  emit("app-progress", { id, op: name, state: "running", error: null });
  wait(ms).then(() => {
    const error = work();
    emit("app-progress", { id, op: name, state: error ? "failed" : "done", error });
  });
}

export function installMock() {
  // An app's `setup` text comes from its catalog folder; this one exists only in the mock.
  appTexts.en.vaultwarden = { ...appTexts.en.vaultwarden, setup: "Sign in with the default account admin@example.com and the password changeme, then change the password before \"Done, make it available\"." };
  appTexts.tr.vaultwarden = { ...appTexts.tr.vaultwarden, setup: "admin@example.com varsayılan hesabı ve changeme parolasıyla giriş yapın, sonra \"Tamam, ağda erişime aç\" düğmesinden önce parolayı değiştirin." };
  mockIPC(
    async (cmd, args) => {
      const a = (args ?? {}) as Record<string, any>;
      switch (cmd) {
        case "get_status":
          return status();
        case "refresh_network":
          emit("status", status());
          return null;
        case "repair_network":
          repairing = true;
          emit("status", status());
          await wait(1500);
          repairing = false;
          firewallMissing = false;
          emit("status", status());
          return null;
        case "busy_apps":
          // ?held: Jellyfin is held by the startup recovery for 6 s, with no app-progress event.
          return q.has("held") && performance.now() < 6000 ? [["jellyfin", "recover"]] : [];
        case "retry_storage":
          if (storageError === null) return null;
          storageError = null;
          emit("status", status());
          return null;
        case "list_catalog":
          return catalog;
        case "list_apps":
          return apps;
        case "app_logs":
          await wait(300);
          return logs;
        case "ca_info":
          return {
            path: "C:\\Users\\dev\\AppData\\Local\\Konak\\ca\\root.crt",
            fingerprint: "3A:F1:9C:42:7B:E0:55:1D:C8:0A:64:9F:2E:B7:13:D6:8C:41:F0:A9:5E:72:3B:C6:0D:94:E8:1F:A3:57:26:BD",
          };
        case "trust_ca_on_this_pc":
          await wait(800);
          return null;
        case "install_app":
          console.info("[mock] install", a.id, a.choices);
          return op(a.id, "install", () => {
            if (q.has("installfail")) return "storage_folder_missing: D:\\Files\\Cloud";
            const m = catalog.find((c) => c.id === a.id)!;
            apps = [...apps, info(a.id, a.choices?.name ?? m.default_name, "starting", false)];
            return null;
          }, 3000);
        case "default_folders": {
          const m = catalog.find((c) => c.id === a.id)!;
          const library: Record<string, string> = { media: "C:\\Users\\you\\Konak\\Media", photos: "C:\\Users\\you\\Konak\\Photos" };
          const kept = m.id === "nextcloud" && keptData;
          const folders = Object.fromEntries(m.storage.map((s) => [s.var, s.role === "library" ? library[s.library!] : kept ? KEPT : `${DATA}${m.default_name}`]));
          return { folders, kept };
        }
        case "check_folder": {
          await wait(500);
          if (a.path === KEPT) return { exists: !q.has("keptmissing"), holds_files: !q.has("keptmissing"), free_bytes: 1210 * GB, total_bytes: 1863 * GB, problem: q.has("keptsensitive") ? "folder_sensitive" : null, cloud_synced: false, becomes_private: false };
          if (q.has("folderproblem")) return { exists: false, holds_files: false, free_bytes: null, total_bytes: null, problem: "folder_conflict", cloud_synced: false, becomes_private: false };
          const picked = !a.path.startsWith(DATA);
          const full = picked || q.has("holdsfiles");
          const space = picked ? { free_bytes: 1210 * GB, total_bytes: 1863 * GB } : { free_bytes: 412 * GB, total_bytes: 953 * GB };
          return { exists: full, holds_files: full, ...space, problem: null, cloud_synced: q.has("cloudsynced"), becomes_private: false };
        }
        case "folder_size":
          await wait(3000);
          return a.path.startsWith(DATA) ? 830 * 1_048_576 : 12.4 * GB;
        case "suggest_name": {
          await wait(800);
          const base = catalog.find((c) => c.id === a.id)?.default_name ?? null;
          return base && q.has("nametaken") ? `${base}-2` : base;
        }
        case "check_name":
          await wait(600);
          if (a.name === "taken" || (q.has("nametaken") && catalog.some((c) => c.default_name === a.name))) throw "name_taken_on_lan";
          return null;
        case "app_stats":
          return apps
            .filter((x) => x.status !== "stopped")
            .map((x, i) => ({ id: x.id, cpu_percent: [2.1, 31.4, 0.8, 6.3][i % 4], mem_bytes: [620, 410, 180, 1900][i % 4] * 1_048_576 }));
        case "host_info":
          return hostInfo();
        case "diagnose":
          await wait(900);
          return checks();
        case "stop_app":
          return op(a.id, "stop", () => ((apps = apps.map((x) => (x.id === a.id ? { ...x, stopped: true, status: "stopped", containers: [] } : x))), null));
        case "start_app":
          return op(a.id, "start", () => ((apps = apps.map((x) => (x.id === a.id ? { ...x, stopped: false, status: "running" } : x))), null));
        case "mcp_pending": {
          const op = q.get("mcp");
          if (!op) return null;
          // ?mcp=update: one security step, then one breaking step; the disk need could not be measured.
          const update =
            op === "update"
              ? {
                  from: 1,
                  to: 3,
                  steps: [
                    { from: 1, to: 2, breaking: false, security: true },
                    { from: 2, to: 3, breaking: true, security: false },
                  ],
                  accepted_breaking: [3],
                  downtime_s: 420,
                }
              : null;
          // ?mcp=backup: the settings' choice; add &run for a choice made for this backup only.
          const backup =
            op === "backup"
              ? q.has("run")
                ? { apps: ["jellyfin"], libraries: [], content: [], estimate_bytes: null, from_settings: false }
                : { apps: ["jellyfin", "immich"], libraries: ["photos", "media"], content: ["immich"], estimate_bytes: 5_400_000_000, from_settings: true }
              : null;
          return { id: "req-1", requester: "claude.exe", op, app: "jellyfin", name: op === "rename" ? "films" : null, delete_data: q.has("delete"), update, disk_bytes: null, backup,  expires_unix: Date.now() / 1000 + 300 };
        }
        case "notices_path":
          return "C:\\Users\\you\\AppData\\Local\\Konak\\THIRD-PARTY-NOTICES.txt";
        case "konak_update_status":
          return konakUpdate;
        case "konak_update_check":
          await wait(800);
          konakUpdate = { ...konakUpdate, checked_at: nowUnix(), error: null };
          emit("konak-update", konakUpdate);
          return konakUpdate;
        case "konak_update_install":
          konakUpdate = { ...konakUpdate, installing: true, error: null };
          emit("konak-update", konakUpdate);
          await wait(2000);
          if (q.has("konakfail")) {
            konakUpdate = { ...konakUpdate, installing: false, error: "konak_update_download" };
            emit("konak-update", konakUpdate);
            throw "konak_update_download";
          }
          location.reload();
          return null;
        case "pending_updates":
          await wait(300);
          return updates.filter((u) => apps.some((x) => x.id === u.id));
        case "update_app": {
          const u = updates.find((x) => x.id === a.id)!;
          const steps = "steps" in u.pending ? u.pending.steps : [];
          console.info("[mock] update", a);
          if (steps.length === 0) throw "update_up_to_date";
          if (a.expectedFrom !== steps[0].from) throw "update_changed";
          if (steps.some((s) => s.breaking && !(a.acceptedBreaking as number[]).includes(s.to))) throw "update_breaking_not_accepted";
          const renders = steps.filter((s) => s.to <= a.to).map((s) => `render:${s.to}`);
          const base = ["check", "preflight", "pull", "stop", "snapshot"];
          if (q.has("updrestart")) {
            const error = "stop failed: the app did not stop; starting the old app failed: health check timed out";
            return updateRun(a.id, "update", base, "restart_old", error, () => {}, 1200, () => setUpdate(a.id, { offline: true, offline_cause: "no_snapshot" }));
          }
          if (q.has("updfail") || q.has("updrollback")) {
            const rollback = q.has("updrollback");
            const error = rollback
              ? "health: revision 3 did not become healthy within 300 s; rollback failed: the snapshot could not be rewound"
              : "revision 3 did not become healthy within 300 s";
            return updateRun(a.id, "update", [...base, ...renders, "rollback"], rollback ? "rollback" : "health", error, () => {}, 1200, () => rollback && setUpdate(a.id, { offline: true, offline_cause: "update" }));
          }
          return updateRun(a.id, "update", [...base, ...renders, "commit", "done"], null, null, () =>
            setUpdate(a.id, { pending: { kind: "up_to_date" }, last_update: { from: steps[0].from, to: a.to, unix: nowUnix() }, estimate: { downtime_s: null, disk_bytes: null } }),
          );
        }
        case "undo_update": {
          const u = updates.find((x) => x.id === a.id)!;
          if (!u.last_update) throw "undo_unavailable";
          const last = u.last_update;
          const undoFailed = () => setUpdate(a.id, { offline: true, offline_cause: "undo" });
          return updateRun(a.id, "undo", ["check", "undo", "done"], q.has("undofail") ? "undo" : null, q.has("undofail") ? "the snapshot could not be rewound" : null, () => {
            setUpdate(a.id, { pending: { kind: "steps", steps: [{ from: last.from, to: last.to, breaking: false, security: false }] }, last_update: null, skipped_revision: last.to, estimate: { downtime_s: 300, disk_bytes: null } });
          }, 1200, undoFailed);
        }
        case "mcp_answer":
          console.info("[mock] mcp answer", a.id, a.approve);
          return null;
        case "user_file_sizes":
          await wait(300);
          return { libraries: { photos: 2.4 * GB, media: null }, content: { nextcloud: 830 * 1_048_576 } };
        case "get_settings":
          if (q.has("settingsfail")) throw "settings.json is unreadable: expected value at line 1 column 1";
          if (q.has("settingshang")) await new Promise(() => {});
          return settings;
        case "save_settings":
          if (a.settings.backup.keep < 1 || a.settings.backup.keep > 100) throw "settings_keep";
          settings = { ...a.settings, backup: { ...a.settings.backup, password_set: settings.backup.password_set } };
          return settings;
        case "set_backup_password":
          await wait(300);
          if (settings.backup.password_set && a.current !== "correct horse battery") throw "password_current_wrong";
          settings = { ...settings, backup: { ...settings.backup, password_set: true } };
          return null;
        case "firewall_programs":
          return ["C:\\Users\\me\\AppData\\Local\\Konak\\bin\\caddy.exe", "C:\\Users\\me\\AppData\\Local\\Konak\\bin\\mdns-responder.exe"];
        case "list_backups":
          return backups;
        case "backup_status":
          return { running: null };
        case "cancel_backup":
          throw "backup_not_running";
        case "restore_notice": {
          const q = new URLSearchParams(location.search);
          const waiting = [
            ...(q.has("rolledback") ? [{ app: "nextcloud", kind: "rolled_back" }] : []),
            ...(q.has("recordnotsaved") ? [{ app: "nextcloud", kind: "record_not_saved" }] : []),
          ];
          return waiting[restoreNoticesDismissed] ?? null;
        }
        case "dismiss_restore_notice":
          restoreNoticesDismissed++;
          return null;
        case "last_scheduled_backup":
          return new URLSearchParams(location.search).has("backupfail")
            ? { created_unix: 1795575600, status: "failed", error: "backup_no_space", detail: null, skipped: 0 }
            : null;
        case "backup_now":
          progress("backup-progress", [["prepare", null], ["app", "jellyfin"], ["app", "nextcloud"], ["photos", null], ["verify", null]]);
          setTimeout(() => (backups = [{ ...backups[0], file: "konak-new.konakbackup", created_unix: Date.now() / 1000 }, ...backups]), 3100);
          return null;
        case "inspect_backup":
          await wait(400);
          if (a.password && a.password !== "correct horse battery") throw "backup_wrong_password";
          return {
            format: 2,
            konak_version: "0.1.0",
            created_unix: 1795575600,
            apps: [
              { id: "jellyfin", name: "movies", claimed: true, stopped: false, size_bytes: 120 * 1_048_576 },
              { id: "vaultwarden", name: "vault", claimed: true, stopped: false, size_bytes: 3 * 1_048_576, older_than_installed: true },
              // `?empty`: Nextcloud is new here, so the dialog shows where its files go.
              ...(apps.some((x) => x.id === "nextcloud") ? [] : [{ id: "nextcloud", name: "cloud", claimed: true, stopped: false, size_bytes: 40 * 1_048_576 }]),
            ],
            libraries: { photos: 2.4 * GB },
            content: { nextcloud: 830 * 1_048_576 },
            konak_files: ["ca/root.crt", "ca/root.key", "state.json", "settings.json"],
            ca_fingerprint: "3F:9A:12:C4:7B:E0:55:A1:9D:2C:44:6E:B8:01:7F:93:AA:5D:0C:E2:71:48:B6:3E:9F:22:D0:6A:85:1B:C7:E4",
            ca_valid: true,
            // An app new to this PC gets a folder row in the restore dialog (`?empty`: none is installed).
            folders: apps.some((x) => x.id === "nextcloud") ? {} : { nextcloud: { NC_FILES: `${DATA}cloud` } },
            own: true,
          };
        case "cancel_restore": {
          if (!restoreRun) throw "restore_not_running";
          const { ids, timers } = restoreRun;
          restoreRun = null;
          timers.forEach(clearTimeout);
          // As the backend: the first app is restored by then, the others are as they were.
          const [first, ...rest] = ids;
          const failed = rest.map((id) => ({ id, error: "restore_cancelled", detail: null, log: null }));
          setTimeout(() => emit("restore-progress", { state: "cancelled", step: "restore_app", app: null, done_bytes: null, total_bytes: null, error: "restore_cancelled", summary: { restored: [{ id: first, name: first, renamed_from: null }], failed, libraries: { photos: { written: 4000, identical: 12, kept_both: 0, replaced: 0, failed: 0, error: null, incomplete: 0, unfinished: true } }, content: { nextcloud: { written: 0, identical: 0, kept_both: 0, replaced: 0, failed: 0, error: null, incomplete: 0, unfinished: true } }, notes: [], files_missing: [] } }), 2000);
          return null;
        }
        case "restore_backup":
          console.info("[mock] restore", a.apps, "replace", a.replace, "folders", a.contentFolders);
          // ?restorerefuse: Vaultwarden has data a removal kept; refused unless Replace names it.
          if (new URLSearchParams(location.search).has("restorerefuse") && (a.apps as string[]).includes("vaultwarden") && !(a.replace as string[]).includes("vaultwarden")) {
            const failed = [{ id: "vaultwarden", error: "restore_app_data_left", detail: null, log: null }];
            setTimeout(() => emit("restore-progress", { state: "failed", step: "check", app: null, done_bytes: null, total_bytes: null, error: "restore_app_data_left", summary: { restored: [], failed, libraries: {}, content: {}, notes: [], files_missing: [] } }), 300);
            return null;
          }
          restoreRun = { ids: a.apps, timers: progress("restore-progress", (a.apps as string[]).map((id) => ["restore_app", id] as [string, string | null]), 3000) };
          return null;
        case "plugin:dialog|open":
          // The install wizard's picker title names the app ("... for Nextcloud" / "... için ...").
          if (a.options?.directory && / (for|için) /.test(a.options.title ?? "")) return "D:\\Files\\Cloud";
          return a.options?.directory ? "E:\\KonakBackups" : "D:\\Backups\\Konak\\konak-20261125-030000.konakbackup";
        case "restart_app":
          return op(a.id, "restart", () => null);
        case "claim_app":
          return op(a.id, "claim", () => ((apps = apps.map((x) => (x.id === a.id ? { ...x, claimed: true, first_login_user: null } : x))), null));
        case "first_login_password": {
          await wait(400);
          const app = apps.find((x) => x.id === a.id);
          if (!app) throw "not_installed";
          if (app.claimed) throw "first_login_claimed";
          if (!firstLogin[a.id]) throw "first_login_none";
          if (q.has("firstloginfail")) throw "first_login_unreadable";
          return "4f9c2a7e1b3d5f6a8c0e2b4d6f8a1c3e5b7d9f0a2c4e6b8d0f1a3c5e7b9d2f4a";
        }
        case "copy_first_login_password": {
          await wait(300);
          const app = apps.find((x) => x.id === a.id);
          if (!app) throw "not_installed";
          if (app.claimed) throw "first_login_claimed";
          if (!firstLogin[a.id]) throw "first_login_none";
          if (q.has("clipboardbusy")) throw "clipboard_busy";
          console.info("[mock] copied the first-login password of", a.id);
          return null;
        }
        case "kept_apps":
          if (q.has("keptlistfail")) throw "kept_apps failed";
          return [
            ...(keptData && !apps.some((x) => x.id === "nextcloud") ? [{ id: "nextcloud", folders: [KEPT], default_folders: [] }] : []),
            ...(keptDefault && !apps.some((x) => x.id === "nextcloud") ? [{ id: "nextcloud", folders: [`${DATA}cloud`], default_folders: [`${DATA}cloud`] }] : []),
            ...(keptVault && !apps.some((x) => x.id === "vaultwarden") ? [{ id: "vaultwarden", folders: [], default_folders: [] }] : []),
          ];
        case "forget_kept_app":
          return op(a.id, "forget_kept", () => {
            if (q.has("forgetfail")) return "forget_pending";
            if (a.id === "vaultwarden") keptVault = false;
            else keptData = keptDefault = false;
            return null;
          });
        case "remove_app":
          return op(a.id, "remove", () => ((apps = apps.filter((x) => x.id !== a.id)), null));
        case "rename_app":
          return op(a.id, "rename", () => {
            if (a.name === "taken") return "name_taken_on_lan";
            apps = apps.map((x) => (x.id === a.id ? info(x.id, a.name, x.status, x.claimed) : x));
            return null;
          });
        case "plugin:opener|reveal_item_in_dir":
          console.info("[mock] reveal", a.paths);
          return null;
        case "plugin:opener|open_url":
          console.info("[mock] open", a.url);
          return null;
        default:
          console.warn("[mock] unhandled command", cmd, a);
          return null;
      }
    },
    { shouldMockEvents: true },
  );
}
