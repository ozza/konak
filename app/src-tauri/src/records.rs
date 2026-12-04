//! One frozen install record per installed app: the definition it was installed from, so later
//! catalog changes never silently change a running app. A record file is never overwritten by a
//! Konak that does not understand its format, and never replaced when it cannot be read.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::catalog::Manifest;
use crate::paths::Paths;
use crate::settings::write_atomic;

/// The record format this build writes. It also reads format 1 (`decode`), which lacks the update
/// fields of format 2.
pub const FORMAT: u32 = 2;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct InstallRecord {
    pub format: u32,
    /// The catalog revision the definition was taken from; `None` for records made without one.
    pub revision: Option<u32>,
    pub definition: Manifest,
}

/// A format-1 record: the definition with the field set it had before format 2, read as strictly.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InstallRecordV1 {
    #[allow(dead_code)]
    format: u32,
    revision: Option<u32>,
    definition: ManifestV1,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestV1 {
    id: String,
    default_name: String,
    revision: u32,
    port: u16,
    #[serde(default)]
    https: bool,
    #[serde(default)]
    claim_at_install: bool,
    health_path: String,
    #[serde(default)]
    secrets: Vec<String>,
    #[serde(default)]
    mounts: std::collections::BTreeMap<String, String>,
    min_ram_mb: u32,
    #[serde(default)]
    env: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    claimed_env: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    post_rename: Option<String>,
    #[serde(default)]
    compose: String,
}

impl From<InstallRecordV1> for InstallRecord {
    /// Same revision; the fields format 2 added take their defaults (what a revision-1 definition has).
    fn from(r: InstallRecordV1) -> Self {
        let d = r.definition;
        // Through serde so the format-2 defaults (`health_timeout_s`) are the ones `Manifest` declares.
        let mut definition: Manifest = serde_json::from_value(serde_json::json!({
            "id": d.id, "default_name": d.default_name, "revision": d.revision, "port": d.port, "health_path": d.health_path, "min_ram_mb": d.min_ram_mb,
        }))
        .expect("the required fields of a definition");
        definition.https = d.https;
        definition.claim_at_install = d.claim_at_install;
        definition.secrets = d.secrets;
        definition.mounts = d.mounts;
        definition.env = d.env;
        definition.claimed_env = d.claimed_env;
        definition.post_rename = d.post_rename;
        definition.compose = d.compose;
        InstallRecord { format: FORMAT, revision: r.revision, definition }
    }
}

/// A record of format 1 (converted to the current format, not written) or of the current format;
/// any other format, or a record that does not read as its format, is an error.
pub fn decode(value: serde_json::Value) -> Result<InstallRecord, String> {
    match value.get("format").and_then(|f| f.as_u64()) {
        Some(1) => serde_json::from_value::<InstallRecordV1>(value).map(InstallRecord::from).map_err(|e| e.to_string()),
        Some(f) if f == u64::from(FORMAT) => serde_json::from_value::<InstallRecord>(value).map_err(|e| e.to_string()),
        Some(f) => Err(format!("unknown format {f}")),
        None => Err("no format".into()),
    }
}

/// The part of a definition that routing and health checks need; read leniently so a newer
/// format's record still lets the app start, stop and be routed.
#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct Serve {
    pub port: u16,
    #[serde(default)]
    pub https: bool,
    pub health_path: String,
    #[serde(default)]
    pub secrets: Vec<String>,
}

impl From<&Manifest> for Serve {
    fn from(m: &Manifest) -> Self {
        Serve { port: m.port, https: m.https, health_path: m.health_path.clone(), secrets: m.secrets.clone() }
    }
}

// Short-lived return value of `load`; boxing the record would only add an allocation per load.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, PartialEq)]
pub enum Loaded {
    Known(InstallRecord),
    Newer { format: u32, serve: Serve },
    Missing,
}

/// The record file of an app, for readers that need the raw bytes; the same id check as every other path.
pub(crate) fn path(paths: &Paths, id: &str) -> Result<PathBuf, String> {
    file(paths, id)
}

fn file(paths: &Paths, id: &str) -> Result<PathBuf, String> {
    if !crate::catalog::valid_label(id) {
        return Err("record_unreadable".into());
    }
    Ok(paths.records_dir().join(format!("{id}.json")))
}

