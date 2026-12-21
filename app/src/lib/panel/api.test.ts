import { beforeEach, describe, expect, it, vi } from "vitest";
import { setLanguage, t } from "#lib/i18n.ts";
import tr from "../../locales/tr.json";
import { appMeta, appTexts } from "#lib/catalog.ts";
import { withStorage, folderStorage, recordStorage, newestOnly, oneAtATime, appName, appDescription, releaseNotes, tileColor, appsAfterToggle, contentApps, dataOnlyInKonak, restoreFolderChoices, sharedFolderOwner, contentLeftOut, failureOp, errorText, backupLines, folderUsers, folderWriters, ipAccess, firstLoginUser, onRequest, setupText, claimLines, asBefore, certutilHash, pendingInstalls, undoDeadline, matchesQuery, networkKey, formatBytes, within, settingsWithin, mergeBusy, busyClock, offlineCause, libraryWarning, UNDO_DAYS, type AppInfo, type Manifest, type PendingApp, type Settings, type UpdateRun } from "./api";

beforeEach(() => setLanguage("en"));

describe("errorText", () => {
  it("a known code is its text, with no details", () => {
    expect(errorText("folder_conflict")).toEqual({ message: t("errors.folder_conflict"), details: null });
  });
  it("a folder code puts the folder into the text", () => {
    const r = errorText("storage_folder_missing: C:\Users\me\Photos");
    expect(r.details).toBeNull();
    expect(r.message).toContain("C:\Users\me\Photos");
  });
  it("a refused secrets folder names the folder", () => {
    const folder = String.raw`C:\Users\me\.ssh`;
    const r = errorText(`install_folder_sensitive: ${folder}`);
    expect(r).toEqual({ message: t("errors.install_folder_sensitive", { folder }), details: null });
    expect(r.message).toContain(folder);
  });
  it("another known code keeps what follows it as details", () => {
    expect(errorText("storage_mounts_failed: mount: bad option\nline 2")).toEqual({
      message: t("errors.storage_mounts_failed"),
      details: "mount: bad option\nline 2",
    });
  });
  it("an update failure with a failed rewind hook gives both texts", () => {
    const r = errorText("folder_conflict; update_after_state_rewind_failed");
    expect(r.message).toBe(`${t("errors.folder_conflict")} ${t("errors.update_after_state_rewind_failed")}`);
    expect(r.details).toBeNull();
  });
  it("an unknown reason before the rewind note becomes the details", () => {
    const r = errorText("podman exploded; update_after_state_rewind_failed");
    expect(r).toEqual({ message: t("errors.update_after_state_rewind_failed"), details: "podman exploded" });
  });
  it("text that is not a code is only details", () => {
    expect(errorText("something broke")).toEqual({ message: null, details: "something broke" });
    expect(errorText("unknown_code: x")).toEqual({ message: null, details: "unknown_code: x" });
  });
  it("an approval refused for an unticked breaking step has its own text; a late one has none", () => {
    // McpConfirm shows the text when there is one, and its "too late" text otherwise.
    expect(errorText("breaking_not_ticked").message).toBe(t("errors.breaking_not_ticked"));
    expect(errorText("expired").message).toBeNull();
    expect(errorText("no_such_request").message).toBeNull();
  });
  it("uses the Turkish text when the panel is in Turkish", () => {
    setLanguage("tr");
    expect(errorText("folder_conflict").message).toBe(tr.errors.folder_conflict);
  });
});

describe("app texts and colours come from the catalog folders", () => {
  it("every app folder gives the name, description and tile colour", () => {
    const ids = Object.keys(appMeta);
    expect(ids.length).toBeGreaterThan(0);
    expect(Object.keys(appTexts.en).sort()).toEqual([...ids].sort());
    expect(Object.keys(appTexts.tr).sort()).toEqual([...ids].sort());
    for (const id of ids) {
      expect(appName(id)).toBe(appTexts.en[id].name);
      expect(appDescription(id)).toBe(appTexts.en[id].description);
      expect(tileColor(id)).toBe(appMeta[id].color);
    }
    setLanguage("tr");
    for (const id of ids) expect(appName(id)).toBe(appTexts.tr[id].name);
  });
  it("release notes are read from the app's locale file", () => {
    appTexts.en.notesdemo = { name: "Demo", notes: { "2": "Fixed." } };
    try {
      expect(releaseNotes("notesdemo", 2)).toBe("Fixed.");
      expect(releaseNotes("notesdemo", 3)).toBeNull();
    } finally {
      delete appTexts.en.notesdemo;
    }
  });
  it("an id without a folder gets its id as the name and the default colour", () => {
    expect(appName("nosuchapp")).toBe("nosuchapp");
    expect(appDescription("nosuchapp")).toBeNull();
    expect(tileColor("nosuchapp")).toBe("#475569");
  });
});

