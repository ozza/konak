//! One frozen install record per installed app: the definition it was installed from, so later
//! catalog changes never silently change a running app. A record file is never overwritten by a
//! Konak that does not understand its format, and never replaced when it cannot be read.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::catalog::{AppDefinition, Manifest};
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
    #[serde(default)]
    pub lan_access: bool,
}

impl From<&Manifest> for Serve {
    fn from(m: &Manifest) -> Self {
        Serve { port: m.port(), https: m.https(), health_path: m.health_path().to_string(), secrets: m.secrets().to_vec(), lan_access: m.lan_access() }
    }
}

// Short-lived return value of `load`; boxing the record would only add an allocation per load.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, PartialEq)]
pub enum Loaded {
    Known(InstallRecord),
    /// `format` is the record layout format or, for a newer definition in a known layout, the
    /// definition format.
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
    InstallRecord { format: FORMAT, revision: Some(m.revision()), definition: m.clone(), storage_paths: BTreeMap::new() }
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

/// A Windows folder the sensitive rule is built from (`sensitive_places`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Known {
    Windows,
    ProgramFiles,
    ProgramFilesX86,
    ProgramData,
    Profile,
    RoamingAppData,
    LocalAppData,
}

/// Folders that hold Windows or app settings and secrets (`sensitive_places`).
#[derive(Clone, Debug, PartialEq)]
pub struct Sensitive {
    /// Refused themselves, with anything inside them and any folder holding them.
    places: Vec<PathBuf>,
    /// The folder of the user profiles: refused with any folder holding it, and so is every profile
    /// in it (`<users>\<name>`, this user's or another's) and each profile's app data and key folders
    /// (`PROFILE_SECRETS`) with anything inside them. A profile's other folders (Documents and the
    /// like) are the user's. `None` only for tests that opt out of the rule.
    users: Option<PathBuf>,
}

/// The folders of a profile that hold app settings and secrets, lower-case.
const PROFILE_SECRETS: [&str; 7] = ["appdata", ".ssh", ".gnupg", ".aws", ".azure", ".kube", ".docker"];

impl Sensitive {
    /// `folder` is one of the places, lies inside one, or holds one. Compared as Windows resolves
    /// the path (`settings::norm`: case, separators, `\\?\`, links and junctions).
    fn holds(&self, folder: &str) -> bool {
        use crate::settings::{inside, norm};
        let f = Path::new(folder);
        if self.places.iter().any(|p| inside(p, f) || inside(f, p)) {
            return true;
        }
        let Some(users) = &self.users else { return false };
        if inside(users, f) {
            return true;
        }
        let (f, users) = (norm(f), norm(users));
        let Some(rest) = f.strip_prefix(&format!("{users}\\")) else { return false };
        // `<name>` is a profile root; `<name>\<folder>\...` is refused when `<folder>` holds secrets.
        rest.split('\\').nth(1).is_none_or(|d| PROFILE_SECRETS.contains(&d))
    }
}

/// Whether `folder` holds Windows or app settings and secrets (`Sensitive::holds`) on this PC:
/// mounted into an app, its containers could read or change them. `None` when the folders cannot be
/// found at all (`sensitive_places`): the caller refuses then, as the rule cannot be checked.
pub fn sensitive_folder(folder: &str) -> Option<bool> {
    current_places().map(|s| s.holds(folder))
}

/// This PC's places (`locate`). A test thread may set others (`set_sensitive_places`); unset, it
/// gets this PC's too, so a test that forgets refuses its temporary folders (they lie in the local
/// app data) instead of passing without the rule.
fn current_places() -> Option<Sensitive> {
    #[cfg(test)]
    if let Some(set) = TEST_SENSITIVE_PLACES.with(|p| p.borrow().clone()) {
        return set;
    }
    sensitive_places(&locate)
}

/// The places from where `locate` finds each `Known` folder: the Windows folder, both `Program
/// Files`, `ProgramData`, the roaming and local app data (wherever they are), and the folder of the
/// profiles (the profile's parent). `None` when any of them is not found.
pub fn sensitive_places(locate: &dyn Fn(Known) -> Option<PathBuf>) -> Option<Sensitive> {
    use Known::*;
    let places = [Windows, ProgramFiles, ProgramFilesX86, ProgramData, RoamingAppData, LocalAppData].iter().map(|k| locate(*k)).collect::<Option<Vec<_>>>()?;
    let users = locate(Profile)?.parent()?.to_path_buf();
    Some(Sensitive { places, users: Some(users) })
}

/// Where Windows keeps `k`: its known-folder answer, else the environment variable of the same folder.
fn locate(k: Known) -> Option<PathBuf> {
    let var = match k {
        Known::Windows => "SystemRoot",
        Known::ProgramFiles => "ProgramFiles",
        Known::ProgramFilesX86 => "ProgramFiles(x86)",
        Known::ProgramData => "ProgramData",
        Known::Profile => "USERPROFILE",
        Known::RoamingAppData => "APPDATA",
        Known::LocalAppData => "LOCALAPPDATA",
    };
    known_folder(k).or_else(|| std::env::var_os(var).filter(|v| !v.is_empty()).map(PathBuf::from))
}

/// `SHGetKnownFolderPath` for `k` (the folder need not exist), `None` when Windows gives no answer.
fn known_folder(k: Known) -> Option<PathBuf> {
    use windows_sys::Win32::UI::Shell::*;
    let id = match k {
        Known::Windows => FOLDERID_Windows,
        Known::ProgramFiles => FOLDERID_ProgramFiles,
        Known::ProgramFilesX86 => FOLDERID_ProgramFilesX86,
        Known::ProgramData => FOLDERID_ProgramData,
        Known::Profile => FOLDERID_Profile,
        Known::RoamingAppData => FOLDERID_RoamingAppData,
        Known::LocalAppData => FOLDERID_LocalAppData,
    };
    let mut p: windows_sys::core::PWSTR = std::ptr::null_mut();
    // SAFETY: a valid folder id and out pointer; the current user (no token).
    let hr = unsafe { SHGetKnownFolderPath(&id, KF_FLAG_DONT_VERIFY as u32, std::ptr::null_mut(), &mut p) };
    let path = (hr >= 0 && !p.is_null()).then(|| {
        // SAFETY: Windows returned a NUL-terminated string.
        let len = (0..).take_while(|&i| unsafe { *p.add(i) } != 0).count();
        // SAFETY: `len` characters before the NUL.
        String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, len) })
    });
    // SAFETY: the buffer is freed whatever the answer, as the API asks.
    unsafe { windows_sys::Win32::System::Com::CoTaskMemFree(p.cast()) };
    path.filter(|s| !s.is_empty()).map(PathBuf::from)
}

#[cfg(test)]
thread_local! {
    /// The places `sensitive_folder` uses in this test thread when set (`Some`): `Some(None)` is
    /// "cannot be found". Unset, this PC's.
    static TEST_SENSITIVE_PLACES: std::cell::RefCell<Option<Option<Sensitive>>> = const { std::cell::RefCell::new(None) };
}

