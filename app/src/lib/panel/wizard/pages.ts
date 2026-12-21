// The install wizard's pages, derived from a catalog entry, and its texts with per-app overrides.
import { has, t } from "#lib/i18n.ts";
import type { AppInfo, HostInfo, Manifest, Settings, Storage } from "../api";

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
    ...librariesOf(entry).map((s): Page => ({ id: `library:${s.var}`, kind: "library", storage: s })),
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

/** The memory check of page 1, the rule of `apps::memory_fit`: "low" (refused) only when the PC
 *  itself has less than the app needs; "wsl_short" (a warning) when only WSL's share of it is short;
 *  null while Konak's environment does not report its share. */
export function memoryFits(entry: Manifest, pcBytes: number | null, wslBytes: number | null): "fits" | "wsl_short" | "low" | null {
  const need = entry.min_ram_mb * 1_048_576;
  if (pcBytes !== null && pcBytes < need) return "low";
  if (wslBytes === null) return null;
  return wslBytes < need ? "wsl_short" : "fits";
}

/** What the folder page says about a chosen folder: made at install, existing and made private at install
 *  (`becomes_private`, the install's own test), or existing and used as it is. */
export function folderStateKey(result: { exists: boolean; becomes_private: boolean }): string {
  return !result.exists ? "panel.wizard.folder.made" : result.becomes_private ? "panel.wizard.folder.exists_empty" : "panel.wizard.folder.exists";
}

/** The folder page's text for a check's problem. A kept folder cannot be changed, so a clash, or a folder
 *  that now holds secrets, gets a text that does not ask for another folder. */
export function folderProblemKey(problem: string, kept: boolean): string {
  return kept && (problem === "folder_conflict" || problem === "folder_conflict_backup" || problem === "folder_sensitive") ? `panel.wizard.folder.kept_${problem.slice("folder_".length)}` : `errors.${problem}`;
}

/** What page 1 and the catalog card say about memory: "checking" until `host_info` first answers,
 *  "unread" when it failed before that, "unknown" while Konak's environment does not report its share
 *  (and the PC itself is not short), else `memoryFits`. */
export function memoryStatus(entry: Manifest, host: HostInfo | null, hostFailed: boolean): "checking" | "unread" | "unknown" | "fits" | "wsl_short" | "low" {
  if (!host) return hostFailed ? "unread" : "checking";
  return memoryFits(entry, host.pc_memory_bytes ?? null, host.memory?.total_bytes ?? null) ?? "unknown";
}

/** What Konak's backups do today: not set up, every app, or only the apps the user picked; null while unknown. */
export function backupMode(settings: Settings["backup"] | null): "none" | "all" | "some" | null {
  return !settings ? null : !settings.location || !settings.password_set ? "none" : settings.include.apps.length === 0 ? "all" : "some";
}

/** Whether the app's files and its settings and databases are in the backups. */
export function backupCoverage(settings: Settings["backup"] | null, app: AppInfo): { app: boolean; files: boolean } | null {
  const mode = backupMode(settings);
  if (!settings || !mode) return null;
  if (mode === "none") return { app: false, files: false };
  const inApps = mode === "all" || settings.include.apps.includes(app.id);
  return { app: inApps, files: inApps && settings.include.content.includes(app.id) };
}

/** What Install sends as `backup_content`: the backup box's state, or null (the app's choice stays as it
 *  is) when the settings could not be read or the wizard has no backup page. */
export function backupContent(settings: Settings["backup"] | null, list: Page[], checked: boolean): boolean | null {
  return settings && list.some((p) => p.kind === "backup") ? checked : null;
}
