//! The app catalog, embedded in the binary: `catalog/<id>/app.json` (the manifest) and
//! `catalog/<id>/compose.yml` (the upstream compose file, images pinned by digest). Display text
//! lives in the locale files under `apps.<id>.*`, not here.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::OnceLock;

/// Every definition under `catalog/` as an `Entry`, written by `build.rs`. Adding an app: create
/// `catalog/<id>/` (and add it to `build.rs`'s `ORDER`). Changing one: move its files to
/// `catalog/<id>/old/<rev>/` first.
const ENTRIES: &[Entry] = include!(concat!(env!("OUT_DIR"), "/catalog_entries.rs"));

/// One embedded definition: app id, `None` for the current one or `Some(rev)` for `old/<rev>/`,
/// app.json, compose.yml.
pub type Entry<'a> = (&'a str, Option<u32>, &'a str, &'a str);

/// Host ports for apps come from this block, chosen like the fallback web ports
/// (`WebPorts::FALLBACKS`): below 32768, where Linux's default ephemeral range starts, so outside it
/// in NAT mode and outside the 44620-48715 range mirrored WSL reserves on Windows (the old 47100-47199
/// block lay inside it); below the Windows dynamic range (49152+); outside the dev PC's
/// `excludedportrange` entries (5357, 13508, blocks from 50000 up); away from the fallback web ports
/// and from ports other software commonly holds (3000, 8080, 8096, ...).
pub const PORT_RANGE: std::ops::RangeInclusive<u16> = 17100..=17199;

/// Windows folders an app may mount. Keys are what manifests write in `mounts`.
pub const MOUNT_KINDS: [&str; 2] = ["media", "photos"];

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub id: String,
    pub default_name: String,
    /// Bumped whenever this definition changes in a way an installed app must be able to tell.
    pub revision: u32,
    pub port: u16,
    #[serde(default)]
    pub https: bool,
    /// Claimed right after the install, skipping the setup on this PC (`http://localhost:<port>`):
    /// for apps whose first visitor gets no special rights and whose web app works only over HTTPS
    /// (Vaultwarden refuses to create an account over http, even on localhost).
    #[serde(default)]
    pub claim_at_install: bool,
    pub health_path: String,
    #[serde(default)]
    pub secrets: Vec<String>,
    /// Env var name -> Windows folder kind (one of `MOUNT_KINDS`).
    #[serde(default)]
    pub mounts: BTreeMap<String, String>,
    pub min_ram_mb: u32,
    /// Env var name -> value; `${KONAK_HOST}` (`name.local`), `${KONAK_HOSTPORT}` (with the web port
    /// when it is not the default), `${KONAK_URL}` and `${KONAK_PROXY_NET}` are filled in at install time.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Like `env`, but written only once the app is claimed (its admin account exists), e.g. to
    /// close open registration. Compose files read these with a `${NAME:-default}` fallback.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub claimed_env: BTreeMap<String, String>,
    /// Bash run in the app directory (with `.env` loaded) after a rename has recreated the containers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_rename: Option<String>,
    /// Comes from `compose.yml`, never from `app.json`; serialized so an install record can keep it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub compose: String,
    /// The lowest revision this definition can be reached from directly; `None` for revision 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<u32>,
    #[serde(default)]
    pub breaking: bool,
    #[serde(default)]
    pub security: bool,
    /// Image reference without digest -> authored version (`docker.io/library/postgres` -> `16.4`);
    /// required for revision > 1.
    #[serde(default)]
    pub images: BTreeMap<String, String>,
    /// Bash run in the app directory with `.env` exported; exit 0 means the data migration is done.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub migration_probe: Option<String>,
    #[serde(default = "default_health_timeout_s")]
    pub health_timeout_s: u32,
}

fn default_health_timeout_s() -> u32 {
    300
}

/// Images whose data an update may have to migrate: a definition above revision 1 that runs one
/// needs a `migration_probe`.
const DB_IMAGES: [&str; 4] = ["postgres", "mariadb", "mysql", "mongo"];

/// `.local` name rule, also used for app ids: a DNS label in lower case.
pub fn valid_label(s: &str) -> bool {
    let b = s.as_bytes();
    let edge = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    !b.is_empty() && b.len() <= 63 && edge(b[0]) && edge(b[b.len() - 1]) && b.iter().all(|&c| edge(c) || c == b'-')
}