describe("folderWriters, folderUsers, contentApps", () => {
  const m = (id: string, storage: Manifest["storage"]): Manifest => ({ id, default_name: id, https: false, min_ram_mb: 0, claim_at_install: false, storage });
  const catalog = [
    m("writer", [{ var: "P", role: "library", library: "photos", access: "rw" }, { var: "D", role: "content" }]),
    m("reader", [{ var: "P", role: "library", library: "photos", access: "ro" }]),
    m("media", [{ var: "M", role: "library", library: "media", access: "rw" }]),
  ];
  it("folderWriters: only installed apps that write to that folder", () => {
    expect(folderWriters("photos", ["writer", "reader", "media"], catalog)).toEqual(["writer"]);
    expect(folderWriters("photos", ["reader"], catalog)).toEqual([]);
    expect(folderWriters("media", ["writer", "media"], catalog)).toEqual(["media"]);
  });
  it("folderUsers: readers too, in catalog order", () => {
    expect(folderUsers("photos", ["reader", "writer"], catalog)).toEqual(["writer", "reader"]);
  });
  it("contentApps: apps with a content folder of their own", () => {
    expect(contentApps(["writer", "reader"], catalog)).toEqual(["writer"]);
  });
});

describe("withStorage: what an app's own record says about its folders", () => {
  const m = (id: string, storage: Manifest["storage"]): Manifest => ({ id, default_name: id, https: false, min_ram_mb: 0, claim_at_install: false, storage });
  const catalog = [m("writer", [{ var: "P", role: "library", library: "photos", access: "rw" }]), m("other", [])];
  it("an app the catalog lacks counts by its own storage; an app's own storage wins over its catalog entry", () => {
    const own = [
      { id: "ghost", storage: [{ var: "D", role: "content" as const }, { var: "P", role: "library" as const, library: "photos", access: "rw" as const }] },
      { id: "writer", storage: [] },
    ];
    const known = withStorage(catalog, own);
    expect(folderUsers("photos", ["writer", "ghost"], known)).toEqual(["ghost"]);
    expect(folderWriters("photos", ["ghost"], known)).toEqual(["ghost"]);
    expect(contentApps(["ghost", "other"], known)).toEqual(["ghost"]);
    expect(folderUsers("photos", ["writer"], withStorage(catalog, []))).toEqual(["writer"]);
  });
  it("folderStorage reads an installed app's folders; recordStorage a backup's record", () => {
    expect(folderStorage([{ var: "D", role: "content", library: null, access: null, path: "C:\\x" }, { var: "P", role: "library", library: "photos", access: "ro", path: "C:\\p" }])).toEqual([
      { var: "D", role: "content" },
      { var: "P", role: "library", library: "photos", access: "ro" },
    ]);
    const record = { definition: { storage: { D: { role: "content", owner: 1, mode: "0750" }, S: { role: "state", path: "db" }, P: { role: "library", library: "media", access: "rw", owner: 1, mode: "0750" } } } };
    expect(recordStorage(record)).toEqual([
      { var: "D", role: "content" },
      { var: "P", role: "library", library: "media", access: "rw" },
    ]);
    expect(recordStorage(undefined)).toBeNull();
    expect(recordStorage({ definition: {} })).toBeNull();
  });
});

describe("appsAfterToggle (Settings > Backups, Only these apps)", () => {
  it("ticks and unticks an app", () => {
    expect(appsAfterToggle(["a"], "b", true)).toEqual(["a", "b"]);
    expect(appsAfterToggle(["a", "b"], "a", false)).toEqual(["b"]);
    expect(appsAfterToggle(["a"], "a", true)).toEqual(["a"]);
  });
  it("refuses to untick the last chosen app (an empty list means every app)", () => {
    expect(appsAfterToggle(["a"], "a", false)).toBeNull();
  });
});

