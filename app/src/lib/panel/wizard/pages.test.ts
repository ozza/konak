import { beforeEach, describe, expect, it } from "vitest";
import { setLanguage } from "$lib/i18n";
import type { AppInfo, Manifest, Settings } from "../api";
import { backupContent, backupCoverage, backupMode, memoryFits, pages } from "./pages";

const GiB = 1024 ** 3;
const entry = (storage: Manifest["storage"], min_ram_mb = 2048): Manifest => ({
  id: "app",
  default_name: "app",
  port: 17100,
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
