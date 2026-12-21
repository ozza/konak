import { beforeEach, describe, expect, it } from "vitest";
import { has, setLanguage } from "#lib/i18n.ts";
import type { AppInfo, HostInfo, Manifest, Settings } from "../api";
import { backupContent, backupCoverage, backupMode, folderProblemKey, folderStateKey, memoryFits, memoryStatus, pages } from "./pages";

const GiB = 1024 ** 3;
const entry = (storage: Manifest["storage"], min_ram_mb = 2048): Manifest => ({
  id: "app",
  default_name: "app",
  https: false,
  min_ram_mb,
  claim_at_install: false,
  storage,
});
const backup = (b: Partial<Settings["backup"]> & { apps?: string[]; content?: string[] }): Settings["backup"] =>
  ({
    location: "D:\Backups",
    password_set: true,
    ...b,
    include: { apps: b.apps ?? [], content: b.content ?? [], libraries: [] },
  }) as unknown as Settings["backup"];

beforeEach(() => setLanguage("en"));

describe("pages", () => {
  it("without storage: intro, address, summary (no backup page)", () => {
    expect(pages(entry([])).map((p) => p.id)).toEqual(["intro", "address", "summary"]);
  });

  it("a page per content folder and library, and a backup page only with content", () => {
    const e = entry([
      { var: "DATA", role: "content" },
      { var: "PHOTOS", role: "library", library: "photos", access: "rw" },
    ]);
    expect(pages(e).map((p) => p.id)).toEqual(["intro", "folder:DATA", "library:PHOTOS", "address", "backup", "summary"]);
    expect(pages(entry([{ var: "MEDIA", role: "library", library: "media", access: "ro" }])).map((p) => p.kind)).not.toContain("backup");
  });
});

describe("memoryFits", () => {
  const e = entry([], 4096);
  it("refuses only when the PC itself is short", () => {
    expect(memoryFits(e, 2 * GiB, 8 * GiB)).toBe("low");
    expect(memoryFits(e, 16 * GiB, 2 * GiB)).toBe("wsl_short");
    expect(memoryFits(e, 16 * GiB, 8 * GiB)).toBe("fits");
  });
  it("is unknown while WSL's share is not reported, unless the PC is already short", () => {
    expect(memoryFits(e, 16 * GiB, null)).toBeNull();
    expect(memoryFits(e, null, null)).toBeNull();
    expect(memoryFits(e, 1 * GiB, null)).toBe("low");
  });
});

describe("backupMode and backupCoverage", () => {
  const app = { id: "app" } as AppInfo;
  it("reads the settings", () => {
    expect(backupMode(null)).toBeNull();
    expect(backupMode(backup({ location: null }))).toBe("none");
    expect(backupMode(backup({ password_set: false }))).toBe("none");
    expect(backupMode(backup({}))).toBe("all");
    expect(backupMode(backup({ apps: ["other"] }))).toBe("some");
  });
  it("files count only when the app is in the backups too", () => {
    expect(backupCoverage(backup({ content: ["app"] }), app)).toEqual({ app: true, files: true });
    expect(backupCoverage(backup({ apps: ["other"], content: ["app"] }), app)).toEqual({ app: false, files: false });
    expect(backupCoverage(backup({ location: null, content: ["app"] }), app)).toEqual({ app: false, files: false });
  });
});

describe("backupContent (what Install sends as backup_content)", () => {
  const withBackupPage = pages(entry([{ var: "DATA", role: "content" }]));
  const withoutBackupPage = pages(entry([]));
  it("sends the box's state when the settings were read and the backup page exists", () => {
    expect(backupContent(backup({}), withBackupPage, true)).toBe(true);
    expect(backupContent(backup({}), withBackupPage, false)).toBe(false);
  });
  it("leaves the choice as it is (null) without settings or without a backup page", () => {
    expect(backupContent(null, withBackupPage, true)).toBeNull();
    expect(backupContent(backup({}), withoutBackupPage, false)).toBeNull();
  });
});

describe("memoryStatus (wizard page 1 and the catalog card)", () => {
  const e = entry([], 4096);
  const host = (pc: number | null, wsl: number | null) => ({ pc_memory_bytes: pc, memory: wsl === null ? null : { used_bytes: 0, total_bytes: wsl } }) as unknown as HostInfo;
  it("is checking only until host_info answers or fails", () => {
    expect(memoryStatus(e, null, false)).toBe("checking");
    expect(memoryStatus(e, null, true)).toBe("unread");
  });
  it("follows memoryFits once host_info answered", () => {
    expect(memoryStatus(e, host(2 * GiB, null), false)).toBe("low");
    expect(memoryStatus(e, host(16 * GiB, 2 * GiB), false)).toBe("wsl_short");
    expect(memoryStatus(e, host(16 * GiB, 8 * GiB), false)).toBe("fits");
    expect(memoryStatus(e, host(16 * GiB, null), false)).toBe("unknown");
  });
});

describe("folderStateKey (what the folder page says about a chosen folder)", () => {
  it("an existing folder the install makes private says so", () => {
    expect(folderStateKey({ exists: true, becomes_private: true })).toBe("panel.wizard.folder.exists_empty");
  });
  it("every other existing folder keeps the text that Konak uses it as it is", () => {
    // Holding files, or only empty subfolders, or on a network drive or FAT disk: the field is false.
    expect(folderStateKey({ exists: true, becomes_private: false })).toBe("panel.wizard.folder.exists");
  });
  it("a missing folder is made at install", () => {
    expect(folderStateKey({ exists: false, becomes_private: false })).toBe("panel.wizard.folder.made");
  });
  it("every text is in both languages", () => {
    for (const lang of ["en", "tr"] as const) {
      setLanguage(lang);
      for (const k of ["exists_empty", "exists", "made"]) expect(has(`panel.wizard.folder.${k}`)).toBe(true);
    }
  });
});

describe("folderProblemKey (the folder page's text for a check's problem)", () => {
  it("a chosen folder gets the error's own text", () => {
    expect(folderProblemKey("folder_conflict", false)).toBe("errors.folder_conflict");
    expect(folderProblemKey("folder_conflict_backup", false)).toBe("errors.folder_conflict_backup");
  });
  it("a kept folder, which cannot be changed, gets a text that does not ask for another folder", () => {
    expect(folderProblemKey("folder_conflict", true)).toBe("panel.wizard.folder.kept_conflict");
    expect(folderProblemKey("folder_conflict_backup", true)).toBe("panel.wizard.folder.kept_conflict_backup");
    // A kept folder that now holds Windows or app secrets points to Start afresh.
    expect(folderProblemKey("folder_sensitive", true)).toBe("panel.wizard.folder.kept_sensitive");
    expect(folderProblemKey("folder_sensitive", false)).toBe("errors.folder_sensitive");
    expect(folderProblemKey("folder_not_writable", true)).toBe("errors.folder_not_writable");
  });
});

describe("texts the folder page and memory lines pick by name", () => {
  it("exist for every memory status, on page 1 and on the catalog card", () => {
    for (const s of ["checking", "unread", "unknown", "ok", "wsl_short", "low"]) {
      expect(has(`panel.wizard.intro.memory_${s}`), s).toBe(true);
      expect(has(`panel.add.req_memory_${s}`), s).toBe(true);
    }
  });
  it("exist for a kept folder's clashes", () => {
    for (const p of ["folder_conflict", "folder_conflict_backup"]) expect(has(folderProblemKey(p, true)), p).toBe(true);
  });
});
