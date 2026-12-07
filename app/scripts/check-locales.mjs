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
const errors = new Map();
for (const file of readdirSync(srcDir).filter((f) => f.endsWith(".rs") && !f.endsWith("_tests.rs") && !NOT_PANEL_FILES.has(f))) {
  let src = readFileSync(new URL(file, srcDir), "utf8");
  const tests = src.search(/#\[cfg\(test\)\]\s*(pub(\(crate\))?\s+)?mod /);
  if (tests >= 0) src = src.slice(0, tests);
  for (const m of src.matchAll(/Err\((?:format!\()?"([a-z][a-z0-9_]*)(?::[^"]*)?"/g)) if (!NOT_PANEL_CODES.has(m[1])) errors.set(m[1], file);
}
const missingErrors = [...errors].filter(([c]) => !en.has(`errors.${c}`) || !tr.has(`errors.${c}`));
if (missingErrors.length) {
  console.error(missingErrors.map(([c, f]) => `missing errors.${c} for ${f}`).join("\n"));
  process.exit(1);
}
console.log(`errors: ${errors.size} backend codes, all have panel texts`);