/// Sets the places `sensitive_folder` uses on the calling test thread (`None`: cannot be found).
#[cfg(test)]
pub(crate) fn set_sensitive_places(places: Option<Sensitive>) {
    TEST_SENSITIVE_PLACES.with(|p| *p.borrow_mut() = Some(places));
}

/// The Windows folder of each content entry: the one `saved` in the install record, else
/// `<content root>\<default name>`.
pub fn content_folders(paths: &Paths, m: &Manifest, saved: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    m.storage()
        .iter()
        .filter(|(_, s)| matches!(s, crate::catalog::Storage::Content { .. }))
        .map(|(var, _)| (var.clone(), saved.get(var).cloned().unwrap_or_else(|| default_content_folder(paths, m, var))))
        .collect()
}

/// `<content root>\<default name>`, or `<content root>\<default name>\<var lowercased>` when the app
/// has more than one content entry, so two entries never share a folder.
fn default_content_folder(paths: &Paths, m: &Manifest, var: &str) -> String {
    let app = paths.data.join(m.default_name());
    let several = m.storage().values().filter(|s| matches!(s, crate::catalog::Storage::Content { .. })).count() > 1;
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
    others.retain(|id| *id != m.id());
    let defaults = crate::catalog::all().iter().filter(|c| c.id() != m.id()).map(|c| paths.data.join(c.default_name()));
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
    let here = match load(paths, m.id()) {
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
            *folder = paths.data.join(format!("{}-{}", m.default_name(), var.to_lowercase())).to_string_lossy().into_owned();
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
    let libraries = m.storage().iter().filter_map(|(var, s)| match s {
        crate::catalog::Storage::Library { library, .. } => Some((var.clone(), paths.library(library)?.to_string_lossy().into_owned())),
        _ => None,
    });
    // A kept record is what the reinstall renders: only its own content entries get a folder (an
    // entry a newer revision added gets its default with the update that brings it, `keeping`).
    let (content, kept) = match load(paths, m.id()) {
        Ok(Loaded::Known(r)) => (content_folders(paths, &r.definition, &r.storage_paths), true),
        _ => (local_storage_paths(paths, m), false),
    };
    WizardFolders { folders: content.into_iter().chain(libraries).collect(), kept }
}

impl InstallRecord {
    /// This record with the content folders of `previous`, the app's record before it (an update
    /// never forgets where its content lives); a content entry `previous` lacks (a new revision
    /// added it) gets its default, beside a kept folder, never inside it (`folders_keeping`).
    /// The app's port stays `previous`'s too: an installed app never changes port.
    pub fn keeping(mut self, paths: &Paths, previous: &InstallRecord) -> InstallRecord {
        self.storage_paths = folders_keeping(paths, &self.definition, &previous.storage_paths);
        self.definition = self.definition.with_port(previous.definition.port());
        self
    }
}

pub const COMPOSE_BEGIN: &str = "KONAK-COMPOSE-BEGIN";
pub const COMPOSE_END: &str = "KONAK-COMPOSE-END";

/// The line `READ_COMPOSE_SH` prints the app's port on, before the compose markers.
pub const PORT_LINE: &str = "KONAK-PORT=";

/// Script that prints the app's port (`KONAK-PORT=<digits>`, empty when its `.env` has none; only
/// that one value of `.env`, never the rest) and then its compose file base64-encoded between two
/// marker lines, so stray output (wsl.exe or shell warnings) around it cannot end up in a record.
pub const READ_COMPOSE_SH: &str = r#"port=$(sed -En 's/^KONAK_PORT=([0-9]{1,5})$/\1/p' /var/lib/konak/apps/"$1"/.env 2>/dev/null | head -n 1)
echo "KONAK-PORT=$port"
echo KONAK-COMPOSE-BEGIN
base64 -w0 /var/lib/konak/apps/"$1"/compose.yml
echo
echo KONAK-COMPOSE-END
"#;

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

/// The port on `READ_COMPOSE_SH`'s port line, before the compose markers; `None` when that line is
/// missing, empty or not a number.
pub fn decode_port(text: &str) -> Option<u16> {
    text.lines().map(str::trim).take_while(|l| *l != COMPOSE_BEGIN).find_map(|l| l.strip_prefix(PORT_LINE)).and_then(|p| p.parse().ok())
}

/// Reads an installed app's compose file and the port its `.env` holds (`read_installed_compose`).
pub type ReadCompose<'a> = dyn Fn(&str) -> Result<(String, Option<u16>), String> + 'a;

/// Reads an installed app's compose file and the port its `.env` holds from Konak's distro
/// (`READ_COMPOSE_SH`, `decode_marked`, `decode_port`).
pub fn read_installed_compose(paths: &Paths, id: &str) -> Result<(String, Option<u16>), String> {
    let out = crate::shell::distro_script(&paths.distro, READ_COMPOSE_SH, &[id]);
    if out.ok {
        Ok((decode_marked(&out.text)?, decode_port(&out.text)))
    } else {
        Err(crate::shell::tail(&out.text, 3))
    }
}

/// The record for an app installed before records existed, on the `port` its `.env` holds. A compose
/// file equal to the catalog's (trailing whitespace aside) is that revision; anything else keeps the
/// installed compose and has no revision. `None` when the catalog no longer knows the app, or without
/// a port (`own_port`).
pub fn backfill(catalog: Option<&Manifest>, installed_compose: &str, port: Option<u16>) -> Option<InstallRecord> {
    let m = &catalog?.with_port(port.filter(|p| own_port(*p))?);
    if m.compose().trim_end() == installed_compose.trim_end() {
        return Some(from_catalog(m));
    }
    let definition = m.with_compose(installed_compose);
    Some(InstallRecord { format: FORMAT, revision: None, definition, storage_paths: BTreeMap::new() })
}

/// Gives every installed app that has no record one, from the compose file it runs. Creates only,
/// so a record that exists (or appears meanwhile) is never touched; failures leave the app without
/// a record, and the next start tries again.
pub fn backfill_all(paths: &Paths, read_compose: &ReadCompose) {
    let state = match crate::installer::State::try_load(paths) {
        Ok(s) => s,
        Err(e) => return crate::log(paths, &format!("record backfill: state unreadable: {e}")),
    };
    for app in &state.apps {
        let id = &app.id;
        let line = match load(paths, id) {
            Ok(Loaded::Missing) => Some(match read_compose(id) {
                Err(e) => format!("read failed: {e}"),
                Ok((compose, _)) if compose.trim().is_empty() => "read failed: empty compose".to_string(),
                Ok((_, port)) if !port.is_some_and(own_port) => "read failed: no port".to_string(),
                Ok((compose, port)) => match backfill(crate::catalog::get(id), &compose, port) {
                    None => "not in catalog".to_string(),
                    Some(rec) => match save_backfilled(paths, &rec) {
                        Ok(Backfilled::Written) => match rec.revision {
                            Some(n) => format!("record written revision {n}"),
                            None => "record written unknown".to_string(),
                        },
                        Ok(Backfilled::Existed) => "kept existing".to_string(),
                        Ok(Backfilled::PortHeld(why)) => format!("read failed: {why}"),
                        Err(e) => format!("save failed: {e}"),
                    },
                },
            }),
            // An app that already has a record needs no line, on every start; nor one whose record
            // cannot be read (its loader logs why, once).
            Ok(_) | Err(_) => None,
        };
        if let Some(line) = line {
            crate::log(paths, &format!("record backfill {id}: {line}"));
        }
    }
}

/// What `save_backfilled` did.
#[derive(Debug, PartialEq)]
pub enum Backfilled {
    Written,
    /// A record appeared meanwhile; it is kept.
    Existed,
    /// Nothing written: another app holds the port (`port <p> held by <who>`).
    PortHeld(String),
}

/// `save_new` for a backfilled record, under the port-lease lock (`apps::PORT_RESERVED`), so no two
/// record files ever hold one port: refused when another record file, or the lease of an install or
/// restore that runs, holds the record's port. The app then stays without a record, as when its
/// compose cannot be read.
pub fn save_backfilled(paths: &Paths, rec: &InstallRecord) -> Result<Backfilled, String> {
    let reserved = crate::apps::PORT_RESERVED.lock().unwrap_or_else(|e| e.into_inner());
    let (id, port) = (rec.definition.id(), rec.definition.port());
    if let Some((other, _)) = ports_in_use(paths).into_iter().find(|(i, p)| *p == port && i != id) {
        return Ok(Backfilled::PortHeld(format!("port {port} held by {other}")));
    }
    if reserved.contains(&port) {
        return Ok(Backfilled::PortHeld(format!("port {port} held by an install or restore that runs")));
    }
    Ok(if save_new(paths, rec)? { Backfilled::Written } else { Backfilled::Existed })
}

/// Whether `port` is one Konak may give an app (`catalog::PORT_RANGE`; 0 is none).
pub fn has_port(port: u16) -> bool {
    crate::catalog::PORT_RANGE.contains(&port)
}

/// Whether `port` can be an app's own port, the one its record or `.env` holds: any but 0 (none).
/// The block (`has_port`) applies only when Konak assigns a port: an install made before
/// 2026-11-27 runs on a port of the old 47100-47199 block and keeps it.
pub fn own_port(port: u16) -> bool {
    port != 0
}

/// (app id, port) of every record file, installed or kept; a record without a port is left out.
/// Read leniently (`definition.port` of any format), so a record this Konak cannot use still holds
/// its port.
pub fn ports_in_use(paths: &Paths) -> Vec<(String, u16)> {
    let Ok(dir) = std::fs::read_dir(paths.records_dir()) else { return vec![] };
    dir.flatten()
        .filter_map(|e| {
            let id = e.file_name().to_str()?.strip_suffix(".json")?.to_string();
            if !crate::catalog::valid_label(&id) {
                return None;
            }
            let value: serde_json::Value = serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok()?;
            let port = u16::try_from(value.get("definition")?.get("port")?.as_u64()?).ok().filter(|p| *p != 0)?;
            Some((id, port))
        })
        .collect()
}

/// The serve part of a record `load` cannot use, read leniently from its `definition` (as a newer
/// record's is); None when the file or its JSON cannot be read.
pub(crate) fn serve_lenient(paths: &Paths, id: &str) -> Option<Serve> {
    let value: serde_json::Value = serde_json::from_slice(&std::fs::read(file(paths, id).ok()?).ok()?).ok()?;
    serde_json::from_value(value.get("definition")?.clone()).ok()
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
        return Ok(Loaded::Newer { format: u32::try_from(format).unwrap_or(u32::MAX), serve });
    }
    if legacy(format) {
        let secrets = value.get("definition").and_then(|d| d.get("secrets")).cloned().and_then(|s| serde_json::from_value(s).ok()).unwrap_or_default();
        return Ok(Loaded::Legacy { format: u32::try_from(format).unwrap_or(u32::MAX), secrets });
    }
    // A definition of a newer format may carry what this Konak cannot read: served, never rewritten.
    let def_format = value.get("definition").map_or(1, crate::catalog::definition_format);
    if def_format > u64::from(crate::catalog::FORMAT) {
        let serve = value
            .get("definition")
            .cloned()
            .and_then(|d| serde_json::from_value::<Serve>(d).ok())
            .ok_or_else(|| unreadable(paths, id, "newer definition without a readable serve part"))?;
        return Ok(Loaded::Newer { format: u32::try_from(def_format).unwrap_or(u32::MAX), serve });
    }
    let rec = decode(value).map_err(|e| unreadable(paths, id, &e))?;
    Ok(Loaded::Known(rec))
}

