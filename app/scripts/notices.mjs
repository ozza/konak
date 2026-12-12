// Developer tool, not part of the app: writes src-tauri/resources/bin/THIRD-PARTY-NOTICES.txt (git-ignored), the licence
// notices of the third-party code the installer ships, which the installer bundles and Settings opens:
//  - the Rust crates linked into konak.exe and mdns-responder.exe (normal dependencies for Windows x64,
//    without build-only and proc-macro crates), from `cargo metadata` and each crate's licence files;
//  - the npm packages whose code can end up in the panel's bundle (the `dependencies`, Svelte and
//    SvelteKit, with what they depend on), from package-lock.json and node_modules;
//  - Caddy's LICENSE, which scripts/prepare-bins.ps1 copies from the official release zip.
// Run by prepare-bins.ps1 and by release.ps1 before every release build:
//   node scripts/notices.mjs
import { execFileSync } from "node:child_process";
import { existsSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const app = join(dirname(fileURLToPath(import.meta.url)), "..");
const LICENSE_FILE = /^(licen[cs]e|copying|notice|unlicense)([-._].*)?$/i;

const licenceFiles = (dir) =>
  existsSync(dir)
    ? readdirSync(dir, { withFileTypes: true })
        .filter((e) => e.isFile() && LICENSE_FILE.test(e.name))
        .map((e) => e.name)
        .sort()
    : [];

const entries = new Map(); // "name version" -> { name, version, license, dir, files }

function rustCrates(manifest) {
  const meta = JSON.parse(
    execFileSync("cargo", ["metadata", "--format-version", "1", "--filter-platform", "x86_64-pc-windows-msvc", "--manifest-path", manifest], {
      maxBuffer: 1 << 28,
      encoding: "utf8",
    }),
  );
  const packages = new Map(meta.packages.map((p) => [p.id, p]));
  const nodes = new Map(meta.resolve.nodes.map((n) => [n.id, n]));
  const root = meta.resolve.root;
  const seen = new Set();
  const walk = (id) => {
    if (seen.has(id)) return;
    seen.add(id);
    const p = packages.get(id);
    if (p.targets.some((t) => t.kind.includes("proc-macro"))) return;
    if (id !== root) {
      entries.set(`${p.name} ${p.version}`, { name: p.name, version: p.version, license: p.license ?? "see the files below", dir: dirname(p.manifest_path), files: licenceFiles(dirname(p.manifest_path)) });
    }
    for (const d of nodes.get(id).deps) {
      if (d.dep_kinds.some((k) => k.kind === null)) walk(d.pkg);
    }
  };
  walk(root);
}

function npmPackages() {
  const lock = JSON.parse(readFileSync(join(app, "package-lock.json"), "utf8"));
  const pkgs = lock.packages;
  const own = pkgs[""];
  const resolve = (from, name) => {
    // Node's lookup: the nearest node_modules up from the requiring package.
    let base = from;
    for (;;) {
      const key = `${base ? `${base}/` : ""}node_modules/${name}`;
      if (pkgs[key]) return key;
      if (!base) return null;
      const i = base.lastIndexOf("/node_modules/");
      base = i < 0 ? "" : base.slice(0, i);
    }
  };
  const seen = new Set();
  const walk = (key) => {
    if (!key || seen.has(key)) return;
    seen.add(key);
    const p = pkgs[key];
    const name = key.slice(key.lastIndexOf("node_modules/") + "node_modules/".length);
    const dir = join(app, key);
    entries.set(`${name} ${p.version}`, { name, version: p.version, license: p.license ?? "see the files below", dir, files: licenceFiles(dir) });
    for (const dep of Object.keys({ ...p.dependencies, ...p.optionalDependencies })) walk(resolve(key, dep));
  };
  for (const name of [...Object.keys(own.dependencies ?? {}), "svelte", "@sveltejs/kit"]) walk(resolve("", name));
}

rustCrates(join(app, "src-tauri", "Cargo.toml"));
rustCrates(join(app, "mdns-responder", "Cargo.toml"));
npmPackages();

const caddyLicense = join(app, "src-tauri", "resources", "bin", "caddy-LICENSE");
if (!existsSync(caddyLicense)) throw new Error(`${caddyLicense} is missing: run scripts/prepare-bins.ps1 first`);

const rule = "=".repeat(78);
const out = [
  "Konak is free software under the GNU General Public License, version 3 or later (LICENSE.txt).",
  "Source: https://github.com/ozza/konak",
  "",
  "Konak includes the third-party software below, each under its own licence.",
  "",
  rule,
  "Caddy 2.11.9 (caddy.exe, the official release build)",
  "https://github.com/caddyserver/caddy",
  "License: Apache-2.0",
  rule,
  "",
  readFileSync(caddyLicense, "utf8").trim(),
  "",
];
// A package that ships no licence file gets the standard text of its licence at the end, taken from a
// package above that ships it (Apache-2.0: Caddy's).
const STANDARD = { MIT: ["serde", "LICENSE-MIT"], "MPL-2.0": ["cssparser", "LICENSE"], "BSD-3-Clause": ["alloc-no-stdlib", "LICENSE"] };
const needed = new Set();
let missing = 0;
for (const e of [...entries.values()].sort((a, b) => a.name.localeCompare(b.name) || a.version.localeCompare(b.version))) {
  out.push(rule, `${e.name} ${e.version}`, `License: ${e.license}`, rule, "");
  if (e.files.length === 0) {
    missing++;
    out.push(`(No licence file in this package; it is published under ${e.license}, whose text is at the end of this file.)`, "");
    for (const id of e.license.split(/\s+OR\s+|\s+AND\s+|\/|[()]/).map((x) => x.trim()).filter(Boolean)) needed.add(id);
  }
  for (const f of e.files) out.push(`--- ${f} ---`, readFileSync(join(e.dir, f), "utf8").replace(/\r\n/g, "\n").trim(), "");
}
if (needed.size) out.push(rule, "Licence texts for the packages above that ship none", rule, "");
for (const id of [...needed].sort()) {
  let text;
  if (id === "Apache-2.0") text = readFileSync(caddyLicense, "utf8");
  else {
    const [pkg, file] = STANDARD[id] ?? [];
    const from = [...entries.values()].find((e) => e.name === pkg && e.files.includes(file));
    if (!from) throw new Error(`no standard text for ${id}: add a source to STANDARD`);
    text = readFileSync(join(from.dir, file), "utf8");
  }
  out.push(`--- ${id} ---`, text.replace(/\r\n/g, "\n").trim(), "");
}
const target = join(app, "src-tauri", "resources", "bin", "THIRD-PARTY-NOTICES.txt");
writeFileSync(target, out.join("\n").replace(/\n/g, "\r\n"));
console.log(`${target}: ${entries.size} packages and Caddy; ${missing} without a licence file`);