describe("contentLeftOut (Settings > Backups)", () => {
  it("the apps in the backups whose own files are not ticked", () => {
    expect(contentLeftOut(["a", "b", "c"], ["b"])).toEqual(["a", "c"]);
    expect(contentLeftOut(["a"], ["a"])).toEqual([]);
  });
});

describe("failureOp", () => {
  it("a failed install of an app that was already installed is a failed repair", () => {
    expect(failureOp("install", true)).toBe("repair");
    expect(failureOp("install", false)).toBe("install");
    expect(failureOp("start", true)).toBe("start");
  });
});

describe("dataOnlyInKonak", () => {
  const app = (storage: Manifest["storage"]) => ({ id: "x", default_name: "x", https: false, min_ram_mb: 1, claim_at_install: false, storage }) as Manifest;
  it("an app without a content folder keeps everything the user made inside Konak", () => {
    expect(dataOnlyInKonak(app([]))).toBe(true);
    expect(dataOnlyInKonak(app([{ var: "M", role: "library", library: "media", access: "ro" }]))).toBe(true);
  });
  it("an app with a content folder keeps the user's files in Windows", () => {
    expect(dataOnlyInKonak(app([{ var: "F", role: "content" }]))).toBe(false);
  });
  it("an app the catalog does not know is told as the worst case", () => {
    expect(dataOnlyInKonak(undefined)).toBe(true);
  });
  it("a forget failure that is a settings problem has its own text and the reason in the details", () => {
    const r = errorText("forget_settings_failed: settings.json is unreadable");
    expect(r.message).toBe(t("errors.forget_settings_failed"));
    expect(r.details).toBe("settings.json is unreadable");
  });
});

describe("sharedFolderOwner (restore: two apps on one folder)", () => {
  const folders = { nextcloud: { NC_FILES: String.raw`D:\Files\Cloud` }, immich: { UPLOAD: String.raw`E:\Photos` } };
  it("names the other app whose folder is the same, inside or around this one", () => {
    expect(sharedFolderOwner(folders, "vaultwarden", "d:\\files\\cloud\\")).toBe("nextcloud");
    expect(sharedFolderOwner(folders, "vaultwarden", String.raw`D:\Files\Cloud\Vault`)).toBe("nextcloud");
    expect(sharedFolderOwner(folders, "vaultwarden", String.raw`D:\Files`)).toBe("nextcloud");
  });
  it("ignores the app's own folders and folders that only share a name start", () => {
    expect(sharedFolderOwner(folders, "nextcloud", String.raw`D:\Files\Cloud`)).toBeNull();
    expect(sharedFolderOwner(folders, "vaultwarden", String.raw`D:\Files\Cloud2`)).toBeNull();
  });
});

describe("restoreFolderChoices (restore: what is sent)", () => {
  const folders = { nextcloud: { NC_FILES: String.raw`D:\Cloud`, OLD: String.raw`C:\Old` }, immich: { UPLOAD: String.raw`E:\Up` } };
  it("sends the folders of the placed apps, without entries this Konak does not know", () => {
    expect(restoreFolderChoices(["nextcloud"], folders, ["nextcloud/OLD"])).toEqual({ nextcloud: { NC_FILES: String.raw`D:\Cloud` } });
  });
  it("leaves out an app whose only entry is unknown", () => {
    expect(restoreFolderChoices(["immich"], folders, ["immich/UPLOAD"])).toEqual({});
  });
});

describe("newestOnly", () => {
  it("a reply older than the last applied one is dropped", async () => {
    const answers: ((v: string) => void)[] = [];
    const applied: string[] = [];
    const refresh = newestOnly(
      () => new Promise<string>((r) => answers.push(r)),
      (v) => applied.push(v),
    );
    const older = refresh();
    const newer = refresh();
    answers[1]("new list");
    await newer;
    answers[0]("old list");
    await older;
    expect(applied).toEqual(["new list"]);
  });
  it("replies in order are all applied", async () => {
    const applied: number[] = [];
    let n = 0;
    const refresh = newestOnly(async () => ++n, (v) => applied.push(v));
    await refresh();
    await refresh();
    expect(applied).toEqual([1, 2]);
  });
});