fn prev_file(path: &std::path::Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".prev");
    PathBuf::from(s)
}

pub fn from_catalog(m: &Manifest) -> InstallRecord {
    InstallRecord { format: FORMAT, revision: Some(m.revision), definition: m.clone() }
}

pub const COMPOSE_BEGIN: &str = "KONAK-COMPOSE-BEGIN";
pub const COMPOSE_END: &str = "KONAK-COMPOSE-END";

/// Script that prints an app's compose file base64-encoded between two marker lines, so stray
/// output (wsl.exe or shell warnings) around it cannot end up in a record.
pub const READ_COMPOSE_SH: &str = "echo KONAK-COMPOSE-BEGIN
base64 -w0 /var/lib/konak/apps/\"$1\"/compose.yml
echo
echo KONAK-COMPOSE-END
";

/// The compose text between the markers; an error when the markers, the base64 or the UTF-8 are bad.
pub fn decode_marked(text: &str) -> Result<String, String> {
    use base64::Engine;
    let mut lines = text.lines().map(str::trim);
    lines.find(|l| *l == COMPOSE_BEGIN).ok_or("compose start marker missing")?;
    let mut body = String::new();
    loop {
        match lines.next() {
            Some(l) if l == COMPOSE_END => break,
            Some(l) => body.push_str(l),
            None => return Err("compose end marker missing".into()),
        }
    }
    let bytes = base64::engine::general_purpose::STANDARD.decode(body).map_err(|e| format!("compose not base64: {e}"))?;
    String::from_utf8(bytes).map_err(|_| "compose not UTF-8".to_string())
}

/// Reads an installed app's compose file from Konak's distro (`READ_COMPOSE_SH`, `decode_marked`).
pub fn read_installed_compose(paths: &Paths, id: &str) -> Result<String, String> {
    let out = crate::shell::distro_script(&paths.distro, READ_COMPOSE_SH, &[id]);
    if out.ok {
        decode_marked(&out.text)
    } else {
        Err(crate::shell::tail(&out.text, 3))
    }
}

/// The record for an app installed before records existed. A compose file equal to the catalog's
/// (trailing whitespace aside) is that revision; anything else keeps the installed compose and has
/// no revision. `None` when the catalog no longer knows the app.
pub fn backfill(catalog: Option<&Manifest>, installed_compose: &str) -> Option<InstallRecord> {
    let m = catalog?;
    if m.compose.trim_end() == installed_compose.trim_end() {
        return Some(from_catalog(m));
    }
    let mut definition = m.clone();
    definition.compose = installed_compose.to_string();
    Some(InstallRecord { format: FORMAT, revision: None, definition })
}

/// Gives every installed app that has no record one, from the compose file it runs. Creates only,
/// so a record that exists (or appears meanwhile) is never touched; failures leave the app without
/// a record, and the next start tries again.
pub fn backfill_all(paths: &Paths, read_compose: &dyn Fn(&str) -> Result<String, String>) {
    let state = match crate::installer::State::try_load(paths) {
        Ok(s) => s,
        Err(e) => return crate::log(paths, &format!("record backfill: state unreadable: {e}")),
    };
    for app in &state.apps {
        let id = &app.id;
        let line = match load(paths, id) {
            Ok(Loaded::Missing) => Some(match read_compose(id) {
                Err(e) => format!("read failed: {e}"),
                Ok(compose) if compose.trim().is_empty() => "read failed: empty compose".to_string(),
                Ok(compose) => match backfill(crate::catalog::get(id), &compose) {
                    None => "not in catalog".to_string(),
                    Some(rec) => match save_new(paths, &rec) {
                        Ok(true) => match rec.revision {
                            Some(n) => format!("record written revision {n}"),
                            None => "record written unknown".to_string(),
                        },
                        Ok(false) => "kept existing".to_string(),
                        Err(e) => format!("save failed: {e}"),
                    },
                },
            }),
            // An app that already has a record needs no line, on every start.
            Ok(_) => None,
            Err(_) => Some("kept existing (unreadable)".to_string()),
        };
        if let Some(line) = line {
            crate::log(paths, &format!("record backfill {id}: {line}"));
        }
    }
}