fn valid_env_name(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && b[0].is_ascii_uppercase() && b.iter().all(|&c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
}

pub fn parse(id: &str, json: &str, compose: &str) -> Result<Manifest, String> {
    let mut m: Manifest = serde_json::from_str(json).map_err(|e| format!("{id}: {e}"))?;
    let err = |msg: &str| Err(format!("{id}: {msg}"));
    if !m.compose.is_empty() {
        return err("compose comes from compose.yml, not app.json");
    }
    m.compose = compose.to_string();
    if m.id != id {
        return err("id must match its folder");
    }
    validate(&m).map_err(|e| format!("{id}: {e}"))?;
    Ok(m)
}

/// Everything a definition must satisfy, whether it comes from the embedded catalog or from a
/// backup's record: ids and names that are safe in paths and scripts, ports, env names, images
/// pinned by digest, the app port on 127.0.0.1.
pub fn validate(m: &Manifest) -> Result<(), String> {
    let err = |msg: &str| Err(msg.to_string());
    if !valid_label(&m.id) {
        return err("id must be a DNS label");
    }
    if !valid_label(&m.default_name) || m.default_name == "konak" {
        return err("default_name must be a DNS label other than konak");
    }
    if !PORT_RANGE.contains(&m.port) {
        return err("port must be inside 17100-17199");
    }
    // It ends up in a curl URL inside the distro: no query strings, quotes or shell characters.
    let path_char = |c: char| c.is_ascii_alphanumeric() || "/._-".contains(c);
    if !m.health_path.starts_with('/') || !m.health_path.chars().all(path_char) {
        return err("health_path must be an absolute path of A-Z a-z 0-9 / . _ -");
    }
    // app-install.sh's deadline for the health check and the migration probe.
    if !(1..=86400).contains(&m.health_timeout_s) {
        return err("health_timeout_s must be 1-86400");
    }
    // KONAK_* names are set by Konak itself.
    let mut names: Vec<&String> = m.secrets.iter().chain(m.mounts.keys()).chain(m.env.keys()).chain(m.claimed_env.keys()).collect();
    if let Some(bad) = names.iter().find(|n| !valid_env_name(n) || n.starts_with("KONAK_")) {
        return err(&format!("bad env var name {bad}"));
    }
    let total = names.len();
    names.sort();
    names.dedup();
    if names.len() != total {
        // Duplicates across secrets/mounts/env/claimed_env would silently override each other in .env.
        return err("an env var name is used twice");
    }
    if let Some((_, kind)) = m.mounts.iter().find(|(_, k)| !MOUNT_KINDS.contains(&k.as_str())) {
        return err(&format!("unknown mount kind {kind}"));
    }
    if m.env.values().chain(m.claimed_env.values()).any(|v| v.contains('\n') || v.contains('\r')) {
        return err("env values must be single-line");
    }
    match (m.revision, m.from) {
        (1, Some(_)) => return err("from must be empty for revision 1"),
        (r, Some(f)) if f == 0 || f >= r => return err("from must be a revision below this one"),
        _ => {}
    }
    if m.revision > 1 && m.images.is_empty() {
        return err("images must list the image versions above revision 1");
    }
    // Every image's version is authored above revision 1, so the breaking-diff floor sees a major
    // bump of any of them (a database image's too, not only the app's).
    if m.revision > 1 {
        if let Some(repo) = compose_images(&m.compose).iter().map(|i| image_repository(i)).find(|r| !m.images.contains_key(*r)) {
            return err(&format!("images must list the version of {repo} above revision 1"));
        }
    }
    for line in m.compose.lines().map(str::trim) {
        if let Some(image) = line.strip_prefix("image:") {
            if !image.contains("@sha256:") {
                return err(&format!("image not pinned by digest: {}", image.trim()));
            }
            if m.revision > 1 && m.migration_probe.is_none() && DB_IMAGES.iter().any(|db| image.contains(db)) {
                return err(&format!("a database image above revision 1 needs a migration_probe: {}", image.trim()));
            }
        }
        if line.contains("${KONAK_PORT}") && !line.contains("127.0.0.1:${KONAK_PORT}") {
            return err("the app port must bind 127.0.0.1");
        }
    }
    Ok(())
}

/// Every definition of every app: the current ones in panel order, and the older ones kept so an
/// installed app can be told which revision it runs and how to get from there to the newest.
#[derive(Debug)]
pub struct Catalog {
    current: Vec<Manifest>,
    old: Vec<Manifest>,
}

impl Catalog {
    pub fn all(&self) -> &[Manifest] {
        &self.current
    }

    pub fn get(&self, id: &str) -> Option<&Manifest> {
        self.current.iter().find(|m| m.id == id)
    }

    /// Ascending revision; the last is the newest (`get`). Empty for an unknown app.
    pub fn definitions(&self, id: &str) -> Vec<&Manifest> {
        let mut out: Vec<&Manifest> = self.old.iter().filter(|m| m.id == id).collect();
        out.sort_by_key(|m| m.revision);
        out.extend(self.get(id));
        out
    }

    pub fn definition(&self, id: &str, revision: u32) -> Option<&Manifest> {
        self.definitions(id).into_iter().find(|m| m.revision == revision)
    }
}

/// Parses every definition (`parse`), and checks that each `old/<rev>/` holds that revision, below
/// its app's current one, and only once.
pub fn parse_entries(entries: &[Entry]) -> Result<Catalog, String> {
    let mut cat = Catalog { current: vec![], old: vec![] };
    for (id, rev, json, compose) in entries {
        let m = parse(id, json, compose)?;
        match rev {
            None => cat.current.push(m),
            Some(r) if *r != m.revision => return Err(format!("{id}: old/{r} holds revision {}", m.revision)),
            Some(_) => cat.old.push(m),
        }
    }
    for m in &cat.old {
        let current = cat.get(&m.id).ok_or_else(|| format!("{}: old definitions but no current definition", m.id))?;
        if m.revision >= current.revision {
            return Err(format!("{}: old/{} must be below the current revision {}", m.id, m.revision, current.revision));
        }
        if cat.old.iter().filter(|o| o.id == m.id && o.revision == m.revision).count() > 1 {
            return Err(format!("{}: revision {} defined twice", m.id, m.revision));
        }
    }
    Ok(cat)
}

/// Reads a catalog directory laid out like `catalog/` and parses it with `parse_entries`, the
/// function the embedded catalog goes through; for tests over catalogs other than the embedded one.
#[cfg(test)]
pub fn parse_dir(root: &std::path::Path) -> Result<Catalog, String> {
    let read = |p: std::path::PathBuf| std::fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()));
    let subdirs = |p: std::path::PathBuf| -> Vec<std::path::PathBuf> {
        std::fs::read_dir(p).map(|r| r.map(|e| e.unwrap().path()).filter(|p| p.is_dir()).collect()).unwrap_or_default()
    };
    let mut owned: Vec<(String, Option<u32>, String, String)> = vec![];
    for dir in subdirs(root.to_path_buf()) {
        let id = dir.file_name().unwrap().to_string_lossy().to_string();
        owned.push((id.clone(), None, read(dir.join("app.json"))?, read(dir.join("compose.yml"))?));
        for old in subdirs(dir.join("old")) {
            let rev = old.file_name().unwrap().to_string_lossy().parse().map_err(|_| format!("{}: not a revision", old.display()))?;
            owned.push((id.clone(), Some(rev), read(old.join("app.json"))?, read(old.join("compose.yml"))?));
        }
    }
    let entries: Vec<Entry> = owned.iter().map(|(id, rev, json, compose)| (id.as_str(), *rev, json.as_str(), compose.as_str())).collect();
    parse_entries(&entries)
}