describe("oneAtATime", () => {
  it("a poll that has not answered is not started again", async () => {
    let calls = 0;
    const poll = oneAtATime(() => {
      calls++;
      return new Promise<void>(() => {});
    });
    poll();
    poll();
    poll();
    expect(calls).toBe(1);
  });
  it("once the poll answered, or failed, the next one runs", async () => {
    let calls = 0;
    const poll = oneAtATime(async () => {
      calls++;
      if (calls === 1) throw new Error("no answer");
    });
    await poll().catch(() => {});
    await poll();
    expect(calls).toBe(2);
  });
  it("passes its arguments, so a first load and the polls after it share one guard", () => {
    const seen: boolean[] = [];
    const load = oneAtATime((quiet: boolean) => {
      seen.push(quiet);
      return new Promise<void>(() => {});
    });
    load(false);
    load(true);
    expect(seen).toEqual([false]);
  });
});

describe("backupLines", () => {
  const settings = { apps: ["alpha", "beta"], libraries: ["photos", "media"], content: ["alpha"], estimate_bytes: 3 * 1_048_576, from_settings: true };

  it("lists apps, shared folders and app files for the settings' choice", () => {
    const r = backupLines(settings);
    expect(r.items).toEqual([appName("alpha"), appName("beta"), "Photos folder", "Media folder", `Files of ${appName("alpha")}`]);
    expect(r.estimate).toBe("The chosen files add about 3 MB.");
    expect(r.source).toBe("These are the backup settings' choices.");
  });
  it("a per-run choice says it is for this backup only and lists only what it holds", () => {
    const r = backupLines({ apps: ["beta"], libraries: [], content: [], estimate_bytes: null, from_settings: false });
    expect(r.items).toEqual([appName("beta")]);
    expect(r.estimate).toBeNull();
    expect(r.source).toBe("Chosen for this backup only; the backup settings stay as they are.");
  });
  it("a per-run choice with one library and app files lists just those", () => {
    const r = backupLines({ apps: ["alpha", "beta"], libraries: ["media"], content: ["beta"], estimate_bytes: 2048, from_settings: false });
    expect(r.items).toEqual([appName("alpha"), appName("beta"), "Media folder", `Files of ${appName("beta")}`]);
    expect(r.estimate).toBe("The chosen files add about 2 KB.");
    expect(r.source).toBe("Chosen for this backup only; the backup settings stay as they are.");
  });
  it("says when the size of the chosen files could not be measured", () => {
    expect(backupLines({ ...settings, estimate_bytes: null }).estimate).toBe("The size of the chosen files could not be measured now.");
  });
  it("has the dialog's backup texts in English and Turkish", () => {
    expect(t("panel.mcp.effect.backup")).toBe("Konak copies what is listed below into one encrypted file in the backup folder. Each app stops briefly while it is backed up.");
    expect(t("panel.mcp.backup.always")).toContain("always in a backup");
    for (const k of ["files_of", "estimate", "estimate_unknown", "from_settings", "this_run", "always"]) expect((tr as any).panel.mcp.backup[k]).toBeTruthy();
    expect((tr as any).panel.mcp.effect.backup).toBeTruthy();
    expect((tr as any).errors.backup_changed).toBeTruthy();
  });
});

describe("ipAccess", () => {
  const app = (over: Partial<AppInfo>) =>
    ({ id: "x", name: "x", url: "http://x.local", local_url: "http://127.0.0.1:17101", https: false, lan_access: true, lan_url: null, port: 17101, installed_unix: 0, claimed: true, stopped: false, status: "running", containers: [], folders: [], blocked: null, rewind_pending: false, ...over }) as AppInfo;
  it("a live IP site is its address, as the backend gave it", () => {
    expect(ipAccess(app({ lan_url: "http://192.168.1.5:17201" }))).toEqual({ url: "http://192.168.1.5:17201" });
  });
  it("an HTTPS app says it needs its name", () => {
    expect(ipAccess(app({ https: true, lan_access: false }))).toEqual({ reason: "https" });
  });
  it("an app without lan_access says it works only with its name", () => {
    expect(ipAccess(app({ lan_access: false }))).toEqual({ reason: "name_only" });
  });
  it("an app that could have an address but has no live site shows nothing", () => {
    // Stopped, no LAN IP, or its site dropped by Caddy: the backend gives no lan_url.
    expect(ipAccess(app({}))).toBeNull();
    expect(ipAccess(app({ stopped: true }))).toBeNull();
  });
  it("an unclaimed app, or one without a known port, shows no line", () => {
    expect(ipAccess(app({ claimed: false, lan_access: false }))).toBeNull();
    expect(ipAccess(app({ url: null, https: true }))).toBeNull();
  });
  it("the texts exist in both languages", () => {
    expect(t("panel.detail.ip_hint")).toBe("If a phone cannot open the name, use this address:");
    expect(t("panel.detail.ip_https")).toBe("This app needs a secure connection, which works only with its name.");
    expect(t("panel.detail.ip_name_only")).toBe("This app works only with its name.");
    for (const k of ["ip_hint", "ip_https", "ip_name_only"]) expect((tr as any).panel.detail[k]).toBeTruthy();
  });
});