pub fn load(paths: &Paths, id: &str) -> Result<Loaded, String> {
    let path = file(paths, id)?;
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Loaded::Missing),
        Err(e) => return Err(unreadable(paths, id, &e.to_string())),
    };
    let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| unreadable(paths, id, &e.to_string()))?;
    let format = value.get("format").and_then(|f| f.as_u64()).ok_or_else(|| unreadable(paths, id, "no format"))?;
    if format > u64::from(FORMAT) {
        let serve = value
            .get("definition")
            .cloned()
            .and_then(|d| serde_json::from_value::<Serve>(d).ok())
            .ok_or_else(|| unreadable(paths, id, "newer record without a readable definition"))?;
        return Ok(Loaded::Newer { format: format as u32, serve });
    }
    let rec = decode(value).map_err(|e| unreadable(paths, id, &e))?;
    Ok(Loaded::Known(rec))
}

/// Rewrites every format-1 record as the current format (`save`, so `.prev` keeps the original
/// bytes). Records of the current or a newer format and unreadable ones are left as they are; a
/// failure leaves the format-1 file, which `load` still reads, and the next start tries again.
pub fn migrate_all(paths: &Paths) {
    for id in format_1_ids(paths) {
        let line = match load(paths, &id) {
            Ok(Loaded::Known(rec)) => match save(paths, &rec) {
                Ok(()) => format!("format 1 -> {FORMAT}"),
                Err(e) => format!("save failed: {e}"),
            },
            Ok(_) => continue,
            Err(e) => format!("kept ({e})"),
        };
        crate::log(paths, &format!("record migrate {id}: {line}"));
    }
}

/// The ids whose record file is of format 1 (what `migrate_all` rewrites).
fn format_1_ids(paths: &Paths) -> Vec<String> {
    let Ok(dir) = std::fs::read_dir(paths.records_dir()) else { return vec![] };
    let format = |path: &Path| std::fs::read(path).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()).and_then(|v| v.get("format")?.as_u64());
    dir.filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|path| path.extension().is_some_and(|e| e == "json") && format(path) == Some(1))
        .filter_map(|path| path.file_stem().and_then(|s| s.to_str()).map(str::to_string))
        .collect()
}

/// Whether `migrate_all` or `backfill_all` has anything to do: a format-1 record, or an installed
/// app without a record. Reads files only (no distro call), so the start can skip the run guard
/// when nothing needs it.
pub fn migrate_or_backfill_due(paths: &Paths) -> bool {
    !format_1_ids(paths).is_empty() || crate::installer::State::load(paths).apps.iter().any(|a| matches!(load(paths, &a.id), Ok(Loaded::Missing)))
}

/// Logs why a record is unreadable once per process and record; the supervisor tick, the app list
/// and the redactor load records again and again, and the log has no rotation.
fn unreadable(paths: &Paths, id: &str, why: &str) -> String {
    static LOGGED: std::sync::Mutex<Vec<(PathBuf, String)>> = std::sync::Mutex::new(Vec::new());
    let key = (paths.home.clone(), id.to_string());
    let first = {
        let mut seen = LOGGED.lock().unwrap_or_else(|e| e.into_inner());
        let first = !seen.contains(&key);
        if first {
            seen.push(key);
        }
        first
    };
    if first {
        crate::log(paths, &format!("record {id}: unreadable: {why}"));
    }
    "record_unreadable".into()
}

fn encode(rec: &InstallRecord) -> Result<Vec<u8>, String> {
    serde_json::to_vec_pretty(rec).map_err(|e| e.to_string())
}

pub fn save(paths: &Paths, rec: &InstallRecord) -> Result<(), String> {
    let path = file(paths, &rec.definition.id)?;
    match load(paths, &rec.definition.id)? {
        Loaded::Newer { .. } => return Err("record_newer".into()),
        Loaded::Known(_) => {
            std::fs::copy(&path, prev_file(&path)).map_err(|e| e.to_string())?;
        }
        Loaded::Missing => {}
    }
    write_atomic(&path, &encode(rec)?).map_err(|e| e.to_string())
}