/// Whether `backfill_all` has anything to do: an installed app without a record. Reads files only
/// (no distro call), so the start can skip the run guard when nothing needs it.
pub fn backfill_due(paths: &Paths) -> bool {
    crate::installer::State::load(paths).apps.iter().any(|a| matches!(load(paths, &a.id), Ok(Loaded::Missing)))
}

/// Logs why a record is unreadable once per process, record and reason; the supervisor tick, the
/// app list and the redactor load records again and again, and the log has no rotation.
fn unreadable(paths: &Paths, id: &str, why: &str) -> String {
    static LOGGED: std::sync::Mutex<Vec<(PathBuf, String, String)>> = std::sync::Mutex::new(Vec::new());
    let key = (paths.home.clone(), id.to_string(), why.to_string());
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
    let path = file(paths, rec.definition.id())?;
    match load(paths, rec.definition.id())? {
        Loaded::Newer { .. } => return Err("record_newer".into()),
        // A legacy record is replaced too (a restore into the new layout), kept as `.prev`.
        // Written whole (a temp file renamed), so a crash never leaves a cut `.prev`.
        Loaded::Known(_) | Loaded::Legacy { .. } => {
            let old = std::fs::read(&path).map_err(|e| e.to_string())?;
            write_atomic(&prev_file(&path), &old).map_err(|e| e.to_string())?;
        }
        Loaded::Missing => {}
    }
    write_atomic(&path, &encode(rec)?).map_err(|e| e.to_string())
}