describe("first login", () => {
  const app = (over: Partial<AppInfo>) =>
    ({ id: "x", name: "x", url: "http://x.local", local_url: "http://127.0.0.1:17101", https: false, lan_access: false, lan_url: null, port: 17101, installed_unix: 0, claimed: false, stopped: false, status: "running", containers: [], folders: [], blocked: null, rewind_pending: false, first_login_user: null, ...over }) as AppInfo;
  it("an unclaimed app with a first login shows its user", () => {
    expect(firstLoginUser(app({ first_login_user: "admin" }))).toBe("admin");
  });
  it("a claimed app shows no first login, whatever the list says", () => {
    expect(firstLoginUser(app({ claimed: true, first_login_user: "admin" }))).toBeNull();
    expect(firstLoginUser(app({ claimed: true }))).toBeNull();
  });
  it("an app without a first login shows none", () => {
    expect(firstLoginUser(app({}))).toBeNull();
    expect(firstLoginUser(app({ first_login_user: undefined }))).toBeNull();
  });
  it("the password is fetched only when asked for, once, and forgotten on request", async () => {
    let calls = 0;
    const secret = onRequest(async () => `value-${++calls}`);
    expect(calls).toBe(0);
    expect(await secret.get()).toBe("value-1");
    expect(await secret.get()).toBe("value-1");
    expect(calls).toBe(1);
    secret.forget();
    expect(await secret.get()).toBe("value-2");
  });
  it("a failed fetch keeps nothing, so the next press asks again", async () => {
    let fail = true;
    const secret = onRequest(async () => {
      if (fail) throw "first_login_unreadable";
      return "v";
    });
    await expect(secret.get()).rejects.toBe("first_login_unreadable");
    fail = false;
    expect(await secret.get()).toBe("v");
  });
  it("the texts exist in both languages and say to change the password before making it available", () => {
    expect(t("panel.first_login.notice")).toContain(t("panel.claim.done"));
    setLanguage("tr");
    expect(t("panel.first_login.notice")).toContain(tr.panel.claim.done);
    for (const k of ["notice", "user", "password", "show", "hide", "copy", "copied", "hidden"]) expect((tr as any).panel.first_login[k]).toBeTruthy();
    for (const k of ["first_login_claimed", "first_login_none", "first_login_unreadable", "clipboard_busy", "clipboard_failed"]) expect((tr as any).errors[k]).toBeTruthy();
  });
});

