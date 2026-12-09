// Fails when en.json and tr.json do not have the same keys, or a backend code has no panel text. Run by `npm run check`.
import { readdirSync, readFileSync } from "node:fs";

const load = (lang) => JSON.parse(readFileSync(new URL(`../src/locales/${lang}.json`, import.meta.url), "utf8"));
const keys = (node, prefix = "") =>
  Object.entries(node).flatMap(([k, v]) => (typeof v === "object" && v !== null ? keys(v, `${prefix}${k}.`) : [`${prefix}${k}`]));

const [en, tr] = [new Set(keys(load("en"))), new Set(keys(load("tr")))];
const missing = (a, b) => [...a].filter((k) => !b.has(k));
const problems = [...missing(en, tr).map((k) => `missing in tr.json: ${k}`), ...missing(tr, en).map((k) => `missing in en.json: ${k}`)];
if (problems.length) {
  console.error(problems.join("\n"));
  process.exit(1);
}
console.log(`locales: ${en.size} keys, en and tr match`);

// App texts live in each catalog app's own locale files (`src-tauri/catalog/<id>/locales/`), never
// in the central ones; an app's en.json and tr.json have the same keys.
if (en.has("apps") || [...en, ...tr].some((k) => k.startsWith("apps."))) {
  console.error("src/locales carries apps: app texts belong in src-tauri/catalog/<id>/locales/");
  process.exit(1);
}
const catalogDir = new URL("../src-tauri/catalog/", import.meta.url);
const appIds = readdirSync(catalogDir, { withFileTypes: true }).filter((d) => d.isDirectory()).map((d) => d.name);
const appProblems = appIds.flatMap((id) => {
  const [appEn, appTr] = ["en", "tr"].map((l) => new Set(keys(JSON.parse(readFileSync(new URL(`${id}/locales/${l}.json`, catalogDir), "utf8")))));
  return [...missing(appEn, appTr).map((k) => `missing in catalog/${id}/locales/tr.json: ${k}`), ...missing(appTr, appEn).map((k) => `missing in catalog/${id}/locales/en.json: ${k}`)];
});
if (appProblems.length) {
  console.error(appProblems.join("\n"));
  process.exit(1);
}
console.log(`app locales: ${appIds.length} apps, en and tr match`);

// Every diagnose message code in the backend needs a panel text (panel.diag_msg.<code>).
const diag = readFileSync(new URL("../src-tauri/src/diag.rs", import.meta.url), "utf8");
const codes = [...new Set([...diag.matchAll(/\.msg\("([a-z0-9_.]+)"/g)].map((m) => m[1]))];
const missingCodes = codes.filter((c) => !en.has(`panel.diag_msg.${c}`));
if (missingCodes.length) {
  console.error(missingCodes.map((c) => `missing panel.diag_msg.${c} for diag.rs`).join("\n"));
  process.exit(1);
}
console.log(`diagnose: ${codes.length} message codes, all have panel texts`);

// Every error code the backend returns to the panel (`Err("<code>")`, or `Err(format!("<code>: …"))`)
// needs a text (errors.<code>); errorText would otherwise show the raw code. Tests are not scanned.
// Not panel errors: mcp.rs and pipe.rs answer AI agents (English, by design); `expired` and
// `no_such_request` are shown as panel.mcp.too_late; `no_reboot_pending` only answers a Restart
// button that is shown while a restart is pending, and the panel ignores it.
const NOT_PANEL_FILES = new Set(["mcp.rs", "pipe.rs"]);
const NOT_PANEL_CODES = new Set(["expired", "no_such_request", "no_reboot_pending"]);
const srcDir = new URL("../src-tauri/src/", import.meta.url);

// `src` without its `#[cfg(test)] mod ... { ... }` blocks; code before, between and after them stays.
// Braces are counted outside string, raw string and char literals and comments.
function withoutTestModules(src) {
  const head = /#\[cfg\(test\)\]\s*(?:pub(?:\([a-z]+\))?\s+)?mod\s+\w+\s*\{/g;
  let out = "";
  let from = 0;
  for (let m; (m = head.exec(src)); ) {
    out += src.slice(from, m.index);
    let i = m.index + m[0].length;
    let depth = 1;
    while (i < src.length && depth > 0) {
      const c = src[i];
      const raw = /^r(#*)"/.exec(src.slice(i, i + 20));
      if (raw && !/\w/.test(src[i - 1] ?? "")) {
        const end = src.indexOf(`"${raw[1]}`, i + raw[0].length);
        i = end < 0 ? src.length : end + 1 + raw[1].length;
      } else if (c === '"') {
        i++;
        while (i < src.length && src[i] !== '"') i += src[i] === "\\" ? 2 : 1;
        i++;
      } else if (c === "'" && /^'(\\.|[^\\'])'/.test(src.slice(i, i + 4))) {
        i += src[i + 1] === "\\" ? 4 : 3;
      } else if (src.startsWith("//", i)) {
        const end = src.indexOf("\n", i);
        i = end < 0 ? src.length : end;
      } else {
        if (c === "{") depth++;
        if (c === "}") depth--;
        i++;
      }
    }
    from = i;
    head.lastIndex = i;
  }
  return out + src.slice(from);
}

const codesIn = (src) => [...withoutTestModules(src).matchAll(/Err\((?:format!\()?"([a-z][a-z0-9_]*)(?::[^"]*)?"/g)].map((m) => m[1]);

// Self-test: a code after a test module is still found; one inside it (with braces in its strings,
// a char literal and a raw string) is not.
const planted = codesIn(
  'fn a() { Err("first_code") }\n#[cfg(test)]\nmod tests {\n  fn t() { let _ = ("{", \'}\', r#"}"#); Err("test_only_code") }\n}\nfn b() { Err(format!("planted_missing_code: {x}")) }\n',
);
if (planted.join() !== "first_code,planted_missing_code") {
  console.error(`check-locales self-test failed: found ${planted.join()}`);
  process.exit(1);
}

const errors = new Map();
for (const file of readdirSync(srcDir).filter((f) => f.endsWith(".rs") && !f.endsWith("_tests.rs") && !NOT_PANEL_FILES.has(f))) {
  for (const c of codesIn(readFileSync(new URL(file, srcDir), "utf8"))) if (!NOT_PANEL_CODES.has(c)) errors.set(c, file);
}
const missingErrors = [...errors].filter(([c]) => !en.has(`errors.${c}`) || !tr.has(`errors.${c}`));
if (missingErrors.length) {
  console.error(missingErrors.map(([c, f]) => `missing errors.${c} for ${f}`).join("\n"));
  process.exit(1);
}
console.log(`errors: ${errors.size} backend codes, all have panel texts`);