/// Writes only when no file exists. The content goes to a temp file first, then a hard link
/// creates the target, which fails when the target exists, so a concurrent writer is never replaced.
pub fn save_new(paths: &Paths, rec: &InstallRecord) -> Result<bool, String> {
    let path = file(paths, &rec.definition.id)?;
    if path.exists() {
        return Ok(false);
    }
    // Unique per call: two threads of this process may save the same app at once.
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!("new{}-{n}", std::process::id()));
    write_atomic(&tmp, &encode(rec)?).map_err(|e| e.to_string())?;
    link_new(&tmp, &path)
}

/// Hard-links `tmp` to `path` and removes `tmp`; `Ok(false)` when `path` already exists.
fn link_new(tmp: &std::path::Path, path: &std::path::Path) -> Result<bool, String> {
    let linked = std::fs::hard_link(tmp, path);
    let _ = std::fs::remove_file(tmp);
    match linked {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e.to_string()),
    }
}

pub fn remove(paths: &Paths, id: &str) -> Result<(), String> {
    let path = file(paths, id)?;
    for p in [path.clone(), prev_file(&path)] {
        match std::fs::remove_file(&p) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::tests::temp_paths;

    fn rec(revision: u32) -> InstallRecord {
        let mut r = from_catalog(&crate::catalog::all()[0]);
        r.revision = Some(revision);
        r
    }

    fn id() -> String {
        crate::catalog::all()[0].id.clone()
    }

    fn path(paths: &Paths) -> PathBuf {
        paths.records_dir().join(format!("{}.json", id()))
    }

    /// Pins the field names of a FORMAT 2 record. Changing them (or adding a catalog field) requires
    /// bumping `FORMAT` and a migration: older Konaks read records with `deny_unknown_fields`.
    #[test]
    fn format_2_field_names_are_pinned() {
        assert_eq!(FORMAT, 2);
        let mut r = from_catalog(&crate::catalog::all()[0]);
        // Every optional field present, so none is skipped in the output.
        r.definition.claimed_env.insert("A".into(), "1".into());
        r.definition.post_rename = Some("true".into());
        r.definition.from = Some(1);
        r.definition.migration_probe = Some("true".into());
        let v = serde_json::to_value(&r).unwrap();
        let keys = |v: &serde_json::Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
        assert_eq!(keys(&v), ["definition", "format", "revision"]);
        assert_eq!(
            keys(&v["definition"]),
            [
                "breaking",
                "claim_at_install",
                "claimed_env",
                "compose",
                "default_name",
                "env",
                "from",
                "health_path",
                "health_timeout_s",
                "https",
                "id",
                "images",
                "migration_probe",
                "min_ram_mb",
                "mounts",
                "port",
                "post_rename",
                "revision",
                "secrets",
                "security"
            ]
        );
    }

    /// Real format-1 records captured on the clean-PC VM (see testdata/records/format1).
    const FORMAT1: [(&str, &str); 4] = [
        ("jellyfin", include_str!("testdata/records/format1/jellyfin.json")),
        ("nextcloud", include_str!("testdata/records/format1/nextcloud.json")),
        ("immich", include_str!("testdata/records/format1/immich.json")),
        ("forgejo", include_str!("testdata/records/format1/forgejo.json")),
    ];

    #[test]
    fn format1_record_migrates_to_format2() {
        for (id, text) in FORMAT1 {
            let paths = temp_paths(&format!("rec-migrate-{id}"));
            std::fs::create_dir_all(paths.records_dir()).unwrap();
            let file = paths.records_dir().join(format!("{id}.json"));
            std::fs::write(&file, text).unwrap();
            let raw: serde_json::Value = serde_json::from_str(text).unwrap();

            let Ok(Loaded::Known(rec)) = load(&paths, id) else { panic!("{id}: not Known") };
            assert_eq!(rec.format, FORMAT, "{id}");
            assert_eq!(rec.revision, raw["revision"].as_u64().map(|r| r as u32), "{id}");
            let d = &rec.definition;
            assert_eq!((d.from, d.breaking, d.security, d.health_timeout_s), (None, false, false, 300), "{id}");
            assert!(d.images.is_empty() && d.migration_probe.is_none(), "{id}");
            assert_eq!(serde_json::to_value(d).unwrap()["compose"], raw["definition"]["compose"], "{id}");
            assert_eq!(std::fs::read(&file).unwrap(), text.as_bytes(), "{id}: load does not write");

            migrate_all(&paths);
            let written: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            assert_eq!(written["format"], FORMAT, "{id}");
            assert_eq!(std::fs::read(prev_file(&file)).unwrap(), text.as_bytes(), "{id}: .prev keeps the original");
            assert_eq!(load(&paths, id), Ok(Loaded::Known(rec.clone())), "{id}");

            // A second start finds nothing to migrate and leaves .prev alone.
            migrate_all(&paths);
            assert_eq!(std::fs::read(prev_file(&file)).unwrap(), text.as_bytes(), "{id}");
            let _ = std::fs::remove_dir_all(&paths.home);
        }
    }

    #[test]
    fn migrate_all_leaves_unreadable_and_newer_records_alone() {
        let paths = temp_paths("rec-migrate-skip");
        std::fs::create_dir_all(paths.records_dir()).unwrap();
        let bad = r#"{"format":1,"revision":1,"definition":{"id":"jellyfin","future":1}}"#;
        let newer = format!(r#"{{"format":{},"definition":{{"port":17101,"health_path":"/"}}}}"#, FORMAT + 1);
        std::fs::write(paths.records_dir().join("jellyfin.json"), bad).unwrap();
        std::fs::write(paths.records_dir().join("immich.json"), &newer).unwrap();
        migrate_all(&paths);
        assert_eq!(std::fs::read_to_string(paths.records_dir().join("jellyfin.json")).unwrap(), bad);
        assert_eq!(std::fs::read_to_string(paths.records_dir().join("immich.json")).unwrap(), newer);
        assert_eq!(std::fs::read_dir(paths.records_dir()).unwrap().count(), 2, "no .prev written");
    }

    #[test]
    fn missing_record_loads_as_missing() {
        let paths = temp_paths("rec-missing");
        assert_eq!(load(&paths, &id()), Ok(Loaded::Missing));
    }

    #[test]
    fn saved_record_loads_back_equal() {
        let paths = temp_paths("rec-roundtrip");
        let r = rec(3);
        save(&paths, &r).unwrap();
        assert_eq!(load(&paths, &id()), Ok(Loaded::Known(r)));
    }

    #[test]
    fn newer_format_loads_serve_only() {
        let paths = temp_paths("rec-newer");
        std::fs::create_dir_all(paths.records_dir()).unwrap();
        let newer = FORMAT + 1;
        let json = format!(r#"{{"format":{newer},"revision":7,"definition":{{"port":17105,"https":true,"health_path":"/x","secrets":["A"],"future":1}},"other":true}}"#);
        std::fs::write(path(&paths), json).unwrap();
        match load(&paths, &id()).unwrap() {
            Loaded::Newer { format, serve } => {
                assert_eq!(format, FORMAT + 1);
                assert_eq!(serve.port, 17105);
                assert!(serve.https);
                assert_eq!(serve.health_path, "/x");
                assert_eq!(serve.secrets, vec!["A".to_string()]);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn unreadable_record_is_an_error_and_left_alone() {
        let paths = temp_paths("rec-bad");
        std::fs::create_dir_all(paths.records_dir()).unwrap();
        std::fs::write(path(&paths), "{oops").unwrap();
        assert_eq!(load(&paths, &id()), Err("record_unreadable".to_string()));
        assert_eq!(save(&paths, &rec(1)), Err("record_unreadable".to_string()));
        assert_eq!(std::fs::read(path(&paths)).unwrap(), b"{oops");
    }

    #[test]
    fn an_unreadable_record_is_logged_once_per_process() {
        let paths = temp_paths("rec-log-once");
        std::fs::create_dir_all(paths.records_dir()).unwrap();
        std::fs::write(path(&paths), "{oops").unwrap();
        for _ in 0..5 {
            assert_eq!(load(&paths, &id()), Err("record_unreadable".to_string()));
        }
        let log = std::fs::read_to_string(paths.install_log()).unwrap();
        assert_eq!(log.matches("unreadable").count(), 1, "{log}");
    }

    #[test]
    fn save_keeps_the_previous_file() {
        let paths = temp_paths("rec-prev");
        save(&paths, &rec(1)).unwrap();
        save(&paths, &rec(2)).unwrap();
        let prev: InstallRecord = serde_json::from_slice(&std::fs::read(prev_file(&path(&paths))).unwrap()).unwrap();
        assert_eq!(prev.revision, Some(1));
        assert_eq!(load(&paths, &id()), Ok(Loaded::Known(rec(2))));
    }

    #[test]
    fn save_refuses_over_a_newer_format() {
        let paths = temp_paths("rec-refuse");
        std::fs::create_dir_all(paths.records_dir()).unwrap();
        let json = format!(r#"{{"format":{},"definition":{{"port":1,"health_path":"/"}}}}"#, FORMAT + 1);
        std::fs::write(path(&paths), &json).unwrap();
        assert_eq!(save(&paths, &rec(1)), Err("record_newer".to_string()));
        assert_eq!(std::fs::read_to_string(path(&paths)).unwrap(), json);
    }

    #[test]
    fn save_new_does_not_replace() {
        let paths = temp_paths("rec-new");
        assert_eq!(save_new(&paths, &rec(1)), Ok(true));
        assert_eq!(save_new(&paths, &rec(2)), Ok(false));
        assert_eq!(load(&paths, &id()), Ok(Loaded::Known(rec(1))));
        let leftovers = std::fs::read_dir(paths.records_dir()).unwrap().count();
        assert_eq!(leftovers, 1, "temp file removed");
    }

    #[test]
    fn link_new_reports_a_target_that_appeared_after_the_precheck() {
        let paths = temp_paths("rec-link");
        std::fs::create_dir_all(paths.records_dir()).unwrap();
        let target = path(&paths);
        let tmp = target.with_extension("new-test");
        std::fs::write(&tmp, "mine").unwrap();
        std::fs::write(&target, "theirs").unwrap();
        assert_eq!(link_new(&tmp, &target), Ok(false));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "theirs");
        assert!(!tmp.exists(), "temp file removed");
        std::fs::remove_file(&target).unwrap();
        std::fs::write(&tmp, "mine").unwrap();
        assert_eq!(link_new(&tmp, &target), Ok(true));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "mine");
    }

    #[test]
    fn save_new_from_many_threads_writes_once_and_leaves_no_temp_files() {
        let paths = temp_paths("rec-threads");
        let results: Vec<_> = (0..8)
            .map(|_| {
                let p = paths.clone();
                std::thread::spawn(move || save_new(&p, &rec(1)))
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect();
        assert!(results.iter().all(|r| r.is_ok()), "{results:?}");
        assert_eq!(results.iter().filter(|r| **r == Ok(true)).count(), 1);
        assert_eq!(std::fs::read_dir(paths.records_dir()).unwrap().count(), 1);
    }

    #[test]
    fn path_uses_the_validated_name() {
        let paths = temp_paths("rec-path");
        assert_eq!(super::path(&paths, &id()), Ok(paths.records_dir().join(format!("{}.json", id()))));
        assert_eq!(super::path(&paths, "../x"), Err("record_unreadable".to_string()));
    }

    #[test]
    fn remove_deletes_both_files() {
        let paths = temp_paths("rec-remove");
        save(&paths, &rec(1)).unwrap();
        save(&paths, &rec(2)).unwrap();
        remove(&paths, &id()).unwrap();
        assert!(!path(&paths).exists() && !prev_file(&path(&paths)).exists());
        remove(&paths, &id()).unwrap();
    }

    fn installed(paths: &Paths, ids: &[&str]) {
        let apps: Vec<crate::installer::InstalledApp> = ids
            .iter()
            .map(|i| serde_json::from_value(serde_json::json!({"id": i, "name": i, "installed_unix": 1})).unwrap())
            .collect();
        let mut st = crate::installer::State::default();
        st.done = true;
        st.apps = apps;
        st.save(paths);
    }

    #[test]
    fn backfill_equal_compose_is_revision_1() {
        let m = &crate::catalog::all()[0];
        let r = backfill(Some(m), &format!("{}

", m.compose)).unwrap();
        assert_eq!(r, from_catalog(m));
    }

    #[test]
    fn backfill_changed_compose_is_unknown_and_keeps_installed_compose() {
        let m = &crate::catalog::all()[0];
        let r = backfill(Some(m), "services: {}
").unwrap();
        assert_eq!(r.revision, None);
        assert_eq!(r.definition.compose, "services: {}
");
        let mut expected = m.clone();
        expected.compose = "services: {}
".into();
        assert_eq!(r.definition, expected);
    }

    #[test]
    fn backfill_unknown_app_is_none() {
        assert_eq!(backfill(None, "x"), None);
    }

    /// The start takes the run guard for the record upkeep only when this says there is some.
    #[test]
    fn migrate_or_backfill_due_sees_a_format_1_record_or_an_app_without_one() {
        let paths = temp_paths("rec-due");
        let id = id();
        let nothing = migrate_or_backfill_due(&paths);
        installed(&paths, &[&id]);
        let missing = migrate_or_backfill_due(&paths);
        std::fs::create_dir_all(paths.records_dir()).unwrap();
        std::fs::write(path(&paths), FORMAT1.iter().find(|(i, _)| *i == id).map_or(FORMAT1[0].1, |f| f.1)).unwrap();
        let format_1 = migrate_or_backfill_due(&paths);
        migrate_all(&paths);
        let done = migrate_or_backfill_due(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!((nothing, missing, format_1, done), (false, true, true, false));
    }

    #[test]
    fn backfill_all_skips_apps_with_a_record() {
        let paths = temp_paths("rec-backfill-skip");
        let id = id();
        installed(&paths, &[&id]);
        save(&paths, &rec(9)).unwrap();
        backfill_all(&paths, &|_| Ok("other".into()));
        assert_eq!(load(&paths, &id), Ok(Loaded::Known(rec(9))));
    }

    #[test]
    fn backfill_all_writes_a_record_for_a_missing_one() {
        let paths = temp_paths("rec-backfill-write");
        let id = id();
        installed(&paths, &[&id]);
        let compose = crate::catalog::all()[0].compose.clone();
        backfill_all(&paths, &|_| Ok(compose.clone()));
        assert_eq!(load(&paths, &id), Ok(Loaded::Known(from_catalog(&crate::catalog::all()[0]))));
    }

    #[test]
    fn backfill_all_leaves_app_missing_when_read_fails() {
        let paths = temp_paths("rec-backfill-fail");
        let id = id();
        installed(&paths, &[&id]);
        backfill_all(&paths, &|_| Err("distro down".into()));
        assert_eq!(load(&paths, &id), Ok(Loaded::Missing));
    }

    fn marked(body: &str) -> String {
        use base64::Engine;
        format!("{COMPOSE_BEGIN}
{}
{COMPOSE_END}
", base64::engine::general_purpose::STANDARD.encode(body))
    }

    #[test]
    fn marked_compose_decodes_clean_output() {
        assert_eq!(decode_marked(&marked("services: {}
")), Ok("services: {}
".to_string()));
    }

    #[test]
    fn marked_compose_ignores_stray_lines_around_the_markers() {
        let text = format!("wsl: warning
{}some stderr
", marked("a: 1
"));
        assert_eq!(decode_marked(&text), Ok("a: 1
".to_string()));
    }

    #[test]
    fn marked_compose_without_end_marker_is_an_error() {
        let text = marked("a: 1
").replace(COMPOSE_END, "");
        assert!(decode_marked(&text).is_err());
        assert!(decode_marked("no markers at all").is_err());
    }

    #[test]
    fn marked_compose_with_bad_base64_or_utf8_is_an_error() {
        assert!(decode_marked(&format!("{COMPOSE_BEGIN}
!!!
{COMPOSE_END}
")).is_err());
        use base64::Engine;
        let bad = base64::engine::general_purpose::STANDARD.encode([0xffu8, 0xfe]);
        assert!(decode_marked(&format!("{COMPOSE_BEGIN}
{bad}
{COMPOSE_END}
")).is_err());
    }

    #[test]
    fn backfill_all_leaves_app_missing_when_compose_is_empty() {
        let paths = temp_paths("rec-backfill-empty");
        let id = id();
        installed(&paths, &[&id]);
        backfill_all(&paths, &|_| Ok("  
".into()));
        assert_eq!(load(&paths, &id), Ok(Loaded::Missing));
    }
}
