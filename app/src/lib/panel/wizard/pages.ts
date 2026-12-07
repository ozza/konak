// The install wizard's pages, derived from a catalog entry, and its texts with per-app overrides.
import { has, t } from "$lib/i18n";
import type { AppInfo, Manifest, Settings, Storage } from "../api";

export type Page =
  | { id: "intro"; kind: "intro" }
  | { id: string; kind: "folder"; storage: Storage }
  | { id: string; kind: "library"; storage: Storage }
  | { id: "address"; kind: "address" }
  | { id: "backup"; kind: "backup" }
  | { id: "summary"; kind: "summary" };

export const contentOf = (entry: Manifest) => entry.storage.filter((s) => s.role === "content");
export const librariesOf = (entry: Manifest) => entry.storage.filter((s) => s.role === "library");

/** intro, one page per content folder, one per library, address, backup (only with content), summary. */
export function pages(entry: Manifest): Page[] {
  const content = contentOf(entry);
  return [
    { id: "intro", kind: "intro" },
    ...content.map((s): Page => ({ id: `folder:${s.var}`, kind: "folder", storage: s })),
    ...librariesOf(entry).map((s): Page => ({ id: `library:${s.library}`, kind: "library", storage: s })),
    { id: "address", kind: "address" },
    ...(content.length ? [{ id: "backup", kind: "backup" } as Page] : []),
    { id: "summary", kind: "summary" },
  ];
}

/** `apps.<id>.wizard.<own>` when the app has it, else the generic `panel.wizard.<generic>`. */
export function appText(id: string, own: string, generic: string, vars: Record<string, string | number> = {}): string {
  const key = `apps.${id}.wizard.${own}`;
  return has(key) ? t(key, vars) : t(`panel.wizard.${generic}`, vars);
}

/** The display name of a Konak library ("Photos", "Media"). */
export const libraryName = (library: string | undefined) => t(`panel.wizard.library.names.${library ?? ""}`);

/** The memory check of page 1: null while Konak's environment does not report its memory. */
export function memoryFits(entry: Manifest, totalBytes: number | null): boolean | null {
  return totalBytes === null ? null : totalBytes >= entry.min_ram_mb * 1_048_576;
}

/** What Konak's backups do today: not set up, every app, or only the apps the user picked; null while unknown. */
export function backupMode(settings: Settings["backup"] | null): "none" | "all" | "some" | null {
  return !settings ? null : !settings.location || !settings.password_set ? "none" : settings.include.apps.length === 0 ? "all" : "some";
}

/** One Windows folder an installed app uses, matched to its catalog entry. */
export type AppFolder = { storage: Storage; path: string };

/** `AppInfo.folders` (content folders sorted by variable, then libraries, a shared one once) matched to the
 *  catalog entry's storage, as `apps::windows_folders` orders them. */
export function appFolders(entry: Manifest, folders: string[]): AppFolder[] {
  const byVar = (a: Storage, b: Storage) => (a.var < b.var ? -1 : a.var > b.var ? 1 : 0);
  const content = contentOf(entry).sort(byVar);
  const seen = new Set<string>();
  const libraries = librariesOf(entry)
    .sort(byVar)
    .filter((s) => !seen.has(s.library ?? "") && !!seen.add(s.library ?? ""));
  return [...content, ...libraries].flatMap((storage, i) => (i < folders.length ? [{ storage, path: folders[i] }] : []));
}

/** Whether the app's files and its settings and databases are in the backups. */
export function backupCoverage(settings: Settings["backup"] | null, app: AppInfo): { app: boolean; files: boolean } | null {
  const mode = backupMode(settings);
  if (!settings || !mode) return null;
  if (mode === "none") return { app: false, files: false };
  const inApps = mode === "all" || settings.include.apps.includes(app.id);
  return { app: inApps, files: inApps && settings.include.content.includes(app.id) };
}