fn embedded() -> &'static Catalog {
    static CATALOG: OnceLock<Catalog> = OnceLock::new();
    // Embedded files are validated by the unit tests, so a failure here is a build mistake.
    CATALOG.get_or_init(|| parse_entries(ENTRIES).expect("invalid catalog entry"))
}

/// The newest definition of every app, in panel order.
pub fn all() -> &'static [Manifest] {
    embedded().all()
}

/// The newest definition of an app.
pub fn get(id: &str) -> Option<&'static Manifest> {
    embedded().get(id)
}

/// Every definition of an app, ascending revision; the last is `get`'s.
pub fn definitions(id: &str) -> Vec<&'static Manifest> {
    embedded().definitions(id)
}

pub fn definition(id: &str, revision: u32) -> Option<&'static Manifest> {
    embedded().definition(id, revision)
}

impl Manifest {
    /// The named volumes compose.yml declares at its top level (`volumes:` / `  db:`).
    pub fn named_volumes(&self) -> Vec<String> {
        let mut out = vec![];
        let mut inside = false;
        for line in self.compose.lines() {
            let t = line.trim();
            if t.is_empty() || t.starts_with('#') {
                continue;
            }
            if !line.starts_with(' ') {
                inside = line.trim_end() == "volumes:";
            } else if inside && line.starts_with("  ") && !line.starts_with("   ") {
                if let Some((name, _)) = t.split_once(':') {
                    out.push(name.trim().to_string());
                }
            }
        }
        out
    }

    /// The app-folder entries its containers bind-mount (`./forgejo:/data`, `DB_DATA_LOCATION:
    /// ./postgres`): the first path component of every `./...` bind source in compose.yml and of
    /// every `./...` env value.
    pub fn bind_sources(&self) -> Vec<String> {
        let from_compose = self.compose.lines().filter_map(|l| {
            let l = l.trim();
            l.strip_prefix("- ./").or_else(|| l.strip_prefix("source: ./")).map(|r| r.split([':', '/']).next().unwrap_or_default())
        });
        let from_env = self.env.values().filter_map(|v| v.strip_prefix("./").map(|r| r.split('/').next().unwrap_or_default()));
        let mut out: Vec<String> = from_compose.chain(from_env).filter(|s| !s.is_empty()).map(String::from).collect();
        out.sort();
        out.dedup();
        out
    }
}

/// Whether two definitions are the same apart from `images`: records of format 1 carry none, and
/// revision-1 definitions authored them later, so a record installed from a definition is still
/// that definition. The images themselves are pinned in the compose, which is compared.
pub fn same_definition(a: &Manifest, b: &Manifest) -> bool {
    let bare = |m: &Manifest| Manifest { images: BTreeMap::new(), ..m.clone() };
    bare(a) == bare(b)
}

/// The sha256 (hex) of a definition's canonical JSON, compose included. The JSON is deterministic:
/// fields come in struct order and the maps are sorted. `catalog/revisions.lock` freezes it per
/// published definition.
pub fn definition_hash(m: &Manifest) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(serde_json::to_vec(m).expect("a manifest serializes")))
}

/// Full image references of a compose file, digest included (`image: "x/y:1@sha256:..." # note` ->
/// `x/y:1@sha256:...`): quotes and trailing comments stripped.
pub(crate) fn compose_image_refs(compose: &str) -> Vec<String> {
    compose
        .lines()
        .filter_map(|l| l.trim().strip_prefix("image:"))
        .map(|i| i.split(" #").next().unwrap_or_default().trim().trim_matches(|c| c == '"' || c == '\'').to_string())
        .collect()
}

/// Image references of a compose file without their digest, e.g. `docker.io/library/postgres:16.4`.
fn compose_images(compose: &str) -> Vec<String> {
    compose_image_refs(compose).into_iter().map(|i| i.split('@').next().unwrap_or_default().to_string()).collect()
}

/// An image reference without tag and digest: `ghcr.io/x/postgres:14-v0` -> `ghcr.io/x/postgres`.
fn image_repository(image: &str) -> &str {
    let image = image.split('@').next().unwrap_or_default();
    match image.rsplit_once(':') {
        Some((repo, tag)) if !tag.contains('/') => repo,
        _ => image,
    }
}

fn is_db_image(repo: &str) -> bool {
    DB_IMAGES.iter().any(|db| repo.contains(db))
}

