//! One frozen install record per installed app: the definition it was installed from, so later
//! catalog changes never silently change a running app. A record file is never overwritten by a
//! Konak that does not understand its format, and never replaced when it cannot be read.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::catalog::Manifest;
use crate::paths::Paths;
use crate::settings::write_atomic;

/// The record format this build writes. Formats 1 and 2 describe apps in the storage layout before
/// declared storage roles; they are `Loaded::Legacy`, never converted.
pub const FORMAT: u32 = 3;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct InstallRecord {
    pub format: u32,
    /// The catalog revision the definition was taken from; `None` for records made without one.
    pub revision: Option<u32>,
    pub definition: Manifest,
    /// Content storage variable -> the Windows folder chosen at install, so a rename or a moved
    /// content root never moves it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub storage_paths: BTreeMap<String, String>,
}

/// Whether a record format is one of the layout before storage roles (1, 2).
pub(crate) fn legacy(format: u64) -> bool {
    (1..u64::from(FORMAT)).contains(&format)
}

/// A record of the current format; a legacy format is `record_legacy`, any other format, or a
/// record that does not read as its format, an error.
pub fn decode(value: serde_json::Value) -> Result<InstallRecord, String> {
    match value.get("format").and_then(|f| f.as_u64()) {
        Some(f) if legacy(f) => Err("record_legacy".into()),
        Some(f) if f == u64::from(FORMAT) => {
            let rec = serde_json::from_value::<InstallRecord>(value).map_err(|e| e.to_string())?;
            // Each folder reaches a mount unit.
            match rec.storage_paths.iter().find(|(var, folder)| !crate::catalog::valid_env_name(var) || !windows_folder_ok(folder)) {
                Some((var, _)) => Err(format!("storage path of {var} is not a drive folder")),
                None => Ok(rec),
            }
        }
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
    /// A record of the layout before storage roles (`FORMAT` below 3): nothing is served, rendered,
    /// updated or backed up from it. Its secret names, read leniently, are kept for the redactor.
    Legacy { format: u32, secrets: Vec<String> },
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
    InstallRecord { format: FORMAT, revision: Some(m.revision), definition: m.clone(), storage_paths: BTreeMap::new() }
}

/// An absolute drive path (`C:\...`) without double quotes, `/`, control characters, characters
/// Windows refuses in a name (`* ? < > |`, `:` after the drive, as in an `::$INDEX_ALLOCATION`
/// spelling) or `.` and `..` steps, and no step ending in `.` or a space (Windows drops those, so
/// `C:\Konak.` is `C:\Konak` while the text differs): the only user text that reaches a mount unit
/// (storage.sh escapes it for systemd and checks it again).
pub fn windows_folder_ok(p: &str) -> bool {
    let b = p.as_bytes();
    b.len() >= 3
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && b[2] == b'\\'
        && !p.chars().any(|c| matches!(c, '"' | '/' | '*' | '?' | '<' | '>' | '|') || c.is_control())
        && !p[3..].contains(':')
        && !p[3..].split('\\').any(|s| s == "." || s == ".." || s.ends_with('.') || s.ends_with(' '))
}

/// The folder leads into a WSL distro (`settings::wsl_path`): itself, or the nearest folder on its
/// way that exists (a mapped drive or a link to one), for a folder not made yet. Mounted into an
/// app, it would give the app's containers the distro's files with root's rights.
pub fn leads_into_wsl(p: &str) -> bool {
    crate::settings::wsl_path(p) || Path::new(p).ancestors().find(|a| a.exists()).is_some_and(|a| crate::settings::wsl_path(&a.to_string_lossy()))
}

/// The folder holds Windows or app settings and secrets (`sensitive_places`), lies inside one, or
/// holds one. Mounted into an app, its containers could read or change them. Compared as Windows
/// resolves the path (`settings::norm`: case, separators, `\\?\`, links and junctions).
pub fn sensitive_folder(folder: &str) -> bool {
    #[cfg(not(test))]
    let places = sensitive_places(&|k| std::env::var(k).ok());
    #[cfg(test)]
    let places = TEST_SENSITIVE_PLACES.with(|p| p.borrow().clone());
    sensitive_in(folder, &places)
}

/// The places `sensitive_folder` guards, with whether a folder inside one is refused too: the
/// Windows folder, `Program Files` (both), `ProgramData`, the profile's `AppData` (and the roaming and
/// local app data, wherever they are) and its key and credential folders (`.ssh`, `.gnupg`, `.aws`,
/// `.azure`, `.kube`, `.docker`), and the profile folder itself, whose own folders (Documents and the
/// like) are the user's. `env` reads an environment variable; one not set is skipped.
fn sensitive_places(env: &dyn Fn(&str) -> Option<String>) -> Vec<(PathBuf, bool)> {
    let var = |k: &str| env(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    let mut places: Vec<(PathBuf, bool)> = ["SystemRoot", "ProgramFiles", "ProgramFiles(x86)", "ProgramData", "APPDATA", "LOCALAPPDATA"].iter().filter_map(|k| var(k)).map(|p| (p, true)).collect();
    if let Some(profile) = var("USERPROFILE") {
        places.extend(["AppData", ".ssh", ".gnupg", ".aws", ".azure", ".kube", ".docker"].iter().map(|d| (profile.join(d), true)));
        places.push((profile, false));
    }
    places
}

/// `sensitive_folder` against the given places.
fn sensitive_in(folder: &str, places: &[(PathBuf, bool)]) -> bool {
    let folder = Path::new(folder);
    places.iter().any(|(place, below)| crate::settings::inside(place, folder) || (*below && crate::settings::inside(folder, place)))
}

#[cfg(test)]
thread_local! {
    /// The places `sensitive_folder` guards in this test thread: none unless a test sets them, as the
    /// tests' temporary folders lie inside the real local app data.
    static TEST_SENSITIVE_PLACES: std::cell::RefCell<Vec<(PathBuf, bool)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Sets the places `sensitive_folder` guards for the calling test thread.
#[cfg(test)]
pub(crate) fn set_sensitive_places(places: Vec<(PathBuf, bool)>) {
    TEST_SENSITIVE_PLACES.with(|p| *p.borrow_mut() = places);
}

/// The Windows folder of each content entry: the one `saved` in the install record, else
/// `<content root>\<default name>`.
pub fn content_folders(paths: &Paths, m: &Manifest, saved: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    m.storage
        .iter()
        .filter(|(_, s)| matches!(s, crate::catalog::Storage::Content { .. }))
        .map(|(var, _)| (var.clone(), saved.get(var).cloned().unwrap_or_else(|| default_content_folder(paths, m, var))))
        .collect()
}

/// `<content root>\<default name>`, or `<content root>\<default name>\<var lowercased>` when the app
/// has more than one content entry, so two entries never share a folder.
fn default_content_folder(paths: &Paths, m: &Manifest, var: &str) -> String {
    let app = paths.data.join(&m.default_name);
    let several = m.storage.values().filter(|s| matches!(s, crate::catalog::Storage::Content { .. })).count() > 1;
    let folder = if several { app.join(var.to_lowercase()) } else { app };
    folder.to_string_lossy().into_owned()
}

/// The first folder in `chosen` (content variable -> Windows folder picked for a new install of
/// `m`) that another folder would share files with: the same folder, one inside it or one it is
/// inside. The others are the app's other content folders (chosen or default), the libraries,
/// Konak's home, the backup location (`settings::check_location` refuses it inside a content folder,
/// and every backup run checks that again), the content folders of the other apps that are installed or removed with their
/// data kept (their record), and every other catalog app's default folder `<data>\<default name>`
/// (installed or not: its default install would land there). The content root itself, or a folder
/// above it, is refused too; a folder of the app's own under it is not.
pub fn folder_conflict(paths: &Paths, m: &Manifest, chosen: &BTreeMap<String, String>) -> Option<String> {
    conflict(paths, m, chosen, crate::settings::load(paths).backup.location)
}

/// `folder_conflict` finds a clash, and only with the backup location: the wizard names that cause.
pub fn conflict_is_backup_only(paths: &Paths, m: &Manifest, chosen: &BTreeMap<String, String>) -> bool {
    folder_conflict(paths, m, chosen).is_some() && conflict(paths, m, chosen, None).is_none()
}

/// The apps whose content folders are taken: installed, and removed with their data kept (their
/// record stays).
pub fn apps_with_folders(paths: &Paths) -> Vec<String> {
    let mut ids: Vec<String> = crate::installer::State::load(paths).apps.into_iter().map(|a| a.id).collect();
    let kept = std::fs::read_dir(paths.records_dir()).into_iter().flatten().flatten();
    ids.extend(kept.filter_map(|e| e.file_name().to_str()?.strip_suffix(".json").map(str::to_string)));
    ids.sort();
    ids.dedup();
    ids
}

/// `folder_conflict` with the backup location given (`None`: not checked).
fn conflict(paths: &Paths, m: &Manifest, chosen: &BTreeMap<String, String>, backup: Option<String>) -> Option<String> {
    use std::path::Path;
    let overlap = |a: &str, b: &str| crate::settings::inside(Path::new(a), Path::new(b)) || crate::settings::inside(Path::new(b), Path::new(a));
    let own = content_folders(paths, m, chosen);
    let mut others = apps_with_folders(paths);
    others.retain(|id| *id != m.id);
    let defaults = crate::catalog::all().iter().filter(|c| c.id != m.id).map(|c| paths.data.join(&c.default_name));
    let fixed: Vec<String> = crate::catalog::LIBRARIES
        .iter()
        .filter_map(|l| paths.library(l).cloned())
        .chain([paths.home.clone()])
        .chain(defaults)
        .map(|p| p.to_string_lossy().into_owned())
        .chain(backup)
        .chain(others.iter().flat_map(|id| crate::backup::content_folders(paths, id).into_values()))
        .collect();
    chosen
        .iter()
        .find(|(var, folder)| {
            crate::settings::inside(&paths.data, Path::new(folder.as_str())) || own.iter().any(|(v, f)| v != *var && overlap(folder, f)) || fixed.iter().any(|f| overlap(folder, f))
        })
        .map(|(_, folder)| folder.clone())
}

/// The content folders on this PC for definition `m` of an installed or restored app: the app's
/// own record here when it has one (its folders kept), else this PC's defaults. Never another PC's.
pub fn local_storage_paths(paths: &Paths, m: &Manifest) -> BTreeMap<String, String> {
    let here = match load(paths, &m.id) {
        Ok(Loaded::Known(r)) => r.storage_paths,
        _ => BTreeMap::new(),
    };
    folders_keeping(paths, m, &here)
}

/// `content_folders` of `m` with the `saved` folders kept; a content entry `saved` lacks gets its
/// default, except that a default inside a kept folder (the app's single-entry default
/// `<data>\<app>` holds the several-entry defaults `<data>\<app>\<var>`) would let the kept entry's
/// mount see the new one's files: it goes to the sibling `<data>\<app>-<var>` instead.
fn folders_keeping(paths: &Paths, m: &Manifest, saved: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut folders = content_folders(paths, m, saved);
    let kept: Vec<String> = folders.iter().filter(|(var, _)| saved.contains_key(*var)).map(|(_, f)| f.trim_end_matches('\\').to_lowercase()).collect();
    for (var, folder) in folders.iter_mut().filter(|(var, _)| !saved.contains_key(*var)) {
        let low = folder.to_lowercase();
        if kept.iter().any(|k| low.starts_with(&format!("{k}\\"))) {
            *folder = paths.data.join(format!("{}-{}", m.default_name, var.to_lowercase())).to_string_lossy().into_owned();
        }
    }
    folders
}

/// The install wizard's folders of an app before its install.
#[derive(Serialize, Debug, PartialEq)]
pub struct WizardFolders {
    /// Content or library variable -> Windows folder.
    pub folders: BTreeMap<String, String>,
    /// The app was removed with its data kept: a reinstall uses its record's content folders, so the
    /// wizard shows them fixed (`apps::install_definition` refuses another).
    pub kept: bool,
}

/// The Windows folder of each content and library entry of `m` before an install, for the install
/// wizard: content as `local_storage_paths` (a record kept after a removal wins, else the
/// default), libraries as Konak's shared folders.
pub fn wizard_folders(paths: &Paths, m: &Manifest) -> WizardFolders {
    let libraries = m.storage.iter().filter_map(|(var, s)| match s {
        crate::catalog::Storage::Library { library, .. } => Some((var.clone(), paths.library(library)?.to_string_lossy().into_owned())),
        _ => None,
    });
    // A kept record is what the reinstall renders: only its own content entries get a folder (an
    // entry a newer revision added gets its default with the update that brings it, `keeping`).
    let (content, kept) = match load(paths, &m.id) {
        Ok(Loaded::Known(r)) => (content_folders(paths, &r.definition, &r.storage_paths), true),
        _ => (local_storage_paths(paths, m), false),
    };
    WizardFolders { folders: content.into_iter().chain(libraries).collect(), kept }
}

impl InstallRecord {
    /// This record with the content folders of `previous`, the app's record before it (an update
    /// never forgets where its content lives); a content entry `previous` lacks (a new revision
    /// added it) gets its default, beside a kept folder, never inside it (`folders_keeping`).
    pub fn keeping(mut self, paths: &Paths, previous: &InstallRecord) -> InstallRecord {
        self.storage_paths = folders_keeping(paths, &self.definition, &previous.storage_paths);
        self
    }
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
    Some(InstallRecord { format: FORMAT, revision: None, definition, storage_paths: BTreeMap::new() })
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
    if legacy(format) {
        let secrets = value.get("definition").and_then(|d| d.get("secrets")).cloned().and_then(|s| serde_json::from_value(s).ok()).unwrap_or_default();
        return Ok(Loaded::Legacy { format: format as u32, secrets });
    }
    let rec = decode(value).map_err(|e| unreadable(paths, id, &e))?;
    Ok(Loaded::Known(rec))
}

/// Whether `backfill_all` has anything to do: an installed app without a record. Reads files only
/// (no distro call), so the start can skip the run guard when nothing needs it.
pub fn backfill_due(paths: &Paths) -> bool {
    crate::installer::State::load(paths).apps.iter().any(|a| matches!(load(paths, &a.id), Ok(Loaded::Missing)))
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
        // A legacy record is replaced too (a restore into the new layout), kept as `.prev`.
        Loaded::Known(_) | Loaded::Legacy { .. } => {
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

/// An earlier build kept where each app's content folders led (`folder-places.json`) and refused a
/// start once one led elsewhere; that could lock an app out for good. The file is deleted at
/// Konak's start, with a log line.
pub fn drop_places_file(paths: &Paths) {
    let file = paths.home.join("folder-places.json");
    match std::fs::remove_file(&file) {
        Ok(()) => crate::log(paths, &format!("removed {}: content folders are no longer pinned to where they led", file.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => crate::log(paths, &format!("cannot remove {}: {e}", file.display())),
    }
}

#[cfg(test)]
pub(crate) mod tests {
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

    /// Pins the field names of a FORMAT 3 record. Changing them (or adding a catalog field) requires
    /// bumping `FORMAT` and a migration: older Konaks read records with `deny_unknown_fields`.
    #[test]
    fn format_3_field_names_are_pinned() {
        assert_eq!(FORMAT, 3);
        let mut r = from_catalog(&crate::catalog::all()[0]);
        // Every optional field present, so none is skipped in the output.
        r.definition.claimed_env.insert("A".into(), "1".into());
        r.definition.post_rename = Some("true".into());
        r.definition.from = Some(1);
        r.definition.migration_probe = Some("true".into());
        r.definition.runs_as = Some((1, 1));
        r.definition.after_state_rewind = Some("true".into());
        let v = serde_json::to_value(&r).unwrap();
        let keys = |v: &serde_json::Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
        assert_eq!(keys(&v), ["definition", "format", "revision"]);
        assert_eq!(
            keys(&v["definition"]),
            [
                "after_state_rewind",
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
                "port",
                "post_rename",
                "revision",
                "runs_as",
                "secrets",
                "security",
                "storage"
            ]
        );
    }

    /// A real format-1 record of the app `id()` names, captured on the clean-PC VM (see testdata/records/format1).
    const FORMAT1: &str = include_str!("testdata/records/format1/jellyfin.json");

    /// Records of the storage layout before roles (formats 1 and 2) are not converted: the app they
    /// describe lives in a layout this Konak refuses. Loading leaves the file as it is; saving over it
    /// (a restore into the new layout) keeps it as `.prev`.
    /// A content folder in a record reaches a mount unit: one that is not a plain drive path (or is
    /// named by a variable that cannot be one) makes the record unreadable.
    /// A new revision that adds a content entry: the folders kept, the new entry gets its default.
    #[test]
    fn keeping_adds_defaults_for_new_content_entries() {
        use crate::catalog::Storage;
        let paths = temp_paths("rec-keeping");
        let mut old = rec(1);
        old.definition.storage.insert("FILES".into(), Storage::Content { owner: 33, mode: "0770".into() });
        old.storage_paths.insert("FILES".into(), r"D:\Files".into());
        let mut newer = old.definition.clone();
        newer.storage.insert("UPLOADS".into(), Storage::Content { owner: 33, mode: "0770".into() });
        let kept = from_catalog(&newer).keeping(&paths, &old);
        let _ = std::fs::remove_dir_all(&paths.home);
        let uploads = paths.data.join(&newer.default_name).join("uploads").to_string_lossy().into_owned();
        assert_eq!(kept.storage_paths, [("FILES".to_string(), r"D:\Files".to_string()), ("UPLOADS".to_string(), uploads)].into_iter().collect());
    }

    /// From the default layout: the app's single content entry kept its default `<data>\<app>`; an
    /// entry a later revision adds goes to the sibling `<data>\<app>-<var>`, never inside it.
    #[test]
    fn keeping_puts_a_new_entry_beside_the_single_entry_default() {
        use crate::catalog::Storage;
        let paths = temp_paths("rec-keeping-default");
        let mut old_def = rec(1).definition;
        old_def.storage.insert("FILES".into(), Storage::Content { owner: 33, mode: "0770".into() });
        let old = from_catalog(&old_def).keeping(&paths, &InstallRecord { storage_paths: BTreeMap::new(), ..rec(1) });
        let app = paths.data.join(&old_def.default_name);
        assert_eq!(old.storage_paths["FILES"], app.to_string_lossy(), "the single-entry default");
        let mut newer = old_def.clone();
        newer.storage.insert("UPLOADS".into(), Storage::Content { owner: 33, mode: "0770".into() });
        let kept = from_catalog(&newer).keeping(&paths, &old);
        let _ = std::fs::remove_dir_all(&paths.home);
        let sibling = paths.data.join(format!("{}-uploads", newer.default_name)).to_string_lossy().into_owned();
        assert_eq!(kept.storage_paths, [("FILES".to_string(), app.to_string_lossy().into_owned()), ("UPLOADS".to_string(), sibling)].into_iter().collect());
    }

    /// The folders of a newer definition restored over a kept record follow the same rule: an entry
    /// the record lacks never lands inside the single-entry default the record kept.
    #[test]
    fn local_storage_paths_put_a_new_entry_beside_the_kept_default() {
        use crate::catalog::Storage;
        let paths = temp_paths("rec-local-sibling");
        let mut old_def = rec(1).definition;
        old_def.storage.insert("FILES".into(), Storage::Content { owner: 33, mode: "0770".into() });
        let old = from_catalog(&old_def).keeping(&paths, &InstallRecord { storage_paths: BTreeMap::new(), ..rec(1) });
        save(&paths, &old).unwrap();
        let mut newer = old_def.clone();
        newer.storage.insert("UPLOADS".into(), Storage::Content { owner: 33, mode: "0770".into() });
        let local = local_storage_paths(&paths, &newer);
        let _ = std::fs::remove_dir_all(&paths.home);
        let app = paths.data.join(&old_def.default_name).to_string_lossy().into_owned();
        let sibling = paths.data.join(format!("{}-uploads", newer.default_name)).to_string_lossy().into_owned();
        assert_eq!(local, [("FILES".to_string(), app), ("UPLOADS".to_string(), sibling)].into_iter().collect());
    }

    #[test]
    fn storage_paths_are_checked_when_a_record_is_read() {
        let paths = temp_paths("rec-storage-paths");
        let with = |var: &str, folder: &str| {
            let mut r = rec(1);
            r.storage_paths.insert(var.into(), folder.into());
            serde_json::to_value(r).unwrap()
        };
        assert!(decode(with("NC_FILES", r"D:\Files")).is_ok());
        for (var, folder) in [("NC_FILES", r"C:\a\..\b"), ("NC_FILES", "C:\\a\"b"), ("NC_FILES", r"\\nas\x"), ("nc_files", r"D:\Files"), ("NC-FILES", r"D:\Files")] {
            assert!(decode(with(var, folder)).is_err(), "{var} {folder}");
        }
        let id = crate::catalog::all()[0].id.clone();
        std::fs::create_dir_all(paths.records_dir()).unwrap();
        std::fs::write(super::path(&paths, &id).unwrap(), serde_json::to_vec(&with("NC_FILES", "C:\\a\nb")).unwrap()).unwrap();
        let loaded = load(&paths, &id);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(loaded, Err("record_unreadable".to_string()));
    }

    #[test]
    fn format2_record_is_legacy() {
        assert_eq!(FORMAT, 3);
        let paths = temp_paths("rec-legacy");
        std::fs::create_dir_all(paths.records_dir()).unwrap();
        let format2 = r#"{"format":2,"revision":1,"definition":{"id":"jellyfin","port":17101,"health_path":"/health","secrets":["A"],"mounts":{"MEDIA_DIR":"media"}}}"#;
        for (text, format) in [(format2, 2), (FORMAT1, 1)] {
            std::fs::write(path(&paths), text).unwrap();
            assert_eq!(load(&paths, &id()), Ok(Loaded::Legacy { format, secrets: if format == 2 { vec!["A".into()] } else { vec![] } }), "{format}");
            assert_eq!(std::fs::read_to_string(path(&paths)).unwrap(), text, "load does not write");
            assert_eq!(decode(serde_json::from_str(text).unwrap()), Err("record_legacy".to_string()), "{format}");
        }
        save(&paths, &rec(1)).unwrap();
        assert_eq!(load(&paths, &id()), Ok(Loaded::Known(rec(1))));
        assert_eq!(std::fs::read_to_string(prev_file(&path(&paths))).unwrap(), FORMAT1, ".prev keeps the legacy record");
        let zero = r#"{"format":0,"definition":{}}"#;
        std::fs::write(path(&paths), zero).unwrap();
        assert_eq!(load(&paths, &id()), Err("record_unreadable".to_string()), "format 0 never existed");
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

    /// The start takes the run guard for the record upkeep only when this says there is some; a
    /// legacy record is not upkeep (nothing converts it).
    #[test]
    fn backfill_due_sees_an_app_without_a_record() {
        let paths = temp_paths("rec-due");
        let id = id();
        let nothing = backfill_due(&paths);
        installed(&paths, &[&id]);
        let missing = backfill_due(&paths);
        std::fs::create_dir_all(paths.records_dir()).unwrap();
        std::fs::write(path(&paths), FORMAT1).unwrap();
        let legacy = backfill_due(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!((nothing, missing, legacy), (false, true, false));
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

    #[test]
    fn wizard_folders_name_the_default_content_folder_and_the_libraries() {
        let paths = temp_paths("rec-wizard-folders");
        let (nextcloud, immich) = (crate::catalog::get("nextcloud").unwrap(), crate::catalog::get("immich").unwrap());
        let (content, library) = (wizard_folders(&paths, nextcloud), wizard_folders(&paths, immich));
        // Removed with its data kept: the record's folder, marked kept.
        let mut rec = from_catalog(nextcloud);
        rec.storage_paths = [("NC_FILES".to_string(), r"D:\Cloud".to_string())].into();
        save(&paths, &rec).unwrap();
        let kept = wizard_folders(&paths, nextcloud);
        let _ = std::fs::remove_dir_all(&paths.home);
        let folder = |p: std::path::PathBuf| p.to_string_lossy().into_owned();
        assert_eq!(content, WizardFolders { folders: [("NC_FILES".to_string(), folder(paths.data.join(&nextcloud.default_name)))].into(), kept: false });
        assert_eq!(library, WizardFolders { folders: [("UPLOAD_LOCATION".to_string(), folder(paths.photos.clone()))].into(), kept: false });
        assert_eq!(kept, WizardFolders { folders: [("NC_FILES".to_string(), r"D:\Cloud".to_string())].into(), kept: true });
    }

    /// A kept record from before the catalog added a content entry: the reinstall renders the
    /// record, which has no such entry, so the wizard gets no folder for it (and shows no page); the
    /// update that brings the entry gives it its default folder (`keeping`).
    #[test]
    fn a_kept_record_without_a_newer_content_entry_offers_no_folder_for_it() {
        let paths = temp_paths("rec-wizard-newer-entry");
        let mut newer = crate::catalog::get("nextcloud").unwrap().clone();
        newer.storage.insert("UPLOADS".into(), crate::catalog::Storage::Content { owner: 33, mode: "0770".into() });
        let mut rec = from_catalog(crate::catalog::get("nextcloud").unwrap());
        rec.storage_paths = [("NC_FILES".to_string(), r"D:\Cloud".to_string())].into();
        save(&paths, &rec).unwrap();
        let kept = wizard_folders(&paths, &newer);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(kept, WizardFolders { folders: [("NC_FILES".to_string(), r"D:\Cloud".to_string())].into(), kept: true });
    }

    /// A made-up Windows layout under `base`: what `sensitive_places` reads from the environment.
    pub(crate) fn fake_windows(base: &Path) -> Vec<(PathBuf, bool)> {
        let profile = base.join("Users").join("me");
        let env = |k: &str| {
            let p = match k {
                "SystemRoot" => base.join("Windows"),
                "ProgramFiles" => base.join("Program Files"),
                "ProgramFiles(x86)" => base.join("Program Files (x86)"),
                "ProgramData" => base.join("ProgramData"),
                "USERPROFILE" => profile.clone(),
                "APPDATA" => profile.join("AppData").join("Roaming"),
                "LOCALAPPDATA" => profile.join("AppData").join("Local"),
                _ => return None,
            };
            Some(p.to_string_lossy().into_owned())
        };
        sensitive_places(&env)
    }

    /// Every listed folder, a folder inside one (except the profile, whose own folders are the
    /// user's), and a folder holding one is refused; the user's own folders and other drives pass.
    /// Case, a `\\?\` spelling and a junction into one change nothing.
    #[test]
    fn folders_that_hold_windows_or_app_secrets_are_sensitive() {
        let base = std::env::temp_dir().join(format!("konak-sensitive-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let profile = base.join("Users").join("me");
        let roaming = profile.join("AppData").join("Roaming");
        std::fs::create_dir_all(&roaming).unwrap();
        std::fs::create_dir_all(profile.join("Documents")).unwrap();
        let link = profile.join("Documents").join("Link");
        let made = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&link).arg(&roaming).output().unwrap();
        let places = fake_windows(&base);
        let refused: Vec<PathBuf> = [
            base.join("Windows"),
            base.join("Windows").join("System32"),
            base.join("Program Files"),
            base.join("Program Files").join("App"),
            base.join("Program Files (x86)"),
            base.join("ProgramData").join("App"),
            profile.clone(),
            profile.join("AppData"),
            profile.join("AppData").join("LocalLow").join("App"),
            roaming.join("App"),
            profile.join("AppData").join("Local").join("Konak"),
            base.join("Users"),
        ]
        .into_iter()
        .chain([".ssh", ".gnupg", ".aws", ".azure", ".kube", ".docker"].iter().flat_map(|d| [profile.join(d), profile.join(d).join("keys")]))
        .collect();
        let got: Vec<_> = refused.iter().filter(|p| !sensitive_in(&p.to_string_lossy(), &places)).collect();
        let upper = sensitive_in(&roaming.join("App").to_string_lossy().to_uppercase(), &places);
        let verbatim = sensitive_in(&format!(r"\\?\{}", roaming.join("App").display()), &places);
        let through_link = sensitive_in(&link.join("App").to_string_lossy(), &places);
        let fine = [profile.join("Documents").join("Cloud"), base.join("D").join("Files"), profile.join("Pictures")];
        let passed: Vec<_> = fine.iter().filter(|p| sensitive_in(&p.to_string_lossy(), &places)).collect();
        let _ = std::fs::remove_dir(&link);
        let _ = std::fs::remove_dir_all(&base);
        assert!(made.status.success(), "{made:?}");
        assert!(got.is_empty(), "not refused: {got:?}");
        assert!(upper && verbatim && through_link, "case {upper}, verbatim {verbatim}, junction {through_link}");
        assert!(passed.is_empty(), "refused: {passed:?}");
    }

    /// The real places come from this PC's environment.
    #[test]
    fn this_pcs_secret_folders_are_sensitive() {
        let places = sensitive_places(&|k| std::env::var(k).ok());
        let var = |k: &str| PathBuf::from(std::env::var(k).unwrap());
        for p in [var("APPDATA").join("x"), var("LOCALAPPDATA"), var("USERPROFILE").join(".ssh"), var("SystemRoot"), var("ProgramFiles").join("x"), var("ProgramData")] {
            assert!(sensitive_in(&p.to_string_lossy(), &places), "{}", p.display());
        }
        assert!(!sensitive_in(&var("USERPROFILE").join("Documents").join("Cloud").to_string_lossy(), &places));
    }
}