/// Writes only when no file exists. The content goes to a temp file first, then a hard link
/// creates the target, which fails when the target exists, so a concurrent writer is never replaced.
pub fn save_new(paths: &Paths, rec: &InstallRecord) -> Result<bool, String> {
    let path = file(paths, rec.definition.id())?;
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

/// Removes the temp files a save (`save`, `save_new`, `.prev`) or the install key's creation
/// (`backup::install_key`) leaves when Konak ends between the write and its rename or link:
/// `<name>.new<pid>-<n>` and `<name>.tmp<pid>-<n>` of another process. Only the window process
/// writes them; called at its start.
pub fn sweep_temp_files(paths: &Paths) {
    let own = std::process::id().to_string();
    let temp = |name: &str| -> bool {
        let Some((_, ext)) = name.rsplit_once('.') else { return false };
        let Some(rest) = ext.strip_prefix("new").or_else(|| ext.strip_prefix("tmp")) else { return false };
        let Some((pid, n)) = rest.split_once('-') else { return false };
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        digits(pid) && digits(n) && pid != own
    };
    let sweep = |dir: &Path, wanted: &dyn Fn(&str) -> bool| {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if wanted(&name) && e.file_type().is_ok_and(|t| t.is_file()) {
                match std::fs::remove_file(e.path()) {
                    Ok(()) => crate::log(paths, &format!("removed {name}, a temp file an earlier run left")),
                    Err(err) => crate::log(paths, &format!("cannot remove {name}, a temp file an earlier run left: {err}")),
                }
            }
        }
    };
    sweep(&paths.records_dir(), &|n| temp(n));
    sweep(&paths.home, &|n| n.starts_with("install-key.") && temp(n));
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
        crate::catalog::all()[0].id().to_string()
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
        r.definition.definition_mut().claimed_env.insert("A".into(), "1".into());
        r.definition.definition_mut().post_rename = Some("true".into());
        r.definition.definition_mut().from = Some(1);
        r.definition.definition_mut().migration_probe = Some("true".into());
        r.definition.definition_mut().runs_as = Some((1, 1));
        r.definition.definition_mut().after_state_rewind = Some("true".into());
        r.definition.definition_mut().port = 17100;
        r.definition.definition_mut().lan_access = true;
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
                "lan_access",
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

    /// Real install records of format 1, captured on the clean-PC VM (see testdata/records/format1);
    /// shared by every test that reads them.
    pub(crate) const FORMAT1_FIXTURES: [(&str, &str); 4] = [
        ("jellyfin", include_str!("testdata/records/format1/jellyfin.json")),
        ("nextcloud", include_str!("testdata/records/format1/nextcloud.json")),
        ("immich", include_str!("testdata/records/format1/immich.json")),
        ("forgejo", include_str!("testdata/records/format1/forgejo.json")),
    ];

    /// A real format-1 record of the app `id()` names.
    const FORMAT1: &str = FORMAT1_FIXTURES[0].1;

    /// `FORMAT1_FIXTURES` lists every record in testdata/records/format1, and `FORMAT1` is the one of
    /// the app `id()` names.
    #[test]
    fn the_format_1_fixture_list_is_the_folder() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/testdata/records/format1");
        let mut files: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(".json")).collect();
        files.sort();
        let mut listed: Vec<String> = FORMAT1_FIXTURES.iter().map(|(id, _)| format!("{id}.json")).collect();
        listed.sort();
        assert_eq!(files, listed);
        assert_eq!(FORMAT1_FIXTURES[0].0, id());
    }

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
        old.definition.definition_mut().storage.insert("FILES".into(), Storage::Content { owner: 33, mode: "0770".into() });
        old.storage_paths.insert("FILES".into(), r"D:\Files".into());
        let mut newer = old.definition.clone();
        newer.definition_mut().storage.insert("UPLOADS".into(), Storage::Content { owner: 33, mode: "0770".into() });
        old.definition.definition_mut().port = 17123;
        let kept = from_catalog(&newer).keeping(&paths, &old);
        let _ = std::fs::remove_dir_all(&paths.home);
        // An update never changes the app's port.
        assert_eq!(kept.definition.port(), 17123);
        let uploads = paths.data.join(newer.default_name()).join("uploads").to_string_lossy().into_owned();
        assert_eq!(kept.storage_paths, [("FILES".to_string(), r"D:\Files".to_string()), ("UPLOADS".to_string(), uploads)].into_iter().collect());
    }

    /// From the default layout: the app's single content entry kept its default `<data>\<app>`; an
    /// entry a later revision adds goes to the sibling `<data>\<app>-<var>`, never inside it.
    #[test]
    fn keeping_puts_a_new_entry_beside_the_single_entry_default() {
        use crate::catalog::Storage;
        let paths = temp_paths("rec-keeping-default");
        let mut old_def = rec(1).definition;
        old_def.definition_mut().storage.insert("FILES".into(), Storage::Content { owner: 33, mode: "0770".into() });
        let old = from_catalog(&old_def).keeping(&paths, &InstallRecord { storage_paths: BTreeMap::new(), ..rec(1) });
        let app = paths.data.join(old_def.default_name());
        assert_eq!(old.storage_paths["FILES"], app.to_string_lossy(), "the single-entry default");
        let mut newer = old_def.clone();
        newer.definition_mut().storage.insert("UPLOADS".into(), Storage::Content { owner: 33, mode: "0770".into() });
        let kept = from_catalog(&newer).keeping(&paths, &old);
        let _ = std::fs::remove_dir_all(&paths.home);
        let sibling = paths.data.join(format!("{}-uploads", newer.default_name())).to_string_lossy().into_owned();
        assert_eq!(kept.storage_paths, [("FILES".to_string(), app.to_string_lossy().into_owned()), ("UPLOADS".to_string(), sibling)].into_iter().collect());
    }

    /// The folders of a newer definition restored over a kept record follow the same rule: an entry
    /// the record lacks never lands inside the single-entry default the record kept.
    #[test]
    fn local_storage_paths_put_a_new_entry_beside_the_kept_default() {
        use crate::catalog::Storage;
        let paths = temp_paths("rec-local-sibling");
        let mut old_def = rec(1).definition;
        old_def.definition_mut().storage.insert("FILES".into(), Storage::Content { owner: 33, mode: "0770".into() });
        let old = from_catalog(&old_def).keeping(&paths, &InstallRecord { storage_paths: BTreeMap::new(), ..rec(1) });
        save(&paths, &old).unwrap();
        let mut newer = old_def.clone();
        newer.definition_mut().storage.insert("UPLOADS".into(), Storage::Content { owner: 33, mode: "0770".into() });
        let local = local_storage_paths(&paths, &newer);
        let _ = std::fs::remove_dir_all(&paths.home);
        let app = paths.data.join(old_def.default_name()).to_string_lossy().into_owned();
        let sibling = paths.data.join(format!("{}-uploads", newer.default_name())).to_string_lossy().into_owned();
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
        let id = crate::catalog::all()[0].id().to_string();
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

    /// A record whose definition has a newer format (and a field this Konak does not know) is served
    /// and never rewritten, like a record of a newer layout.
    #[test]
    fn a_definition_of_a_newer_format_loads_as_newer() {
        let paths = temp_paths("rec-def-newer");
        std::fs::create_dir_all(paths.records_dir()).unwrap();
        let json = format!(r#"{{"format":{FORMAT},"revision":7,"definition":{{"format":2,"port":17105,"https":true,"health_path":"/x","secrets":["A"],"future":1}}}}"#);
        std::fs::write(path(&paths), &json).unwrap();
        match load(&paths, &id()).unwrap() {
            Loaded::Newer { format, serve } => {
                assert_eq!(format, 2);
                assert_eq!(serve.port, 17105);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(std::fs::read_to_string(path(&paths)).unwrap(), json);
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
        let st = crate::installer::State { done: true, apps, ..crate::installer::State::default() };
        st.save(paths);
    }

    #[test]
    fn backfill_equal_compose_is_revision_1() {
        let m = &crate::catalog::all()[0];
        let r = backfill(Some(m), &format!("{}

", m.compose()), Some(17150)).unwrap();
        assert_eq!(r, from_catalog(&m.with_port(17150)));
    }

    #[test]
    fn backfill_changed_compose_is_unknown_and_keeps_installed_compose() {
        let m = &crate::catalog::all()[0];
        let r = backfill(Some(m), "services: {}
", Some(17150)).unwrap();
        assert_eq!(r.revision, None);
        assert_eq!(r.definition.compose(), "services: {}
");
        let mut expected = m.with_port(17150);
        expected.definition_mut().compose = "services: {}
".into();
        assert_eq!(r.definition, expected);
    }

    #[test]
    fn backfill_unknown_app_is_none() {
        assert_eq!(backfill(None, "x", Some(17150)), None);
    }

    /// The port the app runs on comes from its `.env`; without one in the block there is no record
    /// (the app would be rendered on a port nobody assigned).
    #[test]
    fn backfill_keeps_the_installed_port_and_needs_one() {
        let m = &crate::catalog::all()[0];
        assert_eq!(backfill(Some(m), m.compose(), Some(17123)).map(|r| r.definition.port()), Some(17123));
        // An install made before 2026-11-27 runs on a port of the old 47100-47199 block: kept.
        assert_eq!(backfill(Some(m), m.compose(), Some(47150)).map(|r| r.definition.port()), Some(47150));
        for port in [None, Some(0)] {
            assert_eq!(backfill(Some(m), m.compose(), port), None, "{port:?}");
        }
    }

    /// The start's backfill gives an app on an old-block port its record on that port.
    #[test]
    fn backfill_all_keeps_an_old_block_port() {
        let paths = temp_paths("rec-backfill-old-block");
        let id = id();
        installed(&paths, &[&id]);
        let compose = crate::catalog::all()[0].compose().to_string();
        backfill_all(&paths, &|_| Ok((compose.clone(), Some(47101))));
        let rec = load(&paths, &id);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(rec, Ok(Loaded::Known(from_catalog(&crate::catalog::all()[0].with_port(47101)))));
    }

    /// `KONAK-PORT=<port>`, printed before the compose markers, is read; stray output around it is not.
    #[test]
    fn decode_port_reads_the_port_line_only() {
        let text = format!("wsl: warning
KONAK-PORT=17150
{}", marked("a: 1
"));
        assert_eq!(decode_port(&text), Some(17150));
        assert_eq!(decode_marked(&text), Ok("a: 1
".to_string()), "the compose still decodes");
        assert_eq!(decode_port(&format!("KONAK-PORT=
{}", marked("a: 1
"))), None, "no KONAK_PORT in .env");
        assert_eq!(decode_port(&format!("KONAK-PORT=x17150
KONAK-PORT 17151
{}", marked("a: 1
"))), None);
        assert_eq!(decode_port(&format!("{}KONAK-PORT=17152
", marked("a: 1
"))), None, "a line after the markers is not the script's");
        assert_eq!(decode_port("no port"), None);
    }

    /// `READ_COMPOSE_SH` in Git's bash, over a folder laid out like the distro's: the port line and the
    /// compose, never another line of `.env`; an empty port line without a number in `.env`.
    #[test]
    fn the_read_script_prints_the_port_and_nothing_else_of_env() {
        use crate::restore::script_tests::{git_bash, run, slash};
        let Some(bash) = git_bash() else { return };
        let paths = temp_paths("rec-read-script");
        let app = paths.home.join("apps").join("demo");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join("compose.yml"), "services: {}
").unwrap();
        let script = READ_COMPOSE_SH.replace("/var/lib/konak/apps", &slash(&paths.home.join("apps")));
        let read = |env: Option<&str>| {
            match env {
                Some(e) => std::fs::write(app.join(".env"), e).unwrap(),
                None => {
                    let _ = std::fs::remove_file(app.join(".env"));
                }
            }
            let (code, text) = run(&bash, &paths.home, &script, &["demo"], &[], b"");
            assert_eq!(code, 0, "{text}");
            text
        };
        let full = read(Some("DB_PASSWORD=s3cret-value
KONAK_PORT=17150
KONAK_PORT_OLD=17151
KONAK_URL=http://x.local
"));
        let odd = read(Some("KONAK_PORT=17150; rm -rf /
KONAK_PORT=
"));
        let missing = read(None);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(!full.contains("s3cret") && !full.contains("17151") && !full.contains("x.local"), "{full}");
        assert_eq!((decode_port(&full), decode_marked(&full)), (Some(17150), Ok("services: {}
".to_string())));
        assert!(!odd.contains("rm -rf"), "{odd}");
        assert_eq!(decode_port(&odd), None);
        assert_eq!((decode_port(&missing), decode_marked(&missing)), (None, Ok("services: {}
".to_string())));
    }

    /// The port of every record file, installed or kept (any format that names one); none for a record
    /// without one, a `.prev` file or a file that is no record.
    #[test]
    fn ports_in_use_lists_every_record_with_a_port() {
        let paths = temp_paths("rec-ports-in-use");
        let none = ports_in_use(&paths);
        let mut a = from_catalog(&crate::catalog::get("jellyfin").unwrap().with_port(17101));
        save(&paths, &a).unwrap();
        a.definition.definition_mut().port = 17105;
        save(&paths, &a).unwrap();
        save(&paths, &from_catalog(&crate::catalog::get("nextcloud").unwrap().with_port(17102))).unwrap();
        save(&paths, &from_catalog(crate::catalog::get("immich").unwrap())).unwrap();
        std::fs::write(paths.records_dir().join("vaultwarden.json"), format!(r#"{{"format":{},"definition":{{"port":17103,"health_path":"/"}}}}"#, FORMAT + 1)).unwrap();
        std::fs::write(paths.records_dir().join("notes.txt"), "17104").unwrap();
        let mut got = ports_in_use(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        got.sort();
        assert!(none.is_empty());
        assert_eq!(got, [("jellyfin".to_string(), 17105), ("nextcloud".to_string(), 17102), ("vaultwarden".to_string(), 17103)]);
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
        backfill_all(&paths, &|_| Ok(("other".into(), Some(17150))));
        assert_eq!(load(&paths, &id), Ok(Loaded::Known(rec(9))));
    }

    #[test]
    fn backfill_all_writes_a_record_for_a_missing_one() {
        let paths = temp_paths("rec-backfill-write");
        let id = id();
        installed(&paths, &[&id]);
        let compose = crate::catalog::all()[0].compose().to_string();
        backfill_all(&paths, &|_| Ok((compose.clone(), Some(17150))));
        assert_eq!(load(&paths, &id), Ok(Loaded::Known(from_catalog(&crate::catalog::all()[0].with_port(17150)))));
    }

    /// The `.env`'s port is another record's (a kept app's, or one a later install got while this app
    /// had no record): no record, so no two record files hold one port; the next start tries again.
    #[test]
    fn backfill_all_writes_no_record_on_a_port_another_record_holds() {
        let paths = temp_paths("rec-backfill-port-held");
        let id = id();
        installed(&paths, &[&id]);
        let mut other = crate::catalog::get("nextcloud").unwrap().with_port(17150);
        other.definition_mut().id = "other-app".into();
        save(&paths, &from_catalog(&other)).unwrap();
        let compose = crate::catalog::all()[0].compose().to_string();
        backfill_all(&paths, &|_| Ok((compose.clone(), Some(17150))));
        let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
        let left = load(&paths, &id);
        let in_use = ports_in_use(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(left, Ok(Loaded::Missing));
        assert_eq!(in_use, [("other-app".to_string(), 17150)]);
        assert!(log.contains("read failed: port 17150 held by other-app"), "{log}");
    }

    /// An `.env` without a port: no record, as when the compose cannot be read; the next start tries again.
    #[test]
    fn backfill_all_leaves_app_missing_without_a_port() {
        let paths = temp_paths("rec-backfill-no-port");
        let id = id();
        installed(&paths, &[&id]);
        let compose = crate::catalog::all()[0].compose().to_string();
        backfill_all(&paths, &|_| Ok((compose.clone(), None)));
        let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
        let left = load(&paths, &id);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(left, Ok(Loaded::Missing));
        assert!(log.contains("read failed: no port"), "{log}");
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

    /// Item 45.16 (M16): markers and base64 lines padded with spaces or tabs, and a base64 body split
    /// over lines (as a console relay may wrap it), still decode to the compose file.
    #[test]
    fn marked_compose_with_padded_lines_decodes() {
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode("services:\n  app: {}\n");
        let (head, tail) = b64.split_at(8);
        let text = format!("  {COMPOSE_BEGIN} \r\n\t{head}  \r\n {tail}\t\n   {COMPOSE_END}  \n");
        assert_eq!(decode_marked(&text), Ok("services:\n  app: {}\n".to_string()));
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
        backfill_all(&paths, &|_| Ok(("  
".into(), Some(17150))));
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
        assert_eq!(content, WizardFolders { folders: [("NC_FILES".to_string(), folder(paths.data.join(nextcloud.default_name())))].into(), kept: false });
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
        newer.definition_mut().storage.insert("UPLOADS".into(), crate::catalog::Storage::Content { owner: 33, mode: "0770".into() });
        let mut rec = from_catalog(crate::catalog::get("nextcloud").unwrap());
        rec.storage_paths = [("NC_FILES".to_string(), r"D:\Cloud".to_string())].into();
        save(&paths, &rec).unwrap();
        let kept = wizard_folders(&paths, &newer);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(kept, WizardFolders { folders: [("NC_FILES".to_string(), r"D:\Cloud".to_string())].into(), kept: true });
    }

    /// A made-up Windows layout under `base`, as a locator finds it (`sensitive_places`).
    pub(crate) fn fake_windows(base: &Path) -> Option<Sensitive> {
        let profile = base.join("Users").join("me");
        sensitive_places(&|k| {
            Some(match k {
                Known::Windows => base.join("Windows"),
                Known::ProgramFiles => base.join("Program Files"),
                Known::ProgramFilesX86 => base.join("Program Files (x86)"),
                Known::ProgramData => base.join("ProgramData"),
                Known::Profile => profile.clone(),
                Known::RoamingAppData => profile.join("AppData").join("Roaming"),
                Known::LocalAppData => profile.join("AppData").join("Local"),
            })
        })
    }

    /// For a test whose folders lie in the real local app data (every temporary folder): the
    /// sensitive rule is off on this thread.
    pub(crate) fn no_sensitive_folders() {
        set_sensitive_places(Some(Sensitive { places: vec![], users: None }));
    }

    /// Every listed folder, a folder inside one, a folder holding one, and every profile root with
    /// its app data and key folders (this user's or another's) is refused; the user's own folders
    /// and other drives pass. Case, a `\\?\` spelling and a junction into one change nothing.
    #[test]
    fn folders_that_hold_windows_or_app_secrets_are_sensitive() {
        let base = std::env::temp_dir().join(format!("konak-sensitive-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let profile = base.join("Users").join("me");
        let other = base.join("Users").join("Other");
        let roaming = profile.join("AppData").join("Roaming");
        std::fs::create_dir_all(&roaming).unwrap();
        std::fs::create_dir_all(profile.join("Documents")).unwrap();
        let link = profile.join("Documents").join("Link");
        let made = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&link).arg(&roaming).output().unwrap();
        let s = fake_windows(&base).unwrap();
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
            base.clone(),
            other.clone(),
            other.join("AppData").join("Roaming"),
            base.join("Users").join("Public"),
        ]
        .into_iter()
        .chain([".ssh", ".gnupg", ".aws", ".azure", ".kube", ".docker"].iter().flat_map(|d| [profile.join(d), profile.join(d).join("keys"), other.join(d)]))
        .collect();
        let got: Vec<_> = refused.iter().filter(|p| !s.holds(&p.to_string_lossy())).collect();
        let upper = s.holds(&roaming.join("App").to_string_lossy().to_uppercase());
        let verbatim = s.holds(&format!(r"\\?\{}", roaming.join("App").display()));
        let through_link = s.holds(&link.join("App").to_string_lossy());
        let fine = [profile.join("Documents").join("Cloud"), base.join("D").join("Files"), profile.join("Pictures"), other.join("Documents")];
        let passed: Vec<_> = fine.iter().filter(|p| s.holds(&p.to_string_lossy())).collect();
        let _ = std::fs::remove_dir(&link);
        let _ = std::fs::remove_dir_all(&base);
        assert!(made.status.success(), "{made:?}");
        assert!(got.is_empty(), "not refused: {got:?}");
        assert!(upper && verbatim && through_link, "case {upper}, verbatim {verbatim}, junction {through_link}");
        assert!(passed.is_empty(), "refused: {passed:?}");
    }

    /// A folder the locator cannot find leaves no list: the rule cannot be checked.
    #[test]
    fn no_list_when_a_folder_cannot_be_found() {
        let base = PathBuf::from(r"D:\fake");
        for missing in [Known::Windows, Known::Profile, Known::LocalAppData] {
            assert_eq!(sensitive_places(&|k| (k != missing).then(|| base.join(format!("{k:?}")))), None, "{missing:?}");
        }
        set_sensitive_places(None);
        assert_eq!(sensitive_folder(r"D:\Files"), None);
    }

    /// The real locator on this PC finds every folder, Windows' known-folder answer matches the
    /// environment, and `sensitive_folder` (no test list set) refuses this PC's secret folders.
    #[test]
    fn this_pcs_secret_folders_are_sensitive() {
        let var = |k: &str| PathBuf::from(std::env::var(k).unwrap());
        let s = sensitive_places(&locate).expect("this PC's folders");
        assert!(!s.places.is_empty());
        assert!(s.places.iter().any(|p| crate::settings::norm(p) == crate::settings::norm(&var("APPDATA"))), "{s:?}");
        assert_eq!(known_folder(Known::Profile).map(|p| crate::settings::norm(&p)), Some(crate::settings::norm(&var("USERPROFILE"))));
        assert!(s.holds(&var("USERPROFILE").join("AppData").to_string_lossy()));
        for p in [var("APPDATA").join("x"), var("LOCALAPPDATA"), var("USERPROFILE").join(".ssh"), var("SystemRoot"), var("ProgramFiles").join("x"), var("ProgramData"), var("USERPROFILE")] {
            assert_eq!(sensitive_folder(&p.to_string_lossy()), Some(true), "{}", p.display());
        }
        assert_eq!(sensitive_folder(&var("USERPROFILE").join("Documents").join("Cloud").to_string_lossy()), Some(false));
    }

    /// A format-3 record, read and written again, gives the JSON it gave when its pin was written
    /// (`testdata/manifest-json/records/<id>.json`, never regenerated).
    #[test]
    fn format3_records_serialize_as_their_pins() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/testdata");
        let mut pinned = 0;
        for entry in std::fs::read_dir(root.join("manifest-json/records")).unwrap() {
            let pin = entry.unwrap().path();
            let fixture = root.join("records/format3").join(pin.file_name().unwrap());
            let value: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&fixture).unwrap()).unwrap();
            let rec = decode(value.clone()).unwrap_or_else(|e| panic!("{}: {e}", fixture.display()));
            assert_eq!(serde_json::to_string(&rec).unwrap(), std::fs::read_to_string(&pin).unwrap(), "{}", pin.display());
            // A field this Konak does not know, in a definition of a known format, is still refused.
            let mut extra = value;
            extra["definition"]["future"] = 1.into();
            assert!(decode(extra).is_err_and(|e| e.starts_with("unknown field `future`")), "{}", fixture.display());
            pinned += 1;
        }
        assert!(pinned > 0);
    }

    /// Records written before the catalog folder existed still read and still match the catalog (an app that
    /// left the catalog only has to read and validate).
    #[test]
    fn format3_records_from_before_the_catalog_folder_still_match() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/testdata/records/format3");
        for entry in std::fs::read_dir(&dir).unwrap() {
            let file = entry.unwrap().path();
            if file.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let value: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
            let rec = decode(value).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
            crate::catalog::validate(&rec.definition).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
            // An app that left the catalog keeps its fixture; there is no definition to equal.
            if crate::catalog::departed(rec.definition.id()) {
                assert_eq!(file.file_stem().and_then(|n| n.to_str()), Some(rec.definition.id()), "file name is the app id");
                continue;
            }
            // The fixture's own revision: a later revision of the app is a definition of its own.
            let current = crate::catalog::definition(rec.definition.id(), rec.definition.revision()).unwrap_or_else(|| panic!("{}: revision not in the catalog", file.display()));
            assert!(crate::catalog::same_definition(current, &rec.definition), "{}", file.display());
            assert_eq!(file.file_stem().and_then(|n| n.to_str()), Some(rec.definition.id()), "file name is the app id");
            assert_eq!(rec.revision, Some(rec.definition.revision()), "{}", file.display());
        }
    }

    /// The unreadable-record line is logged once per record and reason: a record that turns
    /// unreadable for another reason gets its own line, the same reason none again.
    #[test]
    fn an_unreadable_record_is_logged_once_per_reason() {
        let paths = temp_paths("rec-unreadable-reasons");
        std::fs::create_dir_all(paths.records_dir()).unwrap();
        std::fs::write(path(&paths), "not json").unwrap();
        let _ = load(&paths, &id());
        let _ = load(&paths, &id());
        std::fs::write(path(&paths), r#"{"definition":{}}"#).unwrap();
        let _ = load(&paths, &id());
        let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&paths.home);
        let lines: Vec<&str> = log.lines().filter(|l| l.contains("unreadable")).collect();
        assert_eq!(lines.len(), 2, "{log}");
        assert!(lines[1].contains("no format"), "{log}");
    }

    /// A format above `u32::MAX` is not cut to its low bits (which could read as a known format).
    #[test]
    fn a_huge_record_format_is_not_truncated() {
        let paths = temp_paths("rec-huge-format");
        std::fs::create_dir_all(paths.records_dir()).unwrap();
        let huge = (1u64 << 32) + u64::from(FORMAT);
        std::fs::write(path(&paths), format!(r#"{{"format":{huge},"definition":{{"port":17150,"health_path":"/"}}}}"#)).unwrap();
        let got = load(&paths, &id());
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(matches!(got, Ok(Loaded::Newer { format: u32::MAX, .. })), "{got:?}");
    }

    /// `save` keeps the record it replaces as `.prev`, written whole (a temp file renamed), and
    /// leaves no temp file behind.
    #[test]
    fn save_keeps_the_replaced_record_as_prev() {
        let paths = temp_paths("rec-prev-atomic");
        save(&paths, &rec(1)).unwrap();
        let first = std::fs::read(path(&paths)).unwrap();
        save(&paths, &rec(2)).unwrap();
        let prev = std::fs::read(prev_file(&path(&paths))).unwrap();
        let mut names: Vec<String> = std::fs::read_dir(paths.records_dir()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        let _ = std::fs::remove_dir_all(&paths.home);
        names.sort();
        assert_eq!(prev, first);
        assert_eq!(names, [format!("{}.json", id()), format!("{}.json.prev", id())]);
    }

    /// Audit X11 (41.2 pin): the `.prev` is written whole under a temporary name and renamed into
    /// place, never written over in place (`fs::copy`): a file the old `.prev` is linked to keeps
    /// its content, as a reader holding the old `.prev` would.
    #[test]
    fn the_prev_record_is_replaced_not_written_over() {
        let paths = temp_paths("rec-prev-replaced");
        save(&paths, &rec(1)).unwrap();
        save(&paths, &rec(2)).unwrap();
        let prev = prev_file(&path(&paths));
        let before = std::fs::read(&prev).unwrap();
        let witness = paths.home.join("witness");
        std::fs::hard_link(&prev, &witness).unwrap();
        save(&paths, &rec(3)).unwrap();
        let (witnessed, now) = (std::fs::read(&witness).unwrap(), std::fs::read(&prev).unwrap());
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(witnessed, before, "the old .prev was written over in place");
        assert_ne!(now, before);
    }

    /// An unreadable record is logged once by its loader with the reason; the backfill at each start
    /// adds no line of its own for it.
    #[test]
    fn backfill_all_adds_no_line_for_an_unreadable_record() {
        let paths = temp_paths("rec-backfill-unreadable");
        let id = id();
        installed(&paths, &[&id]);
        std::fs::create_dir_all(paths.records_dir()).unwrap();
        std::fs::write(path(&paths), "not json").unwrap();
        backfill_all(&paths, &|_| Err("not asked".into()));
        backfill_all(&paths, &|_| Err("not asked".into()));
        let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(!log.contains("kept existing"), "{log}");
        assert_eq!(log.matches("unreadable").count(), 1, "{log}");
    }

    /// Item 45.14 (T5-a): a record of a newer Konak, one of the layout before storage roles and an
    /// unreadable one are each left as they are: the installed compose is not read, nothing is
    /// written, and the backfill logs no line of its own.
    #[test]
    fn backfill_all_leaves_a_newer_legacy_or_unreadable_record_untouched() {
        let newer = format!(r#"{{"format":{},"definition":{{"port":17101,"health_path":"/"}}}}"#, FORMAT + 1);
        let legacy = r#"{"format":2,"revision":1,"definition":{"id":"jellyfin","port":17101,"health_path":"/health","secrets":["A"],"mounts":{"MEDIA_DIR":"media"}}}"#;
        for (what, text) in [("newer", newer.as_str()), ("legacy", legacy), ("unreadable", "not json")] {
            let paths = temp_paths(&format!("rec-backfill-keep-{what}"));
            installed(&paths, &[&id()]);
            std::fs::create_dir_all(paths.records_dir()).unwrap();
            std::fs::write(path(&paths), text).unwrap();
            let asked = std::cell::Cell::new(false);
            let compose = crate::catalog::all()[0].compose().to_string();
            backfill_all(&paths, &|_| {
                asked.set(true);
                Ok((compose.clone(), Some(17150)))
            });
            let after = std::fs::read_to_string(path(&paths)).unwrap();
            let files = std::fs::read_dir(paths.records_dir()).unwrap().count();
            let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
            let _ = std::fs::remove_dir_all(&paths.home);
            assert!(!asked.get(), "{what}: the installed compose is not read");
            assert_eq!(after, text, "{what}");
            assert_eq!(files, 1, "{what}: no other file");
            assert!(!log.contains("record backfill"), "{what}: {log}");
        }
    }

    /// The temp files a save or the install key's creation leaves when Konak ends between the write
    /// and the rename (or the link) are removed at start; this process's own, records, `.prev`
    /// files and other files stay.
    #[test]
    fn sweep_temp_files_removes_what_a_crash_left() {
        let paths = temp_paths("rec-sweep");
        let dir = paths.records_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let own = std::process::id();
        let left = ["a.new4000000001-0", "a.tmp4000000001-3", "a.json.tmp4000000001-1"];
        let kept = ["a.json".to_string(), "a.json.prev".to_string(), format!("b.new{own}-0"), "notes.txt".into(), "c.newer".into(), "d.tmp1-x".into()];
        for n in left.iter().map(|s| s.to_string()).chain(kept.iter().cloned()) {
            std::fs::write(dir.join(n), "x").unwrap();
        }
        let home_left = ["install-key.new4000000001-0", "install-key.tmp4000000001-2"];
        let home_kept = ["install-key.dpapi", "state.tmp4000000001-0"];
        for n in home_left.iter().chain(&home_kept) {
            std::fs::write(paths.home.join(n), "x").unwrap();
        }
        sweep_temp_files(&paths);
        let names = |d: &std::path::Path| {
            let mut v: Vec<String> = std::fs::read_dir(d).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
            v.sort();
            v
        };
        let (in_dir, in_home) = (names(&dir), names(&paths.home));
        let _ = std::fs::remove_dir_all(&paths.home);
        let mut want = kept.to_vec();
        want.sort();
        assert_eq!(in_dir, want);
        for n in home_left {
            assert!(!in_home.iter().any(|h| h == n), "{n}: {in_home:?}");
        }
        for n in home_kept {
            assert!(in_home.iter().any(|h| h == n), "{n}: {in_home:?}");
        }
    }

    /// Audit T-F5: the sweep knows the temp names the writers really use: every one that `save`
    /// (with its `.prev`), `save_new` and the install key's creation write is planted as another
    /// process's leftover, and removed.
    #[test]
    fn the_sweep_removes_every_temp_name_the_writers_use() {
        use crate::settings::WRITTEN;
        let paths = temp_paths("rec-sweep-writers");
        WRITTEN.take();
        assert_eq!(save_new(&paths, &rec(1)), Ok(true));
        save(&paths, &rec(2)).unwrap();
        assert!(crate::backup::install_key(&paths, true).is_some());
        let temps: Vec<PathBuf> = WRITTEN.take().into_iter().filter(|p| !p.exists()).collect();
        let own = format!("{}-", std::process::id());
        let planted: Vec<PathBuf> = temps.iter().map(|p| p.with_file_name(p.file_name().unwrap().to_string_lossy().replace(&own, "4000000001-"))).collect();
        for p in &planted {
            std::fs::write(p, "x").unwrap();
        }
        sweep_temp_files(&paths);
        let left: Vec<&PathBuf> = planted.iter().filter(|p| p.exists()).collect();
        let record_kept = path(&paths).is_file();
        let _ = std::fs::remove_dir_all(&paths.home);
        // `save_new` and the key: a link's temp and its own temp; `save`: the `.prev`'s and the record's.
        assert_eq!(planted.len(), 6, "{temps:?}");
        assert!(temps.iter().all(|p| p.to_string_lossy().contains(&own)), "{temps:?}");
        assert!(left.is_empty(), "{left:?}");
        assert!(record_kept);
    }

    /// A record Konak keeps as JSON values (a newer Konak's, in a backup's manifest) is read and
    /// written again before its proof is checked: every number must come back as the same text, or
    /// the backup reads as not this PC's own.
    #[test]
    fn a_float_in_a_record_survives_a_json_round_trip() {
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut bad = vec![];
        for _ in 0..200_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let f = f64::from_bits(x);
            if !f.is_finite() {
                continue;
            }
            let once = serde_json::to_string(&serde_json::json!({"v": f})).unwrap();
            let again = serde_json::to_string(&serde_json::from_str::<serde_json::Value>(&once).unwrap()).unwrap();
            if once != again {
                bad.push(once);
            }
        }
        assert!(bad.is_empty(), "{} of them, first {:?}", bad.len(), bad.first());
    }
}
