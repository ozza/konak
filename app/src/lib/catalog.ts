// The one place the panel learns the catalog that is compiled in: each app folder's meta.json
// (category, tile colour, order) and its locale files (texts the panel reads as `apps.<id>.*`).
export type Dict = { [key: string]: string | Dict };
export type AppMeta = { category: string; color: string; order: number };

const metaFiles = import.meta.glob<AppMeta>("../../src-tauri/catalog/*/meta.json", { eager: true, import: "default" });
const localeFiles = import.meta.glob<Dict>("../../src-tauri/catalog/*/locales/*.json", { eager: true, import: "default" });

/** id -> meta.json */
export const appMeta: Record<string, AppMeta> = Object.fromEntries(
  Object.entries(metaFiles).map(([path, meta]) => [path.split("/").at(-2)!, meta]),
);

/** lang -> id -> that app's locale file */
export const appTexts: { en: Record<string, Dict>; tr: Record<string, Dict> } = { en: {}, tr: {} };
for (const [path, dict] of Object.entries(localeFiles)) {
  const [id, , file] = path.split("/").slice(-3);
  const lang = file.replace(/\.json$/, "");
  if (lang === "en" || lang === "tr") appTexts[lang][id] = dict;
}