describe("setup text", () => {
  const app = (over: Partial<AppInfo>) =>
    ({ id: "setupdemo", name: "x", url: "http://x.local", local_url: "http://127.0.0.1:17101", https: false, lan_access: false, lan_url: null, port: 17101, installed_unix: 0, claimed: false, stopped: false, status: "running", containers: [], folders: [], blocked: null, rewind_pending: false, first_login_user: null, ...over }) as AppInfo;
  const withSetup = (f: () => void) => {
    appTexts.en.setupdemo = { name: "Demo", setup: "Sign in with the default account, then change its password." };
    appTexts.tr.setupdemo = { name: "Demo", setup: "Varsayılan hesapla giriş yapın, sonra parolasını değiştirin." };
    try {
      f();
    } finally {
      delete appTexts.en.setupdemo;
      delete appTexts.tr.setupdemo;
    }
  };
  it("an unclaimed app with a setup text shows it, in the panel's language", () =>
    withSetup(() => {
      expect(setupText(app({}))).toBe("Sign in with the default account, then change its password.");
      setLanguage("tr");
      expect(setupText(app({}))).toBe("Varsayılan hesapla giriş yapın, sonra parolasını değiştirin.");
    }));
  it("it shows next to a first login too", () => withSetup(() => expect(setupText(app({ first_login_user: "admin" }))).toContain("default account")));
  it("a claimed app shows none", () => withSetup(() => expect(setupText(app({ claimed: true }))).toBeNull()));
  it("an app without a setup text shows none", () => expect(setupText(app({}))).toBeNull());
  describe("the banner's opening lines: the generic first-visit sentence only without either", () => {
    const generic = () => t("panel.claim.notice");
    it("setup only: the app's text instead", () => withSetup(() => expect(claimLines(app({}))).toEqual([setupText(app({}))])));
    it("first_login only: the first-login text instead", () => expect(claimLines(app({ first_login_user: "admin" }))).toEqual([t("panel.first_login.notice")]));
    it("both: the first-login text, then the app's text", () =>
      withSetup(() => expect(claimLines(app({ first_login_user: "admin" }))).toEqual([t("panel.first_login.notice"), setupText(app({}))])));
    it("neither: the generic sentence", () => expect(claimLines(app({}))).toEqual([generic()]));
    it("never the generic sentence once either exists", () =>
      withSetup(() => {
        for (const a of [app({}), app({ first_login_user: "admin" })]) expect(claimLines(a)).not.toContain(generic());
      }));
  });
});

describe("asBefore", () => {
  const run = (end: string): UpdateRun => ({ op: "update", rows: ["check"], at: end, state: "failed", end });
  it("says the app is as before only when a started update was put back", () => {
    expect(asBefore(run("render:3"))).toBe(true);
    expect(asBefore(run("rollback"))).toBe(false);
    expect(asBefore(run("restart_old"))).toBe(false);
  });
  it("says nothing for a refusal at the check, which can follow an earlier update that left the app offline", () => {
    expect(asBefore(run("check"))).toBe(false);
  });
});

describe("undoDeadline", () => {
  it("names the time as well as the day, since Undo ends at that second", () => {
    const at = Date.UTC(2026, 11, 12, 14, 5) / 1000 - UNDO_DAYS * 86400;
    const text = undoDeadline({ from: 1, to: 2, unix: at }, "en", "UTC");
    expect(text).toContain("Dec 12, 2026");
    expect(text).toMatch(/2:05\s?PM/);
  });
});

describe("errorText for an earlier restore that did not finish", () => {
  beforeEach(() => setLanguage("en"));
  it("names the app in the message, since the restore dialog shows no details", () => {
    const e = errorText("restore_aside_exists: memos: data an earlier restore set aside is still in the distro");
    expect(e.message).toContain(appName("memos"));
    expect(e.message).not.toContain("{app}");
  });
});

describe("certutilHash", () => {
  it("writes the fingerprint as certutil -dump shows it: lower case, no colons", () => {
    expect(certutilHash("AB:0C:FF")).toBe("ab0cff");
  });
});

describe("pendingInstalls", () => {
  it("lists the apps being installed that are not in the app list yet, so the sidebar shows them", () => {
    const apps = [{ id: "memos" }] as AppInfo[];
    expect(pendingInstalls(apps, { memos: "install", linkding: "install", vikunja: "restore" })).toEqual(["linkding"]);
    expect(pendingInstalls(null, { linkding: "install" })).toEqual([]);
  });
});

describe("matchesQuery", () => {
  it("dotted and dotless I match each other in Turkish and English", () => {
    for (const lang of ["tr", "en"] as const) {
      expect(matchesQuery("İzmir Fotoğrafları", "izmir", lang)).toBe(true);
      expect(matchesQuery("Immich", "imm", lang)).toBe(true);
      expect(matchesQuery("Immich", "İMM", lang)).toBe(true);
      expect(matchesQuery("IŞIK", "ışık", lang)).toBe(true);
    }
  });
  it("an empty or blank query matches everything; other text does not match", () => {
    expect(matchesQuery("Memos", "  ", "tr")).toBe(true);
    expect(matchesQuery("Memos", "jelly", "tr")).toBe(false);
  });
});

describe("networkKey", () => {
  it("a domain network has its own label", () => {
    expect(networkKey("Public")).toBe("panel.header.network_public");
    expect(networkKey("Private")).toBe("panel.header.network_private");
    expect(networkKey("DomainAuthenticated")).toBe("panel.header.network_domain");
    expect(networkKey("Unknown"), "no connection profile: no label").toBeNull();
  });
});