/// The entries of every `ports:` list in a compose file (`- 127.0.0.1:${KONAK_PORT}:80`, quotes
/// stripped). A line-based reading, like `Manifest::named_volumes`: it understands block lists and
/// one-line `[a, b]` lists, not anchors, merges or long-form port mappings.
fn published_ports(compose: &str) -> Vec<String> {
    let clean = |s: &str| s.trim().trim_matches(|c| c == '"' || c == '\'').to_string();
    let mut out = vec![];
    let mut block_indent: Option<usize> = None;
    for line in compose.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if let Some(parent) = block_indent {
            if indent >= parent && t.starts_with("- ") {
                out.push(clean(t[2..].split(" #").next().unwrap_or_default()));
                continue;
            }
            block_indent = None;
        }
        if let Some(rest) = t.strip_prefix("ports:") {
            let rest = rest.trim();
            if rest.is_empty() {
                block_indent = Some(indent);
            } else if let Some(list) = rest.strip_prefix('[').and_then(|r| r.split(']').next()) {
                out.extend(list.split(',').map(clean).filter(|p| !p.is_empty()));
            }
        }
    }
    out
}

/// Reasons an update from `from` to `to` must be declared `breaking`; empty means none found. A
/// floor, not a guarantee: it sees an image's authored major version changing, a database image
/// added, removed or switched to another repository, a new named volume, a new or changed published
/// port and a new secret. Compose is read line by line (see `published_ports`, `named_volumes`).
pub fn diff_requires_breaking(from: &Manifest, to: &Manifest) -> Vec<String> {
    let mut reasons = vec![];
    let major = |v: &str| v.split('.').next().unwrap_or(v).to_string();
    // Only repositories both definitions author a version for: with no version on the `from` side
    // (revision 1 authors none) the major cannot be compared, so nothing is claimed.
    for (repo, new) in &to.images {
        if let Some(old) = from.images.get(repo) {
            if major(old) != major(new) {
                reasons.push(format!("image {repo} moves from major version {old} to {new}"));
            }
        }
    }
    let db_repos = |m: &Manifest| -> Vec<String> {
        let mut r: Vec<String> = compose_images(&m.compose).iter().map(|i| image_repository(i).to_string()).filter(|r| is_db_image(r)).collect();
        r.sort();
        r.dedup();
        r
    };
    let (old_db, new_db) = (db_repos(from), db_repos(to));
    for repo in new_db.iter().filter(|r| !old_db.contains(r)) {
        reasons.push(format!("database image {repo} is added or replaces another repository"));
    }
    for repo in old_db.iter().filter(|r| !new_db.contains(r)) {
        reasons.push(format!("database image {repo} is removed or replaced"));
    }
    let old_vols = from.named_volumes();
    for v in to.named_volumes().iter().filter(|v| !old_vols.contains(v)) {
        reasons.push(format!("new named volume {v}"));
    }
    let old_ports = published_ports(&from.compose);
    for p in published_ports(&to.compose).iter().filter(|p| !old_ports.contains(p)) {
        reasons.push(format!("new or changed published port {p}"));
    }
    for s in to.secrets.iter().filter(|s| !from.secrets.contains(s)) {
        reasons.push(format!("new secret {s}"));
    }
    reasons
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = r#"{"id":"demo","default_name":"demo","port":17150,"revision":1,"health_path":"/","min_ram_mb":256,
        "secrets":["DB_PASSWORD"],"mounts":{"MEDIA_DIR":"media"},"env":{"URL":"${KONAK_URL}"}}"#;
    const COMPOSE: &str = "services:\n  a:\n    image: x/y@sha256:abc\n    ports:\n      - 127.0.0.1:${KONAK_PORT}:80\n";

    #[test]
    fn only_apps_without_a_first_visitor_admin_skip_the_local_setup() {
        let skipping: Vec<&str> = all().iter().filter(|m| m.claim_at_install).map(|m| m.id.as_str()).collect();
        // Nextcloud, Forgejo, Jellyfin and Immich give the first visitor the admin account.
        assert_eq!(skipping, ["vaultwarden"]);
    }

    #[test]
    fn every_app_has_a_revision() {
        for m in all() {
            assert!(m.revision >= 1, "{}", m.id);
        }
    }

    #[test]
    fn app_json_may_not_carry_compose() {
        let json = GOOD.replace(r#""min_ram_mb""#, r#""compose":"services: {}","min_ram_mb""#);
        let e = parse("demo", &json, COMPOSE).unwrap_err();
        assert!(e.contains("compose comes from compose.yml"), "{e}");
    }

    #[test]
    fn validate_is_what_parse_checks_after_reading() {
        let ok = parse("demo", GOOD, COMPOSE).unwrap();
        assert_eq!(validate(&ok), Ok(()));
        let bad = |f: &dyn Fn(&mut Manifest)| {
            let mut m = ok.clone();
            f(&mut m);
            validate(&m).unwrap_err()
        };
        assert!(bad(&|m| m.id = "../x".into()).contains("DNS label"));
        assert!(bad(&|m| m.default_name = "a/b".into()).contains("default_name"));
        assert!(bad(&|m| m.port = 80).contains("17100-17199"));
        assert!(bad(&|m| m.compose = m.compose.replace("@sha256:", "@x:")).contains("not pinned"));
        assert!(bad(&|m| m.env.insert("A".into(), "x
y".into()).map(|_| ()).unwrap_or(())).contains("single-line"));
        assert!(bad(&|m| m.compose.push_str("    ports: [\"${KONAK_PORT}:80\"]
")).contains("127.0.0.1"));
    }

    #[test]
    fn manifest_round_trips_with_compose() {
        for m in all() {
            let back: Manifest = serde_json::from_str(&serde_json::to_string(m).unwrap()).unwrap();
            assert_eq!(&back, m);
            assert_eq!(back.compose, get(&m.id).unwrap().compose);
            assert!(!back.compose.is_empty());
        }
    }

    #[test]
    fn parses_a_valid_manifest() {
        let m = parse("demo", GOOD, COMPOSE).unwrap();
        assert_eq!(m.port, 17150);
        assert!(!m.https);
        assert_eq!(m.mounts["MEDIA_DIR"], "media");
        assert!(m.claimed_env.is_empty());
        let closed = parse("demo", &GOOD.replace(r#""min_ram_mb""#, r#""claimed_env":{"CLOSED":"true"},"min_ram_mb""#), COMPOSE).unwrap();
        assert_eq!(closed.claimed_env["CLOSED"], "true");
    }

    #[test]
    fn the_app_port_block_avoids_reserved_and_taken_ranges() {
        let (lo, hi) = (*PORT_RANGE.start(), *PORT_RANGE.end());
        assert!(hi < 32768, "below Linux's default ephemeral range (NAT mode)");
        assert!(hi < 44620 || lo > 48715, "outside the range mirrored WSL reserves on Windows");
        for ports in crate::services::WebPorts::FALLBACKS {
            assert!(!PORT_RANGE.contains(&ports.http) && !PORT_RANGE.contains(&ports.https), "{ports:?}");
        }
        for m in all() {
            assert!(PORT_RANGE.contains(&m.port), "{}", m.id);
        }
    }

    #[test]
    fn rejects_bad_manifests() {
        let bad = |from: &str, to: &str| parse("demo", &GOOD.replace(from, to), COMPOSE).is_err();
        assert!(parse("other", GOOD, COMPOSE).is_err(), "id must match folder");
        assert!(bad("17150", "8096"), "port outside block");
        assert!(bad("17150", "47150"), "the old block, inside mirrored WSL's reserved range");
        assert!(bad(r#""default_name":"demo""#, r#""default_name":"konak""#));
        assert!(bad(r#""health_path":"/""#, r#""health_path":"health""#));
        for path in ["/a b", "/x?y=1", "/x&y", "/$(id)", "/a;b", "/a'b", "/a\\\"b", "/ü"] {
            assert!(bad(r#""health_path":"/""#, &format!(r#""health_path":"{path}""#)), "{path}");
        }
        assert!(!bad(r#""health_path":"/""#, r#""health_path":"/api/v1.0/health_check-x""#));
        assert!(bad("\"media\"", "\"desktop\""), "unknown mount kind");
        assert!(bad("DB_PASSWORD", "KONAK_HOST"), "reserved env name");
        assert!(bad("DB_PASSWORD", "MEDIA_DIR"), "duplicate env name");
        assert!(bad("\"min_ram_mb\"", "\"typo\":1,\"min_ram_mb\""), "unknown field");
        let claimed = |entry: &str| bad(r#""min_ram_mb""#, &format!(r#""claimed_env":{{{entry}}},"min_ram_mb""#));
        assert!(claimed(r#""URL":"x""#), "claimed_env name already in env");
        assert!(claimed(r#""lower_case":"x""#), "claimed_env name not upper case");
        assert!(claimed(r#""KONAK_X":"x""#), "claimed_env name reserved");
        assert!(claimed(r#""CLOSED":"a\nb""#), "claimed_env value multi-line");
        assert!(parse("demo", GOOD, "image: x/y:latest\n").is_err(), "unpinned image");
        assert!(parse("demo", GOOD, "image: x@sha256:a\nports:\n  - ${KONAK_PORT}:80\n").is_err(), "port on all interfaces");
    }

    #[test]
    fn catalog_is_valid() {
        let all = all();
        assert!(!all.is_empty());
        let mut ports: Vec<u16> = all.iter().map(|m| m.port).collect();
        ports.sort();
        ports.dedup();
        assert_eq!(ports.len(), all.len(), "ports must be unique");
        for m in all {
            assert!(m.compose.contains("@sha256:"), "{} has no pinned image", m.id);
            assert!(PORT_RANGE.contains(&m.port));
        }
    }

    #[test]
    fn named_volumes_of_the_catalog() {
        let vols = |id: &str| get(id).unwrap().named_volumes();
        assert_eq!(vols("nextcloud"), ["db", "nextcloud"]);
        assert_eq!(vols("immich"), ["model-cache"]);
        for id in ["forgejo", "jellyfin", "vaultwarden"] {
            assert!(vols(id).is_empty(), "{id}");
        }
    }

    #[test]
    fn bind_sources_of_the_catalog() {
        let binds = |id: &str| get(id).unwrap().bind_sources();
        assert_eq!(binds("forgejo"), ["forgejo"]);
        assert_eq!(binds("jellyfin"), ["cache", "config"]);
        assert_eq!(binds("vaultwarden"), ["vw-data"]);
        assert_eq!(binds("immich"), ["postgres"]);
        assert!(binds("nextcloud").is_empty());
    }

    fn testdata_catalog() -> Catalog {
        parse_dir(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/testdata/catalog")).unwrap()
    }

    fn locale(lang: &str) -> serde_json::Value {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../src/locales/{lang}.json"));
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    /// The release notes keys (`apps.<id>.notes.<rev>`) a locale lacks for definitions above
    /// revision 1. `validate` cannot read the locale files, so the tests enforce these keys.
    fn missing_notes_keys(defs: &[&Manifest], locale: &serde_json::Value) -> Vec<String> {
        defs.iter()
            .filter(|m| m.revision > 1)
            .filter(|m| !locale["apps"][&m.id]["notes"][m.revision.to_string()].as_str().is_some_and(|s| !s.trim().is_empty()))
            .map(|m| format!("apps.{}.notes.{}", m.id, m.revision))
            .collect()
    }

    #[test]
    fn definitions_are_ascending_and_newest_is_get() {
        let ids: Vec<&str> = all().iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["jellyfin", "immich", "nextcloud", "vaultwarden", "forgejo"], "the order the panel shows");
        for m in all() {
            let defs = definitions(&m.id);
            assert!(defs.windows(2).all(|w| w[0].revision < w[1].revision), "{}", m.id);
            assert_eq!(defs.last().copied(), get(&m.id), "{}", m.id);
            for d in &defs {
                assert_eq!(definition(&m.id, d.revision), Some(*d));
            }
        }
        assert!(definitions("nope").is_empty());
        assert_eq!(definition("jellyfin", 999), None);
    }

    #[test]
    fn old_definition_dir_loads() {
        let cat = testdata_catalog();
        let defs = cat.definitions("demo");
        assert_eq!(defs.iter().map(|m| m.revision).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(cat.get("demo"), Some(defs[1]));
        assert_eq!(cat.all().len(), 1, "an old definition is not a separate app");
        let (old, new) = (defs[0], defs[1]);
        assert!(old.compose.contains("demo:1.0") && new.compose.contains("demo:2.0"));
        assert_eq!((old.from, old.breaking, old.security, old.health_timeout_s), (None, false, false, 300));
        assert!(old.images.is_empty() && old.migration_probe.is_none());
        assert_eq!((new.from, new.breaking, new.security, new.health_timeout_s), (Some(1), true, false, 600));
        assert_eq!(new.images["docker.io/library/postgres"], "16.4");
        assert_eq!(new.migration_probe.as_deref(), Some("test -f ./migrated"));
        assert_eq!(cat.definition("demo", 1), Some(old));
        assert_eq!(cat.definition("demo", 3), None);
    }

    #[test]
    fn old_definitions_must_sit_in_their_revision_dir_below_the_current_one() {
        let cat = testdata_catalog();
        let (old, new) = (cat.definition("demo", 1).unwrap(), cat.get("demo").unwrap());
        let json = |m: &Manifest| {
            let mut v = serde_json::to_value(m).unwrap();
            v.as_object_mut().unwrap().remove("compose");
            v.to_string()
        };
        let (old_json, new_json) = (json(old), json(new));
        let ok = [("demo", None, new_json.as_str(), new.compose.as_str()), ("demo", Some(1), old_json.as_str(), old.compose.as_str())];
        assert!(parse_entries(&ok).is_ok());
        let e = parse_entries(&[ok[0], ("demo", Some(3), old_json.as_str(), old.compose.as_str())]).unwrap_err();
        assert!(e.contains("revision"), "{e}");
        let e = parse_entries(&[ok[0], ok[1], ok[1]]).unwrap_err();
        assert!(e.contains("twice"), "{e}");
        let e = parse_entries(&[ok[1]]).unwrap_err();
        assert!(e.contains("no current definition"), "{e}");
        let newer_old = new_json.replace("\"revision\":2", "\"revision\":3");
        let e = parse_entries(&[ok[0], ("demo", Some(3), &newer_old, new.compose.as_str())]).unwrap_err();
        assert!(e.contains("below"), "{e}");
    }

    #[test]
    fn validate_rejects_revision_gt1_without_images_or_notes_key() {
        let cat = testdata_catalog();
        let demo = cat.get("demo").unwrap().clone();
        assert_eq!(validate(&demo), Ok(()));
        let mut m = demo.clone();
        m.images.clear();
        assert!(validate(&m).unwrap_err().contains("images"));
        // One image without an authored version (the database's) is refused too.
        let mut m = demo.clone();
        m.images.remove("docker.io/library/postgres");
        let e = validate(&m).unwrap_err();
        assert!(e.contains("images") && e.contains("docker.io/library/postgres"), "{e}");
        assert_eq!(validate(cat.definition("demo", 1).unwrap()), Ok(()), "revision 1 needs no images");
        let mut m = demo.clone();
        m.from = Some(2);
        assert!(validate(&m).unwrap_err().contains("from"));
        let mut m = cat.definition("demo", 1).unwrap().clone();
        m.from = Some(1);
        assert!(validate(&m).unwrap_err().contains("from"));

        // Release notes keys live in the locale files, which validate cannot read.
        assert_eq!(missing_notes_keys(&[&demo], &locale("en")), ["apps.demo.notes.2"]);
        let with = serde_json::json!({"apps": {"demo": {"notes": {"2": "Notes."}}}});
        assert!(missing_notes_keys(&[&demo], &with).is_empty());
        let every: Vec<&Manifest> = all().iter().flat_map(|m| definitions(&m.id)).collect();
        for lang in ["en", "tr"] {
            assert_eq!(missing_notes_keys(&every, &locale(lang)), Vec::<String>::new(), "{lang}");
        }
    }

    #[test]
    fn validate_requires_migration_probe_for_db_images_above_revision_1() {
        let cat = testdata_catalog();
        let demo = cat.get("demo").unwrap();
        let mut m = demo.clone();
        m.migration_probe = None;
        assert!(validate(&m).unwrap_err().contains("migration_probe"));
        for db in ["postgres", "mariadb", "mysql", "mongo"] {
            let mut m = demo.clone();
            m.migration_probe = None;
            m.compose = format!("services:\n  db:\n    image: example.test/{db}:1@sha256:abc\n");
            m.images = [(format!("example.test/{db}"), "1".to_string())].into();
            assert!(validate(&m).unwrap_err().contains("migration_probe"), "{db}");
        }
        let mut m = demo.clone();
        m.migration_probe = None;
        m.compose = "services:\n  web:\n    image: example.test/demo:2.0@sha256:abc\n".into();
        assert_eq!(validate(&m), Ok(()), "no database image, no probe needed");
        assert_eq!(validate(cat.definition("demo", 1).unwrap()), Ok(()), "revision 1 needs no probe");
    }

    #[test]
    fn validate_bounds_the_health_timeout() {
        let demo = testdata_catalog().get("demo").unwrap().clone();
        for (t, ok) in [(0, false), (1, true), (86400, true), (86401, false)] {
            let mut m = demo.clone();
            m.health_timeout_s = t;
            assert_eq!(validate(&m).is_ok(), ok, "{t}: {:?}", validate(&m));
        }
    }

    const LOCK: &str = include_str!("../catalog/revisions.lock");

    /// `(id, revision, hash)` of every lock line; `#` lines and blank lines are comments.
    fn lock_lines() -> Vec<(String, u32, String)> {
        LOCK.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(|l| {
                let f: Vec<&str> = l.split_whitespace().collect();
                assert_eq!(f.len(), 3, "bad lock line: {l}");
                (f[0].to_string(), f[1].parse().unwrap(), f[2].to_string())
            })
            .collect()
    }

    fn every_definition() -> Vec<&'static Manifest> {
        all().iter().flat_map(|m| definitions(&m.id)).collect()
    }

    /// Prints the lock lines for the catalog; paste new ones into `catalog/revisions.lock`.
    #[test]
    #[ignore]
    fn print_lock_lines() {
        let mut lines: Vec<String> = every_definition().iter().map(|m| format!("{} {} {}", m.id, m.revision, definition_hash(m))).collect();
        lines.sort();
        println!("{}", lines.join("\n"));
    }

    /// Prints `id rev image@digest version` for every image of every definition; `scripts/release-check.ps1`
    /// reads this so the script and the catalog never drift. `version` is `-` when the definition does
    /// not author one for that image.
    #[test]
    #[ignore]
    fn print_catalog_images() {
        for m in every_definition() {
            for image in compose_image_refs(&m.compose) {
                let version = m.images.get(image_repository(&image)).map_or("-", String::as_str);
                println!("KONAK-IMAGE {} {} {} {}", m.id, m.revision, image, version);
            }
        }
    }

    #[test]
    fn published_definitions_match_the_lock() {
        let lock = lock_lines();
        for m in every_definition() {
            let line = lock.iter().find(|(id, rev, _)| *id == m.id && *rev == m.revision);
            if let Some((_, _, hash)) = line {
                assert_eq!(*hash, definition_hash(m), "{} revision {} changed after it was published: add a new revision instead", m.id, m.revision);
            }
        }
        for (id, rev, _) in &lock {
            assert!(definition(id, *rev).is_some(), "lock line for {id} {rev} has no definition: published definitions are never removed");
        }
        let mut sorted = lock.clone();
        sorted.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
        assert_eq!(lock, sorted, "lock lines are sorted by id, then revision");
    }

    #[test]
    fn new_definition_needs_a_lock_line() {
        let lock = lock_lines();
        for m in every_definition() {
            assert!(
                lock.iter().any(|(id, rev, _)| *id == m.id && *rev == m.revision),
                "{} {} has no line in catalog/revisions.lock (cargo test --lib print_lock_lines -- --ignored --nocapture)",
                m.id,
                m.revision
            );
        }
        let h = definition_hash(all().first().unwrap());
        assert_eq!(h.len(), 64);
        assert!(h.chars().all(|c| c.is_ascii_hexdigit()));
    }

    fn demo_pair() -> (Manifest, Manifest) {
        let cat = testdata_catalog();
        (cat.definition("demo", 1).unwrap().clone(), cat.get("demo").unwrap().clone())
    }

    fn with_images(m: &Manifest, images: &[(&str, &str)]) -> Manifest {
        let mut m = m.clone();
        m.images = images.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        m
    }

    #[test]
    fn diff_flags_major_image_bump() {
        let (_, base) = demo_pair();
        let from = with_images(&base, &[("example.test/demo", "2.0"), ("docker.io/library/postgres", "16.4")]);
        let minor = with_images(&base, &[("example.test/demo", "2.1"), ("docker.io/library/postgres", "16.9")]);
        assert!(diff_requires_breaking(&from, &minor).is_empty());
        let major = with_images(&base, &[("example.test/demo", "3.0"), ("docker.io/library/postgres", "16.4")]);
        let r = diff_requires_breaking(&from, &major);
        assert_eq!(r.len(), 1, "{r:?}");
        assert!(r[0].contains("example.test/demo") && r[0].contains("2.0") && r[0].contains("3.0"), "{r:?}");
    }

    #[test]
    fn diff_allows_minor_bump() {
        let (_, base) = demo_pair();
        let from = with_images(&base, &[("example.test/demo", "2.0.1")]);
        let to = with_images(&base, &[("example.test/demo", "2.3.0")]);
        assert_eq!(diff_requires_breaking(&from, &to), Vec::<String>::new());
        // Revision 1 has no authored versions: the compose files differ only in the web tag, nothing to flag.
        let (old, new) = demo_pair();
        assert_eq!(diff_requires_breaking(&old, &new), Vec::<String>::new());
    }

    #[test]
    fn diff_flags_db_image_change() {
        let (old, new) = demo_pair();
        let swap = |m: &Manifest, a: &str, b: &str| {
            let mut m = m.clone();
            m.compose = m.compose.replace(a, b);
            m
        };
        let other_repo = swap(&new, "docker.io/library/postgres:", "ghcr.io/immich-app/postgres:");
        let r = diff_requires_breaking(&old, &other_repo);
        assert_eq!(r.len(), 2, "one reason for the added repository, one for the removed one: {r:?}");
        assert!(r.iter().all(|x| x.contains("database")), "{r:?}");
        let removed = swap(&new, "docker.io/library/postgres:", "docker.io/library/nginx:");
        assert_eq!(diff_requires_breaking(&old, &removed).len(), 1);
        let mut added = old.clone();
        added.compose.push_str("  cache:\n    image: docker.io/library/mariadb:11@sha256:aa\n");
        let r = diff_requires_breaking(&old, &added);
        assert_eq!(r.len(), 1, "{r:?}");
        // A non-database image changing repository is not knowable and not flagged.
        let web = swap(&new, "example.test/demo:", "example.test/other:");
        assert!(diff_requires_breaking(&old, &web).is_empty());
    }

    #[test]
    fn diff_flags_new_volume_port_secret() {
        let (old, new) = demo_pair();
        let mut vol = new.clone();
        vol.compose.push_str("volumes:\n  data:\n");
        let r = diff_requires_breaking(&old, &vol);
        assert_eq!(r.len(), 1, "{r:?}");
        assert!(r[0].contains("volume") && r[0].contains("data"), "{r:?}");
        let mut again = vol.clone();
        again.revision += 1;
        assert!(diff_requires_breaking(&vol, &again).is_empty(), "an existing volume is not new");

        let mut port = new.clone();
        port.compose = port.compose.replace("80\n", "8080\n");
        let r = diff_requires_breaking(&old, &port);
        assert_eq!(r.len(), 1, "{r:?}");
        assert!(r[0].contains("port"), "{r:?}");
        // The dash may sit at the same indent as its key.
        let mut flat = new.clone();
        flat.compose = "services:
  web:
    image: x/y:1@sha256:aa
    ports:
    - 127.0.0.1:${KONAK_PORT}:80
".into();
        assert_eq!(published_ports(&flat.compose), ["127.0.0.1:${KONAK_PORT}:80"]);
        let mut flat2 = flat.clone();
        flat2.compose = flat2.compose.replace(":80
", ":80
    - 9000:9000
");
        let r = diff_requires_breaking(&flat, &flat2);
        assert_eq!(r.len(), 1, "{r:?}");
        let mut port2 = new.clone();
        port2.compose = port2.compose.replace("      - 127.0.0.1:${KONAK_PORT}:80\n", "      - 127.0.0.1:${KONAK_PORT}:80\n      - 127.0.0.1:9000:9000\n");
        assert_eq!(diff_requires_breaking(&old, &port2).len(), 1);

        let mut secret = new.clone();
        secret.secrets.push("API_KEY".into());
        let r = diff_requires_breaking(&old, &secret);
        assert_eq!(r.len(), 1, "{r:?}");
        assert!(r[0].contains("API_KEY"), "{r:?}");
    }

    #[test]
    fn authored_breaking_not_weaker_than_diff() {
        // The test catalog's demo 1 -> 2 changes nothing the floor knows, and is declared breaking anyway.
        let (old, new) = demo_pair();
        assert!(new.breaking && diff_requires_breaking(&old, &new).is_empty());
        for m in all() {
            let defs = definitions(&m.id);
            for to in defs.iter().filter(|d| d.revision > 1) {
                for from in defs.iter().filter(|s| s.revision >= to.from.unwrap_or(1) && s.revision < to.revision) {
                    // A repository both sides run needs a version on the `from` side too, or its
                    // major bump would be invisible to the floor.
                    let from_repos: Vec<String> = compose_images(&from.compose).iter().map(|i| image_repository(i).to_string()).collect();
                    for repo in to.images.keys().filter(|r| from_repos.contains(*r)) {
                        assert!(from.images.contains_key(repo), "{} {} authors no version of {repo}, which {} also runs: author one", m.id, from.revision, to.revision);
                    }
                    let reasons = diff_requires_breaking(from, to);
                    assert!(
                        reasons.is_empty() || to.breaking,
                        "{} {} -> {} must be breaking: {reasons:?}",
                        m.id,
                        from.revision,
                        to.revision
                    );
                }
            }
        }
    }

    #[test]
    fn labels() {
        for ok in ["a", "jellyfin", "my-app2", &"a".repeat(63)] {
            assert!(valid_label(ok), "{ok}");
        }
        for bad in ["", "-a", "a-", "A", "a_b", "a.b", &"a".repeat(64), "ü"] {
            assert!(!valid_label(bad), "{bad}");
        }
    }
}