describe("formatBytes", () => {
  it("shows nothing as 0 KB and a few bytes as 1 KB", () => {
    expect(formatBytes(0)).toBe("0 KB");
    expect(formatBytes(10)).toBe("1 KB");
    expect(formatBytes(1536 * 1_048_576)).toBe("1.5 GB");
  });
});

describe("settingsWithin", () => {
  it("settings that do not answer in time give a text, not a page left loading", async () => {
    vi.useFakeTimers();
    try {
      const hung = settingsWithin(new Promise(() => {}), 5000);
      vi.advanceTimersByTime(5000);
      expect(await hung).toEqual({ error: t("panel.settings.not_answering") });
      const settings = { language: null } as unknown as Settings;
      expect(await settingsWithin(Promise.resolve(settings), 5000)).toEqual({ settings });
      expect(await settingsWithin(Promise.reject("settings_unreadable"), 5000)).toEqual({ error: errorText("settings_unreadable").message ?? errorText("settings_unreadable").details });
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("within", () => {
  it("gives the fallback when the promise takes too long, else its value", async () => {
    vi.useFakeTimers();
    try {
      const slow = within(new Promise<string>(() => {}), 3000, "fallback");
      vi.advanceTimersByTime(3000);
      expect(await slow).toBe("fallback");
      expect(await within(Promise.resolve("value"), 3000, "fallback")).toBe("value");
      expect(await within(Promise.reject(new Error("x")), 3000, "fallback")).toBe("fallback");
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("mergeBusy", () => {
  it("adds the apps Konak holds that the panel missed, and drops only those it added once they end", () => {
    const { next, ended } = mergeBusy({ a: "update", b: "busy", c: "recover" }, [["a", "busy"], ["c", "recover"], ["d", "recover"]]);
    expect(next).toEqual({ a: "update", c: "recover", d: "recover" });
    expect(ended).toEqual(["b"]);
  });
  it("keeps an operation the panel follows by its events, even when it is not held yet", () => {
    expect(mergeBusy({ a: "install" }, []).next).toEqual({ a: "install" });
  });});

describe("busyClock", () => {
  it("an answer asked for before an app's own event does not make it busy again", () => {
    const clock = busyClock();
    const merge = clock.ask();
    // The app's done event came (and cleared it) while the answer was on its way.
    clock.event("a");
    expect(merge({}, [["a", "busy"], ["b", "recover"]])).toEqual({ next: { b: "recover" }, ended: [] });
  });
  it("an answer asked for after the event counts", () => {
    const clock = busyClock();
    clock.event("a");
    expect(clock.ask()({}, [["a", "busy"]]).next).toEqual({ a: "busy" });
  });
  it("a stale answer still ends an app it no longer holds", () => {
    const clock = busyClock();
    const merge = clock.ask();
    clock.event("b");
    expect(merge({ a: "busy", b: "install" }, [])).toEqual({ next: { b: "install" }, ended: ["a"] });
  });
});

describe("offlineCause (item 47.4)", () => {
  const info = (offline_cause: PendingApp["offline_cause"]) => ({ offline: true, offline_cause }) as PendingApp;
  it("names why an app is offline after an unfinished update", () => {
    expect(offlineCause(info("update"), undefined, undefined)).toBe("update");
    expect(offlineCause(info(null), undefined, undefined)).toBe("no_snapshot");
    expect(offlineCause({ offline: false, offline_cause: null } as PendingApp, undefined, undefined)).toBeNull();
  });
  it("says nothing while an update runs or Konak holds the app: it may be offline on purpose", () => {
    expect(offlineCause(info("update"), { state: "running" } as UpdateRun, undefined)).toBeNull();
    expect(offlineCause(info("update"), undefined, "busy")).toBeNull();
    expect(offlineCause(info("stuck"), undefined, "recover")).toBeNull();
  });
});

describe("libraryWarning (item 42.9)", () => {
  it("warns when apps need a shared folder the restore leaves out, or the backup does not hold", () => {
    expect(libraryWarning(["a"], true, false)).toBe("needs");
    expect(libraryWarning(["a"], false, false)).toBe("absent");
    expect(libraryWarning(["a"], true, true)).toBeNull();
    expect(libraryWarning([], false, false)).toBeNull();
  });
});
