//! The restore engine: brings apps, the local CA and user files (apps' content folders, libraries)
//! back from a backup file (`backup_format`) into this Konak, a fresh install or one that runs already.
//!
//! Order of a run (the progress steps):
//! 1. `restore_check`: the file is opened (password, manifest) and the choice is checked against the
//!    manifest, `state.json` and the distro: an app not in the backup, without a definition (the
//!    backup's record when this Konak may use it, see `restore_definition`, else the catalog's
//!    entry), or installed here without `replace` refuses the whole restore at once, before the
//!    long read.
//! 2. `restore_verify`: the whole file is read and checked (age authentication, every entry against
//!    `checksums.json`). Nothing is changed before this passes. The CA files are kept in memory.
//! 3. `restore_konak`: the CA rule (`ca_action`). `settings.json` and the backup password are never
//!    restored.
//! 4. A second pass over the file, in archive order:
//!    - `restore_content` (an app's content, only when asked) into this PC's content folders of that
//!      app (its record here, else the defaults; never the backup's paths), and `restore_photos` /
//!      `restore_media` (a library, only when asked) into its folder here: merged, never deleting or
//!      overwriting a file (`merge_file`); with Replace for that folder the backed-up file takes its
//!      path and the one here is kept beside it (`replace_file`); nothing is deleted either way;
//!    - `restore_app`: each chosen app, one at a time and in the busy set (op `restore`): its
//!      existing data (only with `replace`) is set aside in the distro, its folder is unpacked, its
//!      volumes are imported, it is rendered for this PC's active web ports under its backed-up name
//!      (or `-2`, `-3`, ... when that name is taken), started with the install's health checks
//!      unless it was stopped, and added to `state.json`. Only then is the set-aside copy deleted;
//!      a failure saves the containers' logs, puts the old data back and starts the old app again.
//!      One app's failure never stops the others. An app with user files of its own (content, a
//!      writable library) runs its `after_state_rewind` hook (a rescan; idempotent) whenever its state
//!      comes back, once it is up and before it is reachable; a failed hook is a note. An app
//!      restored stopped gets it at its next start (`state.json` `rewind`, `apps::start`).
//!
//!    An app must find its chosen user files restored before it starts (some check their folders at
//!    start). When they come after the app in the file (backups write the apps' data first, so a
//!    folder never holds less than their databases reference), the folders get a pass of their own
//!    first.
//!
//! Errors the panel explains are short codes (`restore_app_exists`, ...), with the technical text
//! apart (`detail`); `Summary` lists the result.
//!
//! An app's turn is recorded in `restore-inflight.json` before anything of it changes. A Konak that
//! ends mid-turn (closed, crashed, a panic) finds it at its next start (`recover`): the turn is
//! rolled back to the app's previous data, or, if it had reached the commit, the commit is redone.

use crate::apps;
use crate::backup::Guard;
use crate::backup_format::{self as fmt, AppManifest, Entry, Manifest, VolumeManifest};
use crate::catalog::{self, AppDefinition, Manifest as AppDef, Moment};
use crate::installer::{now, InstalledApp, State};
use crate::paths::Paths;
use crate::records::{self, InstallRecord};
use crate::services::HOME_NAME;
use crate::settings;
use crate::shell;
use age::secrecy::SecretString;
use serde::{Deserialize, Serialize};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// app-restore.sh after entry-rule.sh, the rule its extract shares with the backup.
const RESTORE_SH: &str = concat!(include_str!("../scripts/entry-rule.sh"), include_str!("../scripts/app-lock.sh"), include_str!("../scripts/subvol.sh"), include_str!("../scripts/app-restore.sh"));
/// Bytes free on the distro's disk (the VHDX's ext4, which holds /var/lib/konak).
const FREE_SH: &str = "set -euo pipefail\ndf -B1 --output=avail /var/lib </dev/null | tail -n 1\n";
/// Room kept free on the distro's disk beyond what a restore brings: the running apps' databases
/// share it.
const DISTRO_MARGIN: u64 = 1 << 30;
/// Names tried for an app: its backed-up name, then `-2` up to this.
const MAX_SUFFIX: u32 = 9;
/// Lines per container kept from a failed app's logs.
const LOG_LINES: u32 = 1000;

// Progress steps (locale keys).
/// The step a restore is refused at before it changes anything.
pub(crate) const CHECK: &str = "restore_check";
const VERIFY: &str = "restore_verify";
const KONAK: &str = "restore_konak";
const APP: &str = "restore_app";
const CONTENT: &str = "restore_content";
/// The step of each library (`catalog::LIBRARIES`).
const LIBRARY_STEPS: [(&str, &str); 2] = [("media", "restore_media"), ("photos", "restore_photos")];
const DONE: &str = "restore_done";

/// The error of a restore the user cancelled, and of each chosen app it did not bring back: that
/// app's data is as it was before the run (its user files restored by then stay: `Summary::content`).
const CANCELLED: &str = "restore_cancelled";
/// The error of an app that was not restored and whose earlier state is not fully back either; the
/// next start tries again.
const PUT_BACK_FAILED: &str = "restore_put_back_failed";
/// The error of an app that was not restored and whose earlier data is back, but which did not start
/// again.
const OLD_NOT_STARTED: &str = "restore_old_not_started";

fn library_step(library: &str) -> &'static str {
    LIBRARY_STEPS.iter().find(|(l, _)| *l == library).map_or("restore_library", |(_, s)| s)
}

thread_local! {
    /// The redactor of this thread's restore (or recovery): the installed apps' secrets, loaded
    /// from the target at its start and again once an app's folder (its `.env`) is in place.
    static REDACTOR: std::cell::RefCell<crate::redact::Redactor> = std::cell::RefCell::new(crate::redact::Redactor::new(vec![]));
}

fn load_redactor(target: &dyn Target, extra: &[String]) {
    let r = target.redactor(extra);
    REDACTOR.with(|c| *c.borrow_mut() = r);
}

/// `install.log`, redacted: error texts here carry script and container output.
fn log(paths: &Paths, msg: &str) {
    let line = REDACTOR.with(|c| c.borrow().apply(msg));
    crate::log(paths, &line);
}

// ---- Request, progress, result ---------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Request {
    pub path: String,
    /// Empty: the stored backup password. A secret: wiped when dropped, `[REDACTED]` when shown.
    pub password: SecretString,
    pub apps: Vec<String>,
    /// The apps the user agreed to restore over what is here (an installed app, or data a removal
    /// kept), each named in the dialog's Replace box. Any other app with data here is refused.
    pub replace: Vec<String>,
    /// Libraries to restore (`catalog::LIBRARIES`).
    pub libraries: Vec<String>,
    /// Apps whose content folders to restore (with or without the app itself).
    pub content: Vec<String>,
    /// Of `libraries` and `content`: the folders where the backed-up files take their paths
    /// (`replace_file`) instead of being merged; the user ticked Replace for each.
    pub replace_libraries: Vec<String>,
    pub replace_content: Vec<String>,
    /// App -> content variable -> the Windows folder chosen for it, for an app new to this PC (no
    /// record here: not installed, no data a removal kept): its record saves them and its user
    /// files go there (`chosen_folders` checks them as an install does). Any other app keeps its
    /// own folders; a folder passed for it is not used.
    pub content_folders: BTreeMap<String, BTreeMap<String, String>>,
    /// Restore the backup's root CA too (an explicit choice; only on a Konak with no apps).
    pub ca: bool,
}

impl Default for Request {
    fn default() -> Self {
        Request {
            path: String::new(),
            password: SecretString::from(String::new()),
            apps: vec![],
            replace: vec![],
            libraries: vec![],
            content: vec![],
            replace_libraries: vec![],
            replace_content: vec![],
            content_folders: BTreeMap::new(),
            ca: false,
        }
    }
}

/// `restore-progress` event payload: the contract's fields, plus `summary` on the final event.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Progress {
    /// running | done | failed | cancelled
    pub state: &'static str,
    /// restore_check | restore_verify | restore_konak | restore_app | restore_content (with
    /// `app`) | restore_photos | restore_media | restore_done
    pub step: &'static str,
    pub app: Option<String>,
    pub done_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    /// A locale code (`errors.<code>`).
    pub error: Option<String>,
    /// The technical text behind `error`, redacted; for details on demand.
    pub detail: Option<String>,
    pub summary: Option<Summary>,
}

#[derive(Serialize, Clone, Debug, PartialEq, Default)]
pub struct Summary {
    pub restored: Vec<Restored>,
    pub failed: Vec<AppFailure>,
    /// Per restored library.
    pub libraries: BTreeMap<String, FolderResult>,
    /// Per app whose content was restored.
    pub content: BTreeMap<String, FolderResult>,
    /// Codes: `restore_volume_ignored` (a volume the catalog's compose does not declare for that
    /// app), `restore_volume_missing` (a volume the catalog declares that the backup does not have:
    /// it starts empty), `restore_app_older` (a database image older than this Konak's can take
    /// over by itself; the app may not start), `restore_ca_restored`, `restore_ca_kept` (chosen, but
    /// this Konak has apps), `restore_ca_invalid` (not a root as Konak makes it), `restore_ca_failed`
    /// (also: this PC still trusts the current root), `restore_settings_kept`,
    /// `restore_record_not_saved` (the app was restored, but its install record could not be written),
    /// `restore_after_state_rewind_failed` (the app's check of its files after its state came back
    /// failed; see the log), `restore_after_state_rewind_timed_out` (that check ran out of time),
    /// `restore_after_state_rewind_pending` (the app was restored stopped: the check runs when it
    /// next starts), `restore_earlier_rolled_back` / `restore_earlier_completed` (an earlier
    /// restore's unfinished turn was undone or completed before this run's checks),
    /// `restore_earlier_record_not_saved` (completed, but its install record could not be written),
    /// `restore_files_incomplete` (user files the backup flagged as changed while it read them).
    pub notes: Vec<&'static str>,
    /// Per app whose turn ran (restored or failed), its user folders (content, a library it writes
    /// to) that this run brought nothing back into and that hold no file on this PC: the app may not
    /// start until its files are restored too.
    pub files_missing: Vec<FilesMissing>,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct FilesMissing {
    pub id: String,
    /// The folder on this PC (Windows path).
    pub folder: String,
}

/// `Summary::files_missing` for an app at its folder step (before its mounts and start): each
/// content folder of its record here and each library it writes to that got no file in this run
/// (`summary.content`, `summary.libraries`: user files are restored before the app's turn) and
/// holds no regular file at any depth here (folders only, or missing, count as empty; a folder
/// that cannot be read whole is not named).
fn files_missing(paths: &Paths, def: &AppDef, record: &InstallRecord, summary: &Summary) -> Vec<FilesMissing> {
    let empty = |p: &Path| match holds_a_file(p) {
        Some(holds) => !holds,
        None => {
            crate::log(paths, &format!("restore {}: could not read all of {}, so it is not named as empty", def.id(), p.display()));
            false
        }
    };
    let mut out = vec![];
    for (var, s) in def.storage() {
        let folder = match s {
            catalog::Storage::Content { .. } if !summary.content.contains_key(def.id()) => record.storage_paths.get(var).map(PathBuf::from),
            catalog::Storage::Library { library, access: catalog::Access::Rw, .. } if !summary.libraries.contains_key(library) => paths.library(library).cloned(),
            _ => None,
        };
        if let Some(folder) = folder.filter(|f| empty(f)) {
            out.push(FilesMissing { id: def.id().to_string(), folder: folder.to_string_lossy().into_owned() });
        }
    }
    out
}

/// Whether `dir` holds a regular file at any depth: `Some(false)` when it is missing or holds
/// folders only, `None` when that cannot be told (a folder or entry that cannot be read, or a link
/// or junction, which is not followed).
pub(crate) fn holds_a_file(dir: &Path) -> Option<bool> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(false),
        Err(_) => return None,
    };
    let mut unsure = false;
    for e in entries {
        let found = match e.and_then(|e| e.file_type().map(|t| (e, t))) {
            Ok((_, t)) if t.is_file() => Some(true),
            Ok((e, t)) if t.is_dir() => holds_a_file(&e.path()),
            _ => None,
        };
        match found {
            Some(true) => return Some(true),
            Some(false) => {}
            None => unsure = true,
        }
    }
    (!unsure).then_some(false)
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Restored {
    pub id: String,
    pub name: String,
    /// The backed-up name, when it was taken here and the app got `name` instead.
    pub renamed_from: Option<String>,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct AppFailure {
    pub id: String,
    /// A locale code: `restore_app_exists`, `restore_app_data_left` (not installed, but data a
    /// removal kept is in the distro: `replace` restores over it), `restore_app_newer` (made with
    /// newer images than this Konak's), `restore_app_not_in_backup`, `unknown_app`,
    /// `restore_record_not_trusted` (a record not proven this install's that equals none of this
    /// catalog's definitions of the app),
    /// `restore_aside_exists`, `restore_no_free_name`, `busy`, `backup_damaged`,
    /// `restore_path_refused`, `restore_app_unhealthy` (started, but it did not pass its health
    /// checks), `storage_folder_missing: <folder>` (a Windows folder of the app is missing; the
    /// folder is part of the error, which the panel words with it), `install_folder_invalid`,
    /// `install_folder_sensitive`, `install_folder_conflict` (each `: <folder>`, a folder chosen for
    /// it, `chosen_folders`), `restore_cancelled` (the user cancelled before it was restored),
    /// `restore_put_back_failed` (failed or cancelled, and what was there before is not fully back:
    /// the next start tries again), `restore_old_not_started` (what was there before is back, but did
    /// not start again), `restore_app_failed` (anything else).
    pub error: String,
    /// The technical text behind `error`, redacted; for details on demand.
    pub detail: Option<String>,
    /// The containers' logs of an app that failed once started, saved before the rollback removed
    /// them: `<home>\logs\restore-<id>-<YYYYMMDD-HHMMSS>.log`.
    pub log: Option<String>,
}

/// The detail is masked with the secret values the restore knows (`REDACTOR`) besides the patterns.
fn app_failure(id: &str, error: &str, log: Option<String>) -> AppFailure {
    let known = |d: String| REDACTOR.with(|c| c.borrow().apply(&d));
    if error.starts_with(apps::FOLDER_MISSING) {
        // What the failure handling added after it goes to the details. Split on those suffixes
        // only: a Windows folder may hold "; " itself.
        let cut = ["; rolling back failed: ", "; the previous "].iter().filter_map(|m| error.find(m)).min().unwrap_or(error.len());
        let (missing, rest) = (&error[..cut], error[cut..].trim_start_matches("; "));
        let detail = Some(rest).filter(|r| !r.is_empty()).map(|r| known(r.to_string()));
        return AppFailure { id: id.to_string(), error: missing.to_string(), detail, log };
    }
    let (error, detail) = crate::redact::code_and_detail(error, "restore_app_failed");
    AppFailure { id: id.to_string(), error, detail: detail.map(known), log }
}

#[derive(Serialize, Clone, Debug, PartialEq, Default)]
pub struct FolderResult {
    /// New files written.
    pub written: u64,
    /// Files already there with the same content (left alone).
    pub identical: u64,
    /// Files already there with other content: kept, and the backed-up one written next to it as
    /// `name (restored).ext`.
    pub kept_both: u64,
    /// With Replace: files already there with other content, now the backed-up one; the one that
    /// was there is kept as `name (before restore).ext`.
    pub replaced: u64,
    pub failed: u64,
    /// The first failure's reason.
    pub error: Option<String>,
    /// Of the files written: those the backup flagged as changed while it read them (`checksums.json`'s
    /// `skipped`), which may be incomplete.
    pub incomplete: u64,
    /// The run ended (cancelled, or the file could not be read on) before it came to all of its files.
    pub unfinished: bool,
}

/// Where a run failed as a whole (an app's failure is in `Summary::failed` instead).
#[derive(Debug, PartialEq)]
pub struct Failed {
    pub step: &'static str,
    pub error: String,
}

fn fail(step: &'static str, error: impl Into<String>) -> Failed {
    Failed { step, error: error.into() }
}

// ---- What the engine needs -------------------------------------------------------------------------

/// The running Konak: events, the busy set, and the supervisor.
pub trait Host {
    fn progress(&self, p: &Progress);
    /// Marks the app busy (op `restore`); false when another operation holds it.
    fn try_busy(&self, id: &str) -> bool;
    fn release(&self, id: &str, result: &Result<(), String>);
    /// `state.json` changed: apply the app list to Caddy and mDNS now.
    fn apps_changed(&self);
    /// The root CA files were replaced: restart Caddy so it loads them.
    fn ca_changed(&self);
    /// Whether the user asked to cancel this run (`backup::cancel`).
    fn cancelled(&self) -> bool;
}

#[derive(Debug, PartialEq, Default, Clone)]
pub struct Probe {
    /// `/var/lib/konak/apps/<id>` exists.
    pub folder: bool,
    /// A set-aside copy of an earlier restore that did not finish.
    pub aside: bool,
    /// Volumes labelled with the app's compose project, or named as the backup's volumes.
    pub volumes: bool,
}

/// A stream into the distro.
pub trait Sink: Write {
    fn finish(self: Box<Self>) -> Result<(), String>;
    /// Ends it as failed; returns what the other side said, if anything.
    fn abort(self: Box<Self>) -> String;
}

/// An `extract` or `import` of app-restore.sh. Killing wsl.exe does not reach the Linux side, so
/// `abort` also runs the script's `stop`, which ends that step and waits until it has.
struct ScriptSink {
    w: shell::DistroWriter,
    distro: String,
    id: String,
}

impl Write for ScriptSink {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.w.write(b)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.w.flush()
    }
}

impl Sink for ScriptSink {
    fn finish(self: Box<Self>) -> Result<(), String> {
        self.w.finish().map(|_| ()).map_err(|e| store_error(e.starts_with("exit Some(8):"), &e).unwrap_or(e))
    }
    fn abort(self: Box<Self>) -> String {
        let said = self.w.abort();
        let out = shell::distro_script(&self.distro, RESTORE_SH, &["stop", &self.id]);
        if out.ok {
            said
        } else {
            format!("{said}; stopping the restore step failed: {}", shell::tail(&out.text, 2))
        }
    }
}

/// What a restore changes for one app; `DistroTarget` in Konak's distro.
pub trait Target {
    fn probe(&self, id: &str, volumes: &[&str]) -> Result<Probe, String>;
    /// Removes the app's containers and moves its folder and volume content aside, but the
    /// content of the `kept` volumes (Podman names), which the backup has no data for.
    fn set_aside(&self, id: &str, kept: &[String]) -> Result<(), String>;
    /// Removes what the restore made; with `had_old`, puts the set-aside data back.
    fn roll_back(&self, id: &str, had_old: bool) -> Result<(), String>;
    /// Deletes the set-aside data.
    fn commit(&self, id: &str) -> Result<(), String>;
    /// `dirs`: the folders the app definition's state uses at the top of its folder
    /// (`Manifest::state_dirs`), the only ones besides `.env` the archive may hold there, as folders.
    fn folder(&self, id: &str, dirs: &[String]) -> Result<Box<dyn Sink>, String>;
    fn volume(&self, id: &str, v: &VolumeManifest) -> Result<Box<dyn Sink>, String>;
    /// Renders the app from `def` for the active ports; with `up`, starts it and runs the health checks.
    /// `folders`: the content folders chosen for an app new to this PC (empty for any other).
    fn bring_up(&self, def: &AppDef, name: &str, claimed: bool, up: bool, folders: &BTreeMap<String, String>) -> Result<(), String>;
    /// Starts the app's own containers again after a rollback (it was running before).
    fn start_old(&self, id: &str) -> Result<(), String>;
    /// Whether nothing on this PC listens on 127.0.0.1:`port` (`apps::port_for`'s probe).
    fn port_free(&self, port: u16) -> bool;
    /// Runs the definition's `after_state_rewind` `hook` for the app (up and healthy); its output.
    fn after_state_rewind(&self, def: &AppDef, hook: &str) -> Result<String, String>;
    /// The app's containers' recent logs, redacted.
    fn app_logs(&self, id: &str) -> Result<String, String>;
    fn name_free_on_lan(&self, name: &str) -> Result<bool, String>;
    /// Bytes free on the distro's disk.
    fn distro_free(&self) -> Result<u64, String>;
    /// The secret values of the apps in the distro, for the log; `extra` are secret names of a
    /// definition that has no record on disk yet.
    fn redactor(&self, extra: &[String]) -> crate::redact::Redactor;
    /// Before the backup's root CA replaces this Konak's: takes the current root out of this user's
    /// trusted roots when it is there (Windows asks to confirm), so no root Konak no longer has stays
    /// trusted. What it did, or why it could not.
    fn untrust_old_root(&self) -> Result<String, String>;
    /// Trusts the current root on this PC again (after `untrust_old_root`, when the backup's could
    /// not be installed).
    fn trust_old_root(&self) -> Result<(), String>;
    /// The names of the app's snapshots (`apps::snapshots`).
    fn snapshots(&self, id: &str) -> Result<Vec<String>, String>;
    /// Deletes the app's snapshot `name` (`apps::snapshot_delete`).
    fn snapshot_delete(&self, id: &str, name: &str) -> Result<(), String>;
    /// Bytes free for this user on the Windows volume that holds `dir` (or would: the nearest
    /// folder that exists on the way).
    fn windows_free(&self, dir: &Path) -> Result<u64, String> {
        let existing = dir.ancestors().find(|a| a.is_dir()).ok_or_else(|| format!("no folder on the way to {}", dir.display()))?;
        crate::backup::free_space(existing)
    }
}

pub struct DistroTarget<'a>(pub &'a Paths);

/// Runs `work` and, from the moment `cancelled` says so, `stop` every two seconds until it returns
/// (one `stop` may come before the step it ends has begun).
fn stop_when<T>(cancelled: impl Fn() -> bool + Sync, stop: impl Fn() + Sync, work: impl FnOnce() -> T) -> T {
    let (working, ended) = std::sync::mpsc::channel::<()>();
    std::thread::scope(|s| {
        s.spawn(|| {
            let ended = ended;
            let mut every = Duration::from_millis(250);
            while ended.recv_timeout(every) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                if cancelled() {
                    stop();
                    every = Duration::from_secs(2);
                }
            }
        });
        // Dropped when `work` returns or panics, which ends the thread.
        let _working = working;
        work()
    })
}

/// app-restore.sh's exit 8 with its marker: the state store is not mounted (the distro restarted
/// under Konak, or the store failed to mount), which the panel words as `storage_not_ready`, or it
/// is mounted read-only (`storage_read_only`).
fn store_error(exit_8: bool, text: &str) -> Option<String> {
    if !exit_8 {
        return None;
    }
    if text.contains("storage_read_only: ") {
        return Some("storage_read_only".to_string());
    }
    text.contains("the state store is not mounted").then(|| "storage_not_ready".to_string())
}

impl DistroTarget<'_> {
    fn sink(&self, id: &str, args: &[&str]) -> Result<Box<dyn Sink>, String> {
        let w = shell::DistroWriter::start(&self.0.distro, RESTORE_SH, args)?;
        Ok(Box::new(ScriptSink { w, distro: self.0.distro.clone(), id: id.to_string() }))
    }

    fn script(&self, args: &[&str]) -> Result<String, String> {
        let out = shell::distro_script(&self.0.distro, RESTORE_SH, args);
        log(self.0, &format!("restore {} {}: {}", args[0], args[1], shell::tail(&out.text, 2)));
        if out.ok {
            Ok(out.text)
        } else if let Some(code) = store_error(out.code == Some(8), &out.text) {
            Err(code)
        } else {
            Err(format!("{} of {} failed: {}", args[0], args[1], shell::tail(&out.text, 4)))
        }
    }
}

pub fn parse_probe(text: &str) -> Result<Probe, String> {
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    if lines.last() != Some(&"end") {
        return Err(format!("probe failed: {}", shell::tail(text, 3)));
    }
    let mut p = Probe::default();
    for l in &lines {
        match l.split_once(' ') {
            Some(("folder", v)) => p.folder = v == "1",
            Some(("aside", v)) => p.aside = v == "1",
            Some(("volumes", n)) => p.volumes |= n.parse::<u32>().unwrap_or(1) > 0,
            Some(("named", _)) => p.volumes = true,
            _ => {}
        }
    }
    Ok(p)
}

impl Target for DistroTarget<'_> {
    fn probe(&self, id: &str, volumes: &[&str]) -> Result<Probe, String> {
        let mut args = vec!["probe", id];
        args.extend_from_slice(volumes);
        parse_probe(&self.script(&args)?)
    }
    fn set_aside(&self, id: &str, kept: &[String]) -> Result<(), String> {
        let mut args = vec!["aside", id];
        args.extend(kept.iter().map(String::as_str));
        self.script(&args).map(|_| ())
    }
    /// An app new to this PC (`had_old` false) also loses the mount units and cache folder its
    /// render made, as after a failed install (`apps::remove_steps`); Windows folders are never
    /// touched. An app that was here gets its mount units back from its own record (the render
    /// wrote the backup definition's), so `start_old` mounts its folders, not the backup's. The
    /// first step that fails stops the rest.
    fn roll_back(&self, id: &str, had_old: bool) -> Result<(), String> {
        self.script(&["rollback", id, if had_old { "1" } else { "0" }])?;
        if had_old {
            apps::rewrite_mounts(self.0, id).map_err(|e| format!("rollback of {id} failed at its mount units: {e}"))?;
        } else {
            for step in ["mounts-remove", "app-delete"] {
                let out = shell::distro_script(&self.0.distro, crate::installer::STORAGE_SH, &[step, id]);
                log(self.0, &format!("restore rollback {id} ({step}): {}", shell::tail(&out.text, 2)));
                if !out.ok {
                    return Err(format!("rollback of {id} failed at {step}: {}", shell::tail(&out.text, 4)));
                }
            }
        }
        Ok(())
    }
    fn commit(&self, id: &str) -> Result<(), String> {
        self.script(&["commit", id]).map(|_| ())
    }
    fn folder(&self, id: &str, dirs: &[String]) -> Result<Box<dyn Sink>, String> {
        // The folder is extracted into the app's subvolume, made first (a no-op when it exists; the
        // extract refuses one that holds anything).
        let out = shell::distro_script(&self.0.distro, crate::installer::STORAGE_SH, &["app-create", id]);
        if !out.ok {
            return Err(crate::redact::Redactor::load(self.0).apply(&format!("app storage for {id} could not be made: {}", shell::tail(&out.text, 4))));
        }
        // The definition's state folders must come back as real folders (or not at all).
        let mut args = vec!["extract", id];
        args.extend(dirs.iter().map(String::as_str));
        self.sink(id, &args)
    }
    fn volume(&self, id: &str, v: &VolumeManifest) -> Result<Box<dyn Sink>, String> {
        self.sink(id, &["import", id, &v.name, &v.podman_name])
    }
    fn bring_up(&self, def: &AppDef, name: &str, claimed: bool, up: bool, folders: &BTreeMap<String, String>) -> Result<(), String> {
        // The start waits for the app's health checks: a cancel ends the script that waits.
        stop_when(crate::backup::cancelled, || drop(shell::distro_script(&self.0.distro, RESTORE_SH, &["stop", def.id()])), || apps::render_restored(self.0, def, name, claimed, up, folders))
    }
    fn start_old(&self, id: &str) -> Result<(), String> {
        crate::apps::compose_start(self.0, id, "up -d --remove-orphans", "start")
    }
    fn port_free(&self, port: u16) -> bool {
        apps::port_free(port)
    }
    fn after_state_rewind(&self, def: &AppDef, hook: &str) -> Result<String, String> {
        // The hook works inside the app's containers: a cancel ends them (the rollback removes them).
        stop_when(crate::backup::cancelled, || drop(apps::compose(self.0, def.id(), "kill")), || apps::run_hook(self.0, def, hook))
    }
    fn app_logs(&self, id: &str) -> Result<String, String> {
        let out = apps::compose(self.0, id, &format!("logs --no-color --timestamps --tail {LOG_LINES}"));
        // The restored app's .env is in place, so its secrets are masked too.
        let text = crate::redact::Redactor::load(self.0).apply(&out.text);
        if out.ok {
            Ok(text)
        } else {
            Err(format!("logs of {id} failed: {}", shell::tail(&text, 4)))
        }
    }
    fn name_free_on_lan(&self, name: &str) -> Result<bool, String> {
        apps::name_free_on_lan(self.0, name)
    }
    fn distro_free(&self) -> Result<u64, String> {
        let out = shell::distro_script(&self.0.distro, FREE_SH, &[]);
        let text = out.text.trim();
        if !out.ok {
            return Err(format!("cannot read the distro's free space: {}", shell::tail(text, 2)));
        }
        text.lines().last().and_then(|l| l.trim().parse().ok()).ok_or_else(|| format!("cannot read the distro's free space: {text}"))
    }
    fn redactor(&self, extra: &[String]) -> crate::redact::Redactor {
        crate::redact::Redactor::load_with(self.0, extra)
    }
    fn untrust_old_root(&self) -> Result<String, String> {
        crate::ca::untrust_if_trusted(self.0)
    }
    fn trust_old_root(&self) -> Result<(), String> {
        crate::ca::trust_on_this_pc(self.0)
    }
    fn snapshots(&self, id: &str) -> Result<Vec<String>, String> {
        apps::snapshots(self.0, id)
    }
    fn snapshot_delete(&self, id: &str, name: &str) -> Result<(), String> {
        apps::snapshot_delete(self.0, id, name)
    }
}

// ---- An app's turn in progress, across a crash -----------------------------------------------------

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
struct Inflight {
    app: String,
    had_old: bool,
    /// The app's `state.json` entry before the restore, put back by a rollback.
    old: Option<InstalledApp>,
    /// `restore` (roll back after a crash) or `commit` (restored and recorded; redo the commit).
    phase: String,
    /// The install record this turn saves once it is committed, so a crash after the `commit` mark
    /// still ends with the right record. Absent in marks of the `restore` phase and in older files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    record: Option<serde_json::Value>,
    /// Whether the app was waiting for a re-render or a rewind before the turn, put back with its
    /// entry. Absent in older marks: the lists are left as they are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lists: Option<Lists>,
}

/// An app's place in `state.json`'s `rerender` and `rewind` lists.
#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, Copy)]
struct Lists {
    rerender: bool,
    rewind: bool,
}

fn inflight_file(paths: &Paths) -> PathBuf {
    paths.home.join("restore-inflight.json")
}

/// The app a restore turn that did not finish names (its rollback or commit is tried again at the
/// next start), if any.
pub fn inflight_app(paths: &Paths) -> Option<String> {
    let body = std::fs::read(inflight_file(paths)).ok()?;
    serde_json::from_slice::<serde_json::Value>(&body).ok().and_then(|v| v["app"].as_str().map(String::from))
}

#[cfg(test)]
thread_local! {
    /// A `commit` mark that cannot be written, with `state.json` made read-only at that moment:
    /// what a full drive does to both.
    static COMMIT_MARK_FAULT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn mark(paths: &Paths, m: &Inflight) -> Result<(), String> {
    #[cfg(test)]
    if m.phase == "commit" && COMMIT_MARK_FAULT.get() {
        let mut p = std::fs::metadata(paths.state_file()).unwrap().permissions();
        p.set_readonly(true);
        std::fs::set_permissions(paths.state_file(), p).unwrap();
        return Err("cannot record the restore in progress: the drive is full".into());
    }
    settings::write_atomic(&inflight_file(paths), &serde_json::to_vec(m).unwrap()).map_err(|e| format!("cannot record the restore in progress: {e}"))
}

/// App `id` was removed with its data: a restore of it whose rollback failed is cancelled, so no
/// later start rolls it back and puts the app's old `state.json` entry back over an app that is
/// gone (its data, and the set-aside copy, went with the removal). Returns whether there was one.
pub fn cancel_for_removal(paths: &Paths, id: &str) -> bool {
    if inflight_app(paths).as_deref() != Some(id) {
        return false;
    }
    log(paths, &format!("restore {id}: the app was removed with its data, so its unfinished restore is cancelled"));
    unmark(paths);
    true
}

fn unmark(paths: &Paths) {
    if let Err(e) = std::fs::remove_file(inflight_file(paths)) {
        if e.kind() != io::ErrorKind::NotFound {
            log(paths, &format!("restore: cannot remove {}: {e}", inflight_file(paths).display()));
        }
    }
}

/// At start (before the supervisor), and after a restore run panicked: an app whose turn did not
/// finish is rolled back to its previous data and `state.json` entry, and started again if it was
/// running; a turn that had reached its commit is committed. The marker stays when that fails, so
/// the next start tries again (and a new restore of the app meets `restore_aside_exists`). A
/// committed turn whose install record cannot be saved leaves the panel's notice (`restore_notice`):
/// no run summary says it here. Returns the app's id.
pub fn recover(paths: &Paths, target: &dyn Target) -> Option<String> {
    let (id, done) = recover_turn(paths, target, true)?;
    if done == Ok("restore_earlier_record_not_saved") {
        if let Err(e) = settings::write_atomic(&record_not_saved_file(paths), &serde_json::to_vec(&serde_json::json!({ "app": id })).unwrap()) {
            log(paths, &format!("restore {id}: cannot save the notice that its install record was not saved: {e}"));
        }
    }
    Some(id)
}

/// After a restore run panicked: `recover` without a panel notice, as the failed run's own
/// message says it; a notice an earlier start left stays.
pub fn recover_after_panic(paths: &Paths, target: &dyn Target) {
    recover_turn(paths, target, false);
}

/// `recover`, with what it did (a summary note: `restore_earlier_completed`,
/// `restore_earlier_record_not_saved`, `restore_earlier_rolled_back`) or why the marker stays.
/// `notice`: a rollback leaves the panel's notice (`rolled_back_app`).
fn recover_turn(paths: &Paths, target: &dyn Target, notice: bool) -> Option<(String, Result<&'static str, String>)> {
    let body = std::fs::read(inflight_file(paths)).ok()?;
    load_redactor(target, &[]);
    let Ok(m) = serde_json::from_slice::<Inflight>(&body) else {
        log(paths, "restore: the record of an unfinished restore is unreadable; removed");
        unmark(paths);
        return None;
    };
    let id = m.app.clone();
    if m.phase == "commit" {
        // Whether the turn's record is on disk now; a run tells it in its summary.
        let mut saved = true;
        if let Some(value) = &m.record {
            saved = false;
            match serde_json::from_value::<records::InstallRecord>(value.clone()) {
                Ok(rec) => match records::save(paths, &rec) {
                    Ok(()) => {
                        saved = true;
                        log(paths, &format!("restore {id}: the install record of an unfinished restore is saved now"));
                    }
                    Err(e) => log(paths, &format!("restore {id}: the install record of an unfinished restore was not saved: {e}")),
                },
                Err(e) => log(paths, &format!("restore {id}: the install record of an unfinished restore is unreadable: {e}")),
            }
        }
        // A new app has no set-aside copy to delete.
        let res = if m.had_old { target.commit(&id) } else { Ok(()) };
        match res {
            Ok(()) => {
                log(paths, &format!("restore {id}: an unfinished restore had been recorded; its set-aside copy is deleted now"));
                unmark(paths);
            }
            Err(e) => {
                log(paths, &format!("restore {id}: deleting the set-aside copy failed again: {e}"));
                return Some((id, Err(format!("deleting the set-aside copy failed: {e}"))));
            }
        }
        return Some((id, Ok(if saved { "restore_earlier_completed" } else { "restore_earlier_record_not_saved" })));
    }
    if let Err(e) = target.roll_back(&id, m.had_old) {
        log(paths, &format!("restore {id}: rolling back an unfinished restore failed, the set-aside data stays in the distro: {e}"));
        return Some((id, Err(format!("rolling back failed: {e}"))));
    }
    let put_back = put_back_entry(paths, &id, m.old.clone(), m.lists);
    let started = match &m.old {
        Some(o) if !o.stopped => Some(target.start_old(&id)),
        _ => None,
    };
    let entry = match &put_back {
        Ok(()) => "its state.json entry put back".to_string(),
        Err(e) => format!("its state.json entry not put back: {e}"),
    };
    let start = match &started {
        None => "not started (it was stopped)".to_string(),
        Some(Ok(())) => "started again".to_string(),
        Some(Err(e)) => format!("not started again: {e}"),
    };
    log(paths, &format!("restore {id}: an unfinished restore was rolled back to the previous data; {entry}; {start}"));
    // For the panel's notice (`rolled_back_app`), so the user does not take the restore as done.
    if notice {
        if let Err(e) = settings::write_atomic(&rolled_back_file(paths), &serde_json::to_vec(&serde_json::json!({ "app": id })).unwrap()) {
            log(paths, &format!("restore {id}: cannot save the rollback notice: {e}"));
        }
    }
    unmark(paths);
    Some((id, Ok("restore_earlier_rolled_back")))
}

/// Puts app `id`'s `state.json` entry from before its restore turn back (`None`: it had none), and
/// its place in the `rerender` and `rewind` lists (`None`: an older mark, they stay as they are).
fn put_back_entry(paths: &Paths, id: &str, old: Option<InstalledApp>, lists: Option<Lists>) -> Result<(), String> {
    apps::update_state(paths, |s| {
        match (s.apps.iter().position(|a| a.id == id), old) {
            (Some(i), Some(o)) => s.apps[i] = o,
            (Some(i), None) => {
                s.apps.remove(i);
            }
            (None, Some(o)) => s.apps.push(o),
            (None, None) => {}
        }
        if let Some(l) = lists {
            for (list, was) in [(&mut s.rerender, l.rerender), (&mut s.rewind, l.rewind)] {
                list.retain(|r| r != id);
                if was {
                    list.push(id.to_string());
                }
            }
        }
    })
}

fn rolled_back_file(paths: &Paths) -> PathBuf {
    paths.home.join("restore-rolled-back.json")
}

/// The app an unfinished restore was rolled back for, until the user dismisses the panel's notice.
pub fn rolled_back_app(paths: &Paths) -> Option<String> {
    let body = std::fs::read(rolled_back_file(paths)).ok()?;
    serde_json::from_slice::<serde_json::Value>(&body).ok().and_then(|v| v["app"].as_str().map(String::from))
}

/// The notice was read (dismissed, or the run's own failure already said it).
pub fn clear_rolled_back(paths: &Paths) {
    let _ = std::fs::remove_file(rolled_back_file(paths));
}

fn record_not_saved_file(paths: &Paths) -> PathBuf {
    paths.home.join("restore-record-not-saved.json")
}

/// What Konak's start did to a restore its end cut off, for the panel's notice: `kind`
/// `rolled_back` (the app is back to its earlier data) or `record_not_saved` (the restore was
/// completed, but the app's install record could not be saved).
#[derive(Serialize, Debug, PartialEq)]
pub struct RestoreNotice {
    pub app: String,
    pub kind: &'static str,
}

/// The restore notice the panel shows until the user dismisses it; a rollback first.
pub fn restore_notice(paths: &Paths) -> Option<RestoreNotice> {
    if let Some(app) = rolled_back_app(paths) {
        return Some(RestoreNotice { app, kind: "rolled_back" });
    }
    let body = std::fs::read(record_not_saved_file(paths)).ok()?;
    let app = serde_json::from_slice::<serde_json::Value>(&body).ok().and_then(|v| v["app"].as_str().map(String::from))?;
    Some(RestoreNotice { app, kind: "record_not_saved" })
}

/// The user dismissed the restore notice: the one shown (`restore_notice`) is cleared, so the
/// other kind, when there is one, is shown next.
pub fn clear_restore_notice(paths: &Paths) {
    match restore_notice(paths) {
        Some(RestoreNotice { kind: "rolled_back", .. }) => clear_rolled_back(paths),
        _ => {
            let _ = std::fs::remove_file(record_not_saved_file(paths));
        }
    }
}

// ---- Rules ---------------------------------------------------------------------------------------

#[derive(Debug, PartialEq)]
pub enum CaAction {
    Nothing,
    Install,
    Keep,
}

/// The CA rule: the backup's root is installed only when the user chose it, and only on a Konak
/// with no apps yet (no device was asked to trust this Konak's root for one). On a Konak with apps
/// the root in use is kept: swapping it would silently break every device that trusts it. `same`:
/// this Konak already has the backup's root.
pub fn ca_action(chosen: bool, same: bool, fresh: bool) -> CaAction {
    match (chosen, same, fresh) {
        (false, _, _) | (true, true, _) => CaAction::Nothing,
        (true, false, true) => CaAction::Install,
        (true, false, false) => CaAction::Keep,
    }
}

/// A path component that Windows stores as written: no reserved device name (`CON`, `NUL`,
/// `COM1`, `COM¹`, `CONIN$`, ...), no characters Windows refuses, no trailing dot or space (Windows
/// drops those, so `a.` would land on `a`).
pub fn component_ok(c: &str) -> bool {
    const RESERVED: [&str; 6] = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"];
    let base = c.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let numbered = |prefix: &str| base.strip_prefix(prefix).is_some_and(|n| (n.len() == 1 && n.as_bytes()[0].is_ascii_digit()) || ["¹", "²", "³"].contains(&n));
    let device = RESERVED.contains(&base.as_str()) || numbered("COM") || numbered("LPT");
    !c.is_empty()
        && c != "."
        && c != ".."
        // Windows counts a name's length in UTF-16 units.
        && c.encode_utf16().count() <= 255
        && !device
        && !c.ends_with('.')
        && !c.ends_with(' ')
        && !c.chars().any(|ch| ch < ' ' || "<>:\"/\\|?*".contains(ch))
}

#[cfg(test)]
thread_local! {
    /// Runs for each folder below the root after it was looked at by path, before it is held.
    static BEFORE_HOLD: std::cell::Cell<Option<fn(&Path)>> = const { std::cell::Cell::new(None) };
}

/// `rel` with `.disabled` added when its name is one Explorer acts on by itself when it shows the
/// folder: `desktop.ini`, shortcuts, search links and theme files. Their icon, target or wallpaper
/// can name a network host, and Explorer then signs in to it with the user's account; a backup can
/// hold them, so a restore into a shared library (Photos, Media) writes them inert. An app's own
/// files keep their names: the app's database tracks them by name.
pub fn disarmed(rel: &str) -> Option<String> {
    const ACTIVE: [&str; 12] =
        [".lnk", ".url", ".website", ".scf", ".library-ms", ".searchconnector-ms", ".search-ms", ".theme", ".themepack", ".deskthemepack", ".pif", ".appref-ms"];
    let name = rel.rsplit('/').next().unwrap_or(rel).to_ascii_lowercase();
    (name == "desktop.ini" || ACTIVE.iter().any(|e| name.ends_with(e))).then(|| format!("{rel}.disabled"))
}

/// Where a backed-up file goes (`safe_target`), with every folder from the root down to it held
/// open (`paths::hold_folder`) until this is dropped: none of them can be renamed, deleted or
/// swapped for a junction while the file is written and renamed into place.
pub struct Placed {
    pub path: PathBuf,
    _held: Vec<std::fs::File>,
}

/// The file `rel` (`/`-separated, from the format's strict parser) under `root`, with its parent
/// folders created and held (`Placed`). Refused (`restore_path_refused`) when a component is not a
/// plain name, when the file's name is longer than `file_name_max`, or when a folder on the way is a link or junction, told from its handle. The root is
/// followed (the user may have made it a junction) and its real path used from there on, so the
/// path never passes through a link again.
pub fn safe_target(root: &Path, rel: &str) -> Result<Placed, String> {
    let refused = || format!("restore_path_refused: {rel}");
    let parts: Vec<&str> = rel.split('/').collect();
    if !parts.iter().all(|c| component_ok(c)) || parts[parts.len() - 1].encode_utf16().count() > file_name_max() {
        return Err(refused());
    }
    // Folders made here are marked case-sensitive, as drvfs case=dir marks those apps make.
    crate::paths::create_dirs_case_sensitive(root, root).map_err(|e| format!("cannot create {}: {e}", root.display()))?;
    let top = crate::paths::hold_folder(root, true).map_err(|e| format!("cannot open {}: {e}", root.display()))?.ok_or_else(refused)?;
    let real_root = crate::paths::final_path(&top).map_err(|e| format!("cannot resolve {}: {e}", root.display()))?;
    let mut held = vec![top];
    let mut cur = real_root.clone();
    for c in &parts[..parts.len() - 1] {
        cur.push(c);
        match std::fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() || !m.is_dir() => return Err(refused()),
            Ok(_) => {}
            // Below the root only plain folders (the helper refuses a junction raced in here).
            Err(e) if e.kind() == io::ErrorKind::NotFound => crate::paths::create_dirs_case_sensitive(&cur, &real_root).map_err(|e| format!("cannot create {}: {e}", cur.display()))?,
            Err(e) => return Err(format!("cannot read {}: {e}", cur.display())),
        }
        #[cfg(test)]
        if let Some(hook) = BEFORE_HOLD.with(|h| h.get()) {
            hook(&cur);
        }
        // Opened while its parent is held, so the path to it cannot change meanwhile.
        held.push(crate::paths::hold_folder(&cur, false).map_err(|e| format!("cannot open {}: {e}", cur.display()))?.ok_or_else(refused)?);
    }
    Ok(Placed { path: cur.join(parts[parts.len() - 1]), _held: held })
}

/// `name (restored).ext`, `name (restored 2).ext`, ...
pub fn restored_name(dest: &Path, n: u32) -> PathBuf {
    tagged_name(dest, "restored", n)
}

/// `name (<tag>).ext`, `name (<tag> 2).ext`, ...
fn tagged_name(dest: &Path, tag: &str, n: u32) -> PathBuf {
    let stem = dest.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let tag = if n == 1 { format!(" ({tag})") } else { format!(" ({tag} {n})") };
    let name = match dest.extension() {
        Some(ext) => format!("{stem}{tag}.{}", ext.to_string_lossy()),
        None => format!("{stem}{tag}"),
    };
    dest.with_file_name(name)
}

/// Renames `from` to `to` only if `to` does not exist (no replace, unlike `std::fs::rename`). Both
/// in the long form when long (`paths::long_path`): Konak declares no long-path support, so the
/// plain call stops at 260 characters, where std's calls do not.
fn move_new(from: &Path, to: &Path) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    let wide = |p: &Path| crate::paths::long_path(p).map(|p| p.as_os_str().to_string_lossy().encode_utf16().chain(Some(0)).collect::<Vec<u16>>());
    let (a, b) = (wide(from)?, wide(to)?);
    // SAFETY: two NUL-terminated paths; flags 0 = fail if the target exists.
    if unsafe { MoveFileExW(a.as_ptr(), b.as_ptr(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn exists_error(e: &io::Error) -> bool {
    // ERROR_FILE_EXISTS, ERROR_ALREADY_EXISTS
    e.kind() == io::ErrorKind::AlreadyExists || matches!(e.raw_os_error(), Some(80 | 183))
}

/// Fills `buf` as far as the reader goes.
fn read_full(r: &mut dyn Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

fn same_content(a: &Path, b: &Path) -> io::Result<bool> {
    if std::fs::metadata(a)?.len() != std::fs::metadata(b)?.len() {
        return Ok(false);
    }
    let (mut fa, mut fb) = (io::BufReader::new(std::fs::File::open(a)?), io::BufReader::new(std::fs::File::open(b)?));
    let (mut ba, mut bb) = (vec![0u8; 1 << 16], vec![0u8; 1 << 16]);
    loop {
        let (na, nb) = (read_full(&mut fa, &mut ba)?, read_full(&mut fb, &mut bb)?);
        if na != nb || ba[..na] != bb[..nb] {
            return Ok(false);
        }
        if na == 0 {
            return Ok(true);
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum Merged {
    Written,
    Identical,
    KeptBoth,
    /// `replace_file`: the backed-up file took the path; the one there is kept beside it.
    Replaced,
}

const TEMP_SUFFIX: &str = ".konak-restore.partial";

/// The longest file name a restore writes, in UTF-16 units: Windows' 255 less what the temporary
/// name adds (`temp_for`: two dots, this process's id, `TEMP_SUFFIX`), which is more than the
/// longest copy name adds (` (before restore 1000)`).
fn file_name_max() -> usize {
    255 - (2 + std::process::id().to_string().len() + TEMP_SUFFIX.len())
}

/// Whether `name` is one `temp_for` makes: `.<name>.<pid>.konak-restore.partial`.
fn is_temp_name(name: &str) -> bool {
    name.strip_prefix('.').and_then(|n| n.strip_suffix(TEMP_SUFFIX)).and_then(|n| n.rsplit_once('.')).is_some_and(|(_, pid)| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()))
}

/// Removes the temporary files (`temp_for`) a restore that ended in the middle left under `dir`, at
/// any depth; links and junctions are not followed. Only one restore runs at a time, so at its
/// start every such file is a leftover. Returns how many were removed.
fn sweep_temps(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    let mut n = 0;
    for e in entries.flatten() {
        let Ok(t) = e.file_type() else { continue };
        if t.is_dir() {
            n += sweep_temps(&e.path());
        } else if t.is_file() && e.file_name().to_str().is_some_and(is_temp_name) && std::fs::remove_file(e.path()).is_ok() {
            n += 1;
        }
    }
    n
}

/// Temporary name next to `dest`; `.partial` at the end, so a backup running meanwhile skips it.
fn temp_for(dest: &Path) -> PathBuf {
    let name = dest.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    dest.with_file_name(format!(".{name}.{}{TEMP_SUFFIX}", std::process::id()))
}

/// Writes one backed-up file into `root` at `rel` without ever deleting or overwriting a file:
/// - nothing there: written;
/// - a file with the same content: left alone (`Identical`), nothing is written;
/// - anything else: the existing one stays and the backed-up one is written as
///   `name (restored).ext` (or `name (restored 2).ext`, ...; one of those with the same content
///   counts as `Identical`).
///
/// The existing file is compared while the entry is read, so an identical file costs no write. A
/// file written gets `mtime` (Unix seconds; 0: unknown, the time of writing stays).
pub fn merge_file(root: &Path, rel: &str, data: &mut dyn Read, mtime: u64) -> Result<Merged, String> {
    let placed = safe_target(root, rel)?;
    let temp = temp_for(&placed.path);
    let result = merge_into(&placed.path, &temp, data, mtime);
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
thread_local! {
    /// Every backed-up time fails to be set, as on a FAT drive for a time before 1980.
    static MTIME_FAULT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Gives the written file `f` the backed-up modification time `mtime` (Unix seconds; 0: unknown).
/// A time that cannot be set (a FAT drive refuses one before 1980, a share refuses the attribute)
/// leaves the time of writing: the time is not worth the file, so the caller goes on (`keep_going`).
fn set_mtime(f: &std::fs::File, mtime: u64) -> io::Result<()> {
    if mtime == 0 {
        return Ok(());
    }
    #[cfg(test)]
    if MTIME_FAULT.get() {
        return Err(io::Error::from_raw_os_error(87));
    }
    f.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(mtime))
}

/// `set_mtime` for the file at `path`, opened for its attributes only.
fn set_mtime_at(path: &Path, mtime: u64) -> io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    /// FILE_WRITE_ATTRIBUTES
    const WRITE_ATTRIBUTES: u32 = 0x100;
    if mtime == 0 {
        return Ok(());
    }
    set_mtime(&std::fs::OpenOptions::new().access_mode(WRITE_ATTRIBUTES).open(path)?, mtime)
}

/// A backed-up time that could not be set is dropped, not the file (`set_mtime`).
fn keep_going(_time_set: io::Result<()>) {}

fn merge_into(dest: &Path, temp: &Path, data: &mut dyn Read, mtime: u64) -> Result<Merged, String> {
    let io_err = |e: io::Error| format!("{}: {e}", dest.display());
    let existing = match std::fs::symlink_metadata(dest) {
        Ok(m) => Some(m),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(io_err(e)),
    };
    match existing {
        None => {
            let mut out = std::fs::File::create_new(temp).map_err(io_err)?;
            io::copy(data, &mut out).map_err(io_err)?;
            keep_going(set_mtime(&out, mtime));
            out.sync_all().map_err(io_err)?;
            drop(out);
            match move_new(temp, dest) {
                Ok(()) => return Ok(Merged::Written),
                // Created meanwhile: treat it like any existing file.
                Err(e) if exists_error(&e) => {}
                Err(e) => return Err(io_err(e)),
            }
        }
        Some(m) if m.is_file() && !m.file_type().is_symlink() => {
            if write_if_different(dest, temp, data).map_err(io_err)? {
                return Ok(Merged::Identical);
            }
            keep_going(set_mtime_at(temp, mtime));
        }
        // A folder, a link: never written through; the backed-up file goes next to it.
        Some(_) => {
            let mut out = std::fs::File::create_new(temp).map_err(io_err)?;
            io::copy(data, &mut out).map_err(io_err)?;
            keep_going(set_mtime(&out, mtime));
        }
    }
    for n in 1..=1000 {
        let cand = restored_name(dest, n);
        match std::fs::symlink_metadata(&cand) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => match move_new(temp, &cand) {
                Ok(()) => return Ok(Merged::KeptBoth),
                Err(e) if exists_error(&e) => continue,
                Err(e) => return Err(io_err(e)),
            },
            Ok(m) if m.is_file() && !m.file_type().is_symlink() && same_content(temp, &cand).map_err(io_err)? => {
                let _ = std::fs::remove_file(temp);
                return Ok(Merged::Identical);
            }
            _ => continue,
        }
    }
    Err(format!("{}: too many restored copies", dest.display()))
}

/// `merge_file` for a folder the user chose to replace: the backed-up file takes `rel`. Nothing
/// there: written; the same content: left alone; a file with other content: renamed to
/// `name (before restore).ext` (the first free one) and the backed-up file written in its place.
/// Never deletes or overwrites a file; a folder or link at `rel` is merged as `merge_file` does.
pub fn replace_file(root: &Path, rel: &str, data: &mut dyn Read, mtime: u64) -> Result<Merged, String> {
    let placed = safe_target(root, rel)?;
    let dest = &placed.path;
    let is_file = std::fs::symlink_metadata(dest).is_ok_and(|m| m.is_file() && !m.file_type().is_symlink());
    if !is_file {
        return merge_file(root, rel, data, mtime);
    }
    let temp = temp_for(dest);
    let io_err = |e: io::Error| format!("{}: {e}", dest.display());
    let result = (|| {
        if write_if_different(dest, &temp, data).map_err(io_err)? {
            return Ok(Merged::Identical);
        }
        keep_going(set_mtime_at(&temp, mtime));
        for n in 1..=1000 {
            match move_new(dest, &tagged_name(dest, "before restore", n)) {
                Ok(()) => {
                    return match move_new(&temp, dest) {
                        Ok(()) => Ok(Merged::Replaced),
                        // Created meanwhile: the backed-up file goes next to it instead.
                        Err(e) if exists_error(&e) => (1..=1000).find_map(|k| match move_new(&temp, &restored_name(dest, k)) {
                            Ok(()) => Some(Ok(Merged::KeptBoth)),
                            Err(e) if exists_error(&e) => None,
                            Err(e) => Some(Err(io_err(e))),
                        }).unwrap_or_else(|| Err(format!("{}: too many restored copies", dest.display()))),
                        Err(e) => Err(io_err(e)),
                    };
                }
                Err(e) if exists_error(&e) => continue,
                Err(e) => return Err(io_err(e)),
            }
        }
        Err(format!("{}: too many earlier copies", dest.display()))
    })();
    if result.is_err() || matches!(result, Ok(Merged::Identical)) {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

/// A library file Explorer acts on (`disarmed`), written as `inert`: by `replace_file` with
/// `replace`, else by `merge_file`. When the file is here under its own name with the same content,
/// nothing is written (`Identical`): a `.disabled` copy beside it would only be a twin.
fn disarmed_file(root: &Path, rel: &str, inert: &str, replace: bool, data: &mut dyn Read, mtime: u64) -> Result<Merged, String> {
    let put = |data: &mut dyn Read| if replace { replace_file(root, inert, data, mtime) } else { merge_file(root, inert, data, mtime) };
    let placed = safe_target(root, rel)?;
    let active = &placed.path;
    if !std::fs::symlink_metadata(active).is_ok_and(|m| m.is_file() && !m.file_type().is_symlink()) {
        return put(data);
    }
    let temp = temp_for(active);
    let io_err = |e: io::Error| format!("{}: {e}", active.display());
    let result = match write_if_different(active, &temp, data).map_err(io_err) {
        Ok(true) => Ok(Merged::Identical),
        Ok(false) => std::fs::File::open(&temp).map_err(io_err).and_then(|mut f| put(&mut f)),
        Err(e) => Err(e),
    };
    let _ = std::fs::remove_file(&temp);
    result
}

/// Compares `data` with the file at `dest` as it is read. Returns true when they are the same;
/// otherwise `temp` holds all of `data` (the prefix that matched is copied from `dest`).
fn write_if_different(dest: &Path, temp: &Path, data: &mut dyn Read) -> io::Result<bool> {
    let mut ex = io::BufReader::new(std::fs::File::open(dest)?);
    let (mut buf, mut exbuf) = (vec![0u8; 1 << 16], vec![0u8; 1 << 16]);
    let mut matched = 0u64;
    let pending = loop {
        let n = read_full(data, &mut buf)?;
        let m = read_full(&mut ex, &mut exbuf[..n.max(1)])?;
        if n == 0 {
            if m == 0 {
                return Ok(true);
            }
            // The existing file is longer.
            break 0;
        }
        if m != n || buf[..n] != exbuf[..n] {
            break n;
        }
        matched += n as u64;
    };
    let mut out = std::fs::File::create_new(temp)?;
    io::copy(&mut std::fs::File::open(dest)?.take(matched), &mut out)?;
    out.write_all(&buf[..pending])?;
    io::copy(data, &mut out)?;
    out.sync_all()?;
    Ok(false)
}

// ---- Reading the file ------------------------------------------------------------------------------

/// Counts what is read through it, and remembers a read error, so a failed copy tells the
/// archive's errors (the file is damaged) from the target's. A cancelled run's reads fail.
struct Tracked<'a> {
    ctx: &'a Ctx<'a>,
    inner: &'a mut dyn Read,
    count: &'a Cell<u64>,
    error: Option<String>,
    /// Read to its end: a cancel after that does not make a finished entry a failed one.
    ended: bool,
}

impl Read for Tracked<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.ended {
            return Ok(0);
        }
        if self.ctx.cancelled() {
            self.error = Some(CANCELLED.into());
            return Err(io::Error::other(CANCELLED));
        }
        match self.inner.read(buf) {
            Ok(n) => {
                self.ended = n == 0 && !buf.is_empty();
                self.count.set(self.count.get() + n as u64);
                Ok(n)
            }
            Err(e) => {
                self.error = Some(e.to_string());
                Err(e)
            }
        }
    }
}

/// `path` opened for reading with others allowed to read only (no write, delete or rename).
fn hold(path: &Path) -> io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 1;
    std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(path)
}

/// The file as it was verified: a different size or time before the second pass means it changed
/// (kept for a share whose server does not enforce `hold`'s share mode).
fn stamp(path: &Path) -> Option<(u64, Option<std::time::SystemTime>)> {
    std::fs::metadata(path).ok().map(|m| (m.len(), m.modified().ok()))
}

struct Verified {
    manifest: Manifest,
    total: u64,
    ca: Option<(String, String)>,
    /// Every entry's path, size and hash, from `checksums.json`: the second read must find the same.
    entries: Vec<fmt::EntrySum>,
    /// Where things come in the file: each app's first entry, and the first entry of each
    /// library and of each app's content.
    order: Order,
    /// The entries the backup flagged as changed while it read them (`checksums.json`'s `skipped`).
    changed: Vec<String>,
}

#[derive(Default)]
struct Order {
    apps: Vec<(String, usize)>,
    libraries: BTreeMap<String, usize>,
    content: BTreeMap<String, usize>,
}

impl Order {
    fn note(&mut self, e: &Entry, index: usize) {
        match e {
            Entry::AppFolder { app, .. } | Entry::AppVolume { app, .. } if !self.apps.iter().any(|(a, _)| a == app) => self.apps.push((app.clone(), index)),
            Entry::Library { library, .. } => {
                self.libraries.entry(library.clone()).or_insert(index);
            }
            Entry::Content { app, .. } => {
                self.content.entry(app.clone()).or_insert(index);
            }
            _ => {}
        }
    }

    /// Whether the file has chosen user files after an entry of a chosen app that uses them (its
    /// own content; a library its definition mounts), as backups write them: then the folders
    /// need a pass of their own before the apps start.
    /// Which libraries an app mounts comes from its record in the file (`in_file`), so an app the
    /// catalog lacks counts too; without one, from its catalog entry.
    fn folders_late(&self, req: &Request, in_file: &[AppManifest]) -> bool {
        let app_before = |first: usize, uses: &dyn Fn(&str) -> bool| self.apps.iter().any(|(id, i)| *i < first && req.apps.contains(id) && uses(id));
        let library = |l: &String| self.libraries.get(l).is_some_and(|&f| app_before(f, &|id| mounts_library(in_file, id, l)));
        let content = |a: &String| self.content.get(a).is_some_and(|&f| app_before(f, &|id| id == a));
        req.libraries.iter().any(library) || req.content.iter().any(content)
    }
}

/// Whether app `id` mounts library `l`: by the storage of its record in the file (read leniently,
/// any format), else by its catalog entry.
fn mounts_library(in_file: &[AppManifest], id: &str, l: &str) -> bool {
    let storage = in_file.iter().find(|a| a.id == id).and_then(|a| a.record.as_ref()).and_then(|r| r.get("definition")?.get("storage")?.as_object().cloned());
    match storage {
        Some(entries) => entries.values().any(|e| e.get("role").and_then(|r| r.as_str()) == Some("library") && e.get("library").and_then(|x| x.as_str()) == Some(l)),
        None => catalog::get(id).is_some_and(|m| m.uses_library(l)),
    }
}

/// How the backup's `skipped` names an entry that is in the file but changed while it was read.
const CHANGED_WHILE_READ: &str = " (changed while it was read)";

fn verify(backup: fmt::Backup, ctx: &Ctx) -> Result<Verified, Failed> {
    let manifest = backup.manifest.clone();
    // The manifest's own numbers, which a crafted file may push past u64: saturated.
    let estimate = manifest.apps.iter().map(|a| a.size_bytes).chain(manifest.libraries.values().copied()).chain(manifest.content.values().copied()).fold(0u64, u64::saturating_add);
    ctx.total.set(estimate);
    let count = Cell::new(0u64);
    let (mut crt, mut key) = (None, None);
    let mut order = Order::default();
    let mut index = 0;
    let sums = backup
        .for_each_entry(|e, _, r| {
            order.note(e, index);
            index += 1;
            let mut body = vec![];
            let mut t = Tracked { ctx, inner: r, count: &count, error: None, ended: false };
            match e {
                Entry::Konak(p) if p == "ca/root.crt" || p == "ca/root.key" => {
                    (&mut t).take(1 << 20).read_to_end(&mut body).map_err(|e| e.to_string())?;
                }
                _ => {
                    io::copy(&mut t, &mut io::sink()).map_err(|e| e.to_string())?;
                }
            }
            match e {
                Entry::Konak(p) if p == "ca/root.crt" => crt = String::from_utf8(body).ok(),
                Entry::Konak(p) if p == "ca/root.key" => key = String::from_utf8(body).ok(),
                _ => {}
            }
            ctx.bytes(VERIFY, None, count.get());
            Ok(())
        })
        .map_err(|e| {
            if ctx.stopped.get() {
                return fail(VERIFY, CANCELLED);
            }
            // A read error inside the callback is the archive's: report it as damaged.
            let code = if e.code == "backup_restore_failed" { "backup_damaged" } else { e.code };
            log(ctx.paths, &format!("restore: {code}: {}", e.detail));
            fail(VERIFY, format!("{code}: {}", e.detail))
        })?;
    let total = sums.entries.iter().skip(1).map(|e| e.size).sum();
    let changed = sums.skipped.iter().filter_map(|s| s.strip_suffix(CHANGED_WHILE_READ)).map(String::from).collect();
    Ok(Verified { manifest, total, ca: crt.zip(key), entries: sums.entries, order, changed })
}

// ---- The run ---------------------------------------------------------------------------------------

/// Progress events, at most twice a second for byte counts.
struct Ctx<'a> {
    paths: &'a Paths,
    host: &'a dyn Host,
    total: Cell<u64>,
    last: Cell<Option<Instant>>,
    /// The run saw the user's cancel and ends because of it. One that comes when nothing is left to
    /// stop is never seen: the run ends as done.
    stopped: Cell<bool>,
}

impl Ctx<'_> {
    fn cancelled(&self) -> bool {
        if self.host.cancelled() {
            self.stopped.set(true);
        }
        self.stopped.get()
    }
    fn step(&self, step: &'static str, app: Option<&str>, done: u64) {
        self.last.set(Some(Instant::now()));
        let total = self.total.get();
        self.host.progress(&Progress { state: "running", step, app: app.map(String::from), done_bytes: Some(done.min(total)), total_bytes: Some(total), error: None, detail: None, summary: None });
    }
    fn bytes(&self, step: &'static str, app: Option<&str>, done: u64) {
        if self.last.get().is_none_or(|t| t.elapsed() >= Duration::from_millis(500)) {
            self.step(step, app, done);
        }
    }
}

/// The apps the running restores bring back (themselves or their files), by Konak home (one in
/// Konak; tests run several restores at once, each with its own home).
static RESTORING: std::sync::Mutex<Vec<(PathBuf, Vec<String>)>> = std::sync::Mutex::new(Vec::new());

/// A running restore's apps in `RESTORING`; taken out when dropped (also when the run panics).
pub(crate) struct Restoring(PathBuf);

impl Restoring {
    pub(crate) fn new(paths: &Paths, ids: &[String]) -> Restoring {
        RESTORING.lock().unwrap_or_else(|e| e.into_inner()).push((paths.home.clone(), ids.to_vec()));
        Restoring(paths.home.clone())
    }
}

impl Drop for Restoring {
    fn drop(&mut self) {
        let mut all = RESTORING.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = all.iter().position(|(home, _)| *home == self.0) {
            all.remove(i);
        }
    }
}

/// A restore that runs now brings app `id` back, itself or its files: an install of it is refused
/// meanwhile (`apps::install`).
pub(crate) fn restoring_app(paths: &Paths, id: &str) -> bool {
    RESTORING.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|(home, ids)| *home == paths.home && ids.iter().any(|i| i == id))
}

fn chosen_something(req: &Request) -> bool {
    !req.apps.is_empty() || !req.libraries.is_empty() || !req.content.is_empty() || req.ca
}

/// The quick checks `restore_backup` answers at once.
pub fn precheck(paths: &Paths, req: &Request) -> Result<(), String> {
    if crate::backup::running() {
        return Err(crate::backup::busy_code());
    }
    if !State::try_load(paths)?.done {
        return Err("backup_not_set_up".into());
    }
    if !chosen_something(req) {
        return Err("restore_nothing_chosen".into());
    }
    // Before anything opens the path (`wsl_path` resolves it): opening a share signs in to its host.
    if settings::remote_unc(&req.path) {
        return Err("backup_path_not_lan".into());
    }
    if settings::wsl_path(&req.path) {
        return Err("backup_path_refused".into());
    }
    if !fmt::has_magic(Path::new(&req.path)) {
        return Err(if Path::new(&req.path).is_file() { "backup_not_konak" } else { "backup_unreadable" }.into());
    }
    Ok(())
}

fn password(paths: &Paths, given: &SecretString) -> Result<SecretString, String> {
    use age::secrecy::ExposeSecret;
    if given.expose_secret().is_empty() {
        settings::password(paths)?.ok_or_else(|| "backup_no_password".to_string())
    } else {
        Ok(given.clone())
    }
}

/// One restore, start to end. `_guard` proves no backup or other restore runs. The result goes to
/// `host` as the final `done` (everything chosen was restored) or `failed` event, with the summary.
/// A run's failure is returned (and sent) as a code, its technical text as the event's `detail`.
pub fn run(paths: &Paths, host: &dyn Host, target: &dyn Target, _guard: &Guard, req: &Request) -> Result<Summary, Failed> {
    let t0 = Instant::now();
    let _marker = crate::backup::RunMarker::new(paths, "restore");
    let _restoring = Restoring::new(paths, &req.apps.iter().chain(&req.content).cloned().collect::<Vec<_>>());
    load_redactor(target, &[]);
    let ctx = Ctx { paths, host, total: Cell::new(0), last: Cell::new(None), stopped: Cell::new(false) };
    let mut summary = Summary::default();
    let result = run_steps(&ctx, target, req, &mut summary);
    let was_cancelled = result.as_ref().is_err_and(|f| f.error == CANCELLED);
    if was_cancelled {
        for id in &req.apps {
            if !summary.restored.iter().any(|r| &r.id == id) && !summary.failed.iter().any(|f| &f.id == id) {
                summary.failed.push(app_failure(id, CANCELLED, None));
            }
        }
        // Cancelled before the first file: nothing of the chosen folders is back.
        if result.as_ref().is_err_and(|f| f.step == VERIFY) {
            for l in &req.libraries {
                summary.libraries.entry(l.clone()).or_default().unfinished = true;
            }
            for a in &req.content {
                summary.content.entry(a.clone()).or_default().unfinished = true;
            }
        }
    }
    let (error, detail) = match &result {
        Err(f) => {
            let (code, detail) = crate::redact::code_and_detail(&REDACTOR.with(|c| c.borrow().apply(&f.error)), "backup_restore_failed");
            (Some(code), detail)
        }
        Ok(()) if !summary.failed.is_empty() || summary.libraries.values().chain(summary.content.values()).any(|f| f.failed > 0) => (Some("restore_some_failed".to_string()), None),
        Ok(()) => (None, None),
    };
    log(paths, &format!("restore finished in {:.0} s: {}", t0.elapsed().as_secs_f64(), serde_json::to_string(&summary).unwrap_or_default()));
    let (state, step) = match (&result, &error) {
        (Err(f), _) if was_cancelled => ("cancelled", f.step),
        (Err(f), _) => ("failed", f.step),
        (Ok(()), Some(_)) => ("failed", DONE),
        (Ok(()), None) => ("done", DONE),
    };
    if let Some(e) = &error {
        log(paths, &format!("restore {state} at {step}: {e}{}", detail.as_deref().map(|d| format!(" ({d})")).unwrap_or_default()));
    }
    host.progress(&Progress { state, step, app: None, done_bytes: Some(ctx.total.get()), total_bytes: Some(ctx.total.get()), error: error.clone(), detail, summary: Some(summary.clone()) });
    match result {
        Ok(()) => Ok(summary),
        Err(f) => Err(Failed { step: f.step, error: error.unwrap_or_default() }),
    }
}

/// Whether the backup's entry at `path` is something `req` brings back.
fn chosen_entry(req: &Request, path: &str) -> bool {
    match fmt::parse_entry(path) {
        Some(Entry::AppFolder { app, .. } | Entry::AppVolume { app, .. }) => req.apps.contains(&app),
        Some(Entry::Library { library, .. }) => req.libraries.contains(&library),
        Some(Entry::Content { app, .. }) => req.content.contains(&app),
        _ => false,
    }
}

/// The request as far as the backup can serve it: user files and the CA only when it has them.
fn narrowed(req: &Request, m: &Manifest) -> Request {
    Request {
        libraries: req.libraries.iter().filter(|l| m.libraries.contains_key(*l)).cloned().collect(),
        content: req.content.iter().filter(|a| m.content.contains_key(*a)).cloned().collect(),
        ca: req.ca && m.konak_files.iter().any(|f| f == "ca/root.crt"),
        ..req.clone()
    }
}

/// Where each chosen app's content goes on this PC: its content folders by storage variable, from
/// the app's definition in the backup (as a restore of the app uses it) and this PC's record of it,
/// else the defaults (`records::local_storage_paths`), never the backup's paths. An app whose
/// definition cannot be used gets the reason instead.
fn content_roots(paths: &Paths, m: &Manifest, req: &Request, own: bool) -> BTreeMap<String, Result<BTreeMap<String, String>, String>> {
    req.content
        .iter()
        .map(|id| {
            let roots = m.apps.iter().find(|a| &a.id == id).ok_or_else(|| "restore_app_not_in_backup".to_string()).and_then(|am| restore_definition(am, own, m.format)).map(|(def, _)| local_folders(paths, &def, req));
            (id.clone(), roots)
        })
        .collect()
}

/// App `id` has no record here: not installed, and no data a removal kept.
fn new_here(paths: &Paths, id: &str) -> bool {
    matches!(records::load(paths, id), Ok(records::Loaded::Missing))
}

/// The content folders of `def` on this PC in this restore: the ones chosen for it while it is
/// still new here (`Request::content_folders`, checked by `chosen_folders`), else its record's or
/// the defaults (`records::local_storage_paths`).
fn local_folders(paths: &Paths, def: &AppDef, req: &Request) -> BTreeMap<String, String> {
    match req.content_folders.get(def.id()) {
        Some(chosen) if new_here(paths, def.id()) => records::content_folders(paths, def, chosen),
        _ => records::local_storage_paths(paths, def),
    }
}

/// The apps of `req` (restored themselves, or only their files) that are not installed but have a
/// record here (data a removal kept) whose content folder holds Windows or app secrets now
/// (`apps::kept_folders_allowed`: `install_folder_sensitive: <folder>`, `folder_sensitive_unknown`):
/// their files would be written there and the app mounted there. Refused before anything changes;
/// the way out is Start afresh. An installed app keeps its folder (it runs on it already).
fn kept_folder_refusals(paths: &Paths, state: &State, req: &Request) -> Vec<AppFailure> {
    let mut ids: Vec<&String> = req.apps.iter().chain(&req.content).collect();
    ids.sort();
    ids.dedup();
    ids.into_iter()
        .filter(|id| !state.apps.iter().any(|a| &a.id == *id))
        .filter_map(|id| {
            let Ok(records::Loaded::Known(rec)) = records::load(paths, id) else { return None };
            let folders = records::content_folders(paths, &rec.definition, &rec.storage_paths);
            // The folder stays in the code: the panel words it with it (`errorText`).
            apps::kept_folders_allowed(&folders).err().map(|error| AppFailure { id: id.clone(), error, detail: None, log: None })
        })
        .collect()
}

/// App -> content variable -> Windows folder.
type AppFolders = BTreeMap<String, BTreeMap<String, String>>;

/// The folders of `req.content_folders` this restore uses, the holds on them, and the apps they
/// refuse. Only an app restored itself (in `req.apps`) and new to this PC keeps its choice: its
/// record saves it. Another app's is dropped: an installed one or one with a kept record keeps its
/// folders, and the files of an app restored without it go to the default its install will suggest.
/// Each choice is checked as a new install's (`apps::new_record`: `install_folder_invalid`,
/// `install_folder_sensitive`, `install_folder_conflict: <folder>`), against the other apps'
/// choices in this restore, and held as a running install's folders are (`apps::hold_for_restore`),
/// so an install started during the restore cannot take them (`install_folder_conflict:
/// <folder>`). The holds last until they are dropped, at the end of the run. An app whose
/// definition cannot be used is left to the checks that refuse it.
fn chosen_folders(paths: &Paths, m: &Manifest, req: &Request, own: bool) -> (AppFolders, Vec<apps::FolderClaim>, Vec<AppFailure>) {
    let overlap = |a: &str, b: &str| crate::settings::inside(Path::new(a), Path::new(b)) || crate::settings::inside(Path::new(b), Path::new(a));
    let mut ok: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut claims = vec![];
    let mut refused = vec![];
    for (id, chosen) in &req.content_folders {
        if chosen.is_empty() {
            continue;
        }
        if !req.apps.contains(id) {
            log(paths, &format!("restore {id}: the app itself is not restored; its files go to its default folder, not the one passed"));
            continue;
        }
        if !new_here(paths, id) {
            log(paths, &format!("restore {id}: has a record here; the folders passed for it are not used"));
            continue;
        }
        let Some(Ok((def, _))) = m.apps.iter().find(|a| &a.id == id).map(|am| restore_definition(am, own, m.format)) else { continue };
        let checked = apps::new_record(paths, &def, chosen).and_then(|rec| {
            let taken: Vec<&String> = ok.values().flat_map(|o| o.values()).collect();
            match chosen.values().find(|f| taken.iter().any(|t| overlap(f, t))) {
                Some(f) => Err(format!("install_folder_conflict: {f}")),
                None => apps::hold_for_restore(paths, &def, chosen, &rec),
            }
        });
        match checked {
            Ok(claim) => {
                claims.push(claim);
                ok.insert(id.clone(), chosen.clone());
            }
            // The folder stays in the code: the panel words it with it (`errorText`).
            Err(error) => refused.push(AppFailure { id: id.clone(), error, detail: None, log: None }),
        }
    }
    (ok, claims, refused)
}

/// For `inspect_backup`: the folder the restore dialog suggests for each content entry of each app
/// of `m` new to this PC (`new_here`): for this PC's own backup (`own_backup`) the recorded folder
/// when it is a folder on this PC, else the default. A backup made elsewhere gets the default
/// only: its record could name any folder here, which the app would then run on with that
/// backup's data. An app with a record here keeps its folders and is not named, nor is one without
/// content entries or whose definition cannot be used.
pub(crate) fn suggested_folders(paths: &Paths, m: &Manifest) -> BTreeMap<String, BTreeMap<String, String>> {
    let own = own_backup(paths, m);
    m.apps
        .iter()
        .filter(|am| new_here(paths, &am.id))
        .filter_map(|am| {
            let (def, _) = restore_definition(am, own, m.format).ok()?;
            // This PC's own record as it is: its folder is suggested when it is a folder here (the
            // restore checks it again).
            let recorded: BTreeMap<String, String> = am.record.as_ref().filter(|_| own).and_then(|r| serde_json::from_value(r.get("storage_paths")?.clone()).ok()).unwrap_or_default();
            let here: BTreeMap<String, String> = recorded.into_iter().filter(|(_, f)| records::windows_folder_ok(f) && Path::new(f).is_dir()).collect();
            let folders = records::content_folders(paths, &def, &here);
            (!folders.is_empty()).then(|| (am.id.clone(), folders))
        })
        .collect()
}

/// The `after_state_rewind` hook of an app with user files of its own (a content folder, a library
/// it writes to): whenever its state comes back, its database may describe files that changed
/// meanwhile, whatever this restore brought back with it (a rescan is idempotent).
fn rewind_hook(def: &AppDef) -> Option<&str> {
    let user_files = def.storage().values().any(|s| matches!(s, catalog::Storage::Content { .. } | catalog::Storage::Library { access: catalog::Access::Rw, .. }));
    def.hook(Moment::AfterRewind).filter(|_| user_files)
}

/// The chosen apps the restore would refuse, told from the manifest, the app's definition (the
/// backup's record, or the catalog's entry for a backup without one), `state.json` and a probe of
/// the distro, before the long read of the file: not in the backup, without a definition
/// (`unknown_app`), a record that is not valid (`backup_damaged`), an app backed up before Konak's
/// storage change (`restore_legacy_app`), made with newer images than that
/// definition's (`restore_app_newer`), or installed here
/// (`restore_app_exists`) or data of it left in the distro (`restore_app_data_left`, after a
/// removal that kept the data) without `replace`. A record of a newer format
/// (`restore_record_newer`), of a revision above this catalog's (`restore_update_konak_first`) or
/// that cannot be trusted (`restore_record_not_trusted`),
/// and a replaced app whose record here is newer or unreadable
/// (`record_newer`, `record_unreadable`), are left to the app's own turn, so the
/// other apps are still restored. Each app's turn checks again later (`Walk::begin`).
/// `own`: the backup was made by this Konak install (`own_backup`).
fn refusals(target: &dyn Target, state: &State, m: &Manifest, req: &Request, own: bool, unfinished_update: Option<&str>) -> Vec<AppFailure> {
    let refused = |id: &str| -> Option<String> {
        // An update or Undo of this app did not finish: its recovery would rewind the app's state
        // over whatever this restore writes.
        if unfinished_update == Some(id) {
            return Some("update_unfinished".into());
        }
        let Some(mut am) = m.apps.iter().find(|a| a.id == id).cloned() else { return Some("restore_app_not_in_backup".into()) };
        // A record of a newer format is that app's own failure, told in its turn: the other apps
        // of the request are still restored.
        let cm = match restore_definition(&am, own, m.format) {
            Ok((def, ..)) => def,
            Err(e) if ["restore_record_newer", "restore_update_konak_first", "restore_record_not_trusted"].contains(&e.as_str()) => return None,
            Err(e) => return Some(e),
        };
        if let Some(newer) = image_versions(&cm, &am).newer.first() {
            return Some(format!("restore_app_newer: {newer}"));
        }
        catalog_volumes(&cm, &mut am);
        if req.replace.iter().any(|r| r == id) {
            return None;
        }
        if state.apps.iter().any(|a| a.id == id) {
            return Some("restore_app_exists".into());
        }
        let volumes: Vec<&str> = am.volumes.iter().map(|v| v.podman_name.as_str()).collect();
        // A probe that fails is left to the app's turn, which probes again.
        target.probe(id, &volumes).is_ok_and(|p| p.folder || p.volumes).then(|| "restore_app_data_left".into())
    };
    req.apps.iter().filter_map(|id| refused(id).map(|e| app_failure(id, &e, None))).collect()
}

fn run_steps(ctx: &Ctx, target: &dyn Target, req: &Request, summary: &mut Summary) -> Result<(), Failed> {
    let paths = ctx.paths;
    ctx.step(CHECK, None, 0);
    let state = State::try_load(paths).map_err(|e| fail(CHECK, e))?;
    if !state.done {
        return Err(fail(CHECK, "backup_not_set_up"));
    }
    let pw = password(paths, &req.password).map_err(|e| fail(CHECK, e))?;
    // An earlier turn that did not finish (its rollback failed at the last start): tried again
    // now; while it stays, no restore runs, so its record is never overwritten.
    if inflight_file(paths).is_file() {
        let left = recover_turn(paths, target, true);
        if inflight_file(paths).is_file() {
            let why = match left {
                Some((id, Err(e))) => format!("{id}: {e}"),
                Some((id, Ok(_))) => format!("{id}: the record of the earlier restore could not be removed"),
                None => "the record of the earlier restore cannot be read".into(),
            };
            return Err(fail(CHECK, format!("restore_aside_exists: {why}")));
        }
        // Said whatever happens next: a check that fails below has not left everything as it was.
        if let Some((_, Ok(note))) = left {
            summary.notes.push(note);
        }
    }
    let file = Path::new(&req.path);
    let before = stamp(file);
    // Every read goes through this one handle, which lets others read the file but not write,
    // delete or rename it until the restore ends: the second pass reads the file that was verified.
    // On a share whose server ignores that, each entry is checked again as it is read.
    let held = hold(file).map_err(|e| {
        log(paths, &format!("restore: cannot open {}: {e}", file.display()));
        // ERROR_SHARING_VIOLATION: another program has it open for writing.
        fail(CHECK, if e.raw_os_error() == Some(32) { "backup_in_use" } else { "backup_unreadable" })
    })?;
    let reopen = || -> Result<fmt::Backup, fmt::ReadError> {
        let mut f = held.try_clone().map_err(|e| fmt::ReadError::new("backup_unreadable", e.to_string()))?;
        f.seek(io::SeekFrom::Start(0)).map_err(|e| fmt::ReadError::new("backup_unreadable", e.to_string()))?;
        fmt::open_file(f, &pw)
    };
    // A wrong password fails here, at the age header (one scrypt), long before the full read.
    let backup = reopen().map_err(|e| {
        log(paths, &format!("restore: {e}"));
        fail(CHECK, e.code)
    })?;
    let req = &narrowed(req, &backup.manifest);
    let own = own_backup(paths, &backup.manifest);
    let mut refused = refusals(target, &state, &backup.manifest, req, own, crate::update::inflight_app(paths).as_deref());
    // Held until this function returns: the records of the restored apps are saved by then.
    let (folders, _claims, bad_folders) = chosen_folders(paths, &backup.manifest, req, own);
    refused.extend(bad_folders);
    refused.extend(kept_folder_refusals(paths, &state, req).into_iter().filter(|f| !refused.iter().any(|r| r.id == f.id)).collect::<Vec<_>>());
    let req = &Request { content_folders: folders, ..req.clone() };
    if let Some(first) = refused.first() {
        let code = first.error.clone();
        log(paths, &format!("restore: refused before reading the file: {:?}", refused.iter().map(|f| (&f.id, &f.error)).collect::<Vec<_>>()));
        summary.failed = refused;
        return Err(fail(CHECK, code));
    }
    for am in backup.manifest.apps.iter().filter(|a| req.apps.contains(&a.id)) {
        let older = restore_definition(am, own, backup.manifest.format).map(|(def, ..)| image_versions(&def, am).older).unwrap_or_default();
        if !older.is_empty() {
            log(paths, &format!("restore {}: made with older images this Konak's cannot take over by themselves: {older:?}", am.id));
            if !summary.notes.contains(&"restore_app_older") {
                summary.notes.push("restore_app_older");
            }
        }
    }
    if !chosen_something(req) {
        return Err(fail(CHECK, "restore_nothing_chosen"));
    }

    let roots = content_roots(paths, &backup.manifest, req, own);

    ctx.step(VERIFY, None, 0);
    let v = verify(backup, ctx)?;
    log(
        paths,
        &format!(
            "restore: {} verified ({} apps in it; chosen {:?}, replace {:?}, libraries {:?} (replace {:?}), content {:?} (replace {:?}))",
            file.display(),
            v.manifest.apps.len(),
            req.apps,
            req.replace,
            req.libraries,
            req.replace_libraries,
            req.content,
            req.replace_content
        ),
    );
    let sizes: Vec<(String, u64)> = v.entries.iter().map(|e| (e.path.clone(), e.size)).collect();
    check_space(paths, target, req, &roots, &sizes).map_err(|e| fail(CHECK, e))?;

    // What an earlier restore that ended in the middle left in the folders this one writes to.
    let folders = req.libraries.iter().filter_map(|l| paths.library(l).cloned()).chain(roots.values().filter_map(|r| r.as_ref().ok()).flat_map(|r| r.values().map(PathBuf::from)));
    for dir in folders {
        let n = sweep_temps(&dir);
        if n > 0 {
            log(paths, &format!("restore: removed {n} temporary files an earlier restore left in {}", dir.display()));
        }
    }

    if ctx.cancelled() {
        return Err(fail(VERIFY, CANCELLED));
    }
    ctx.step(KONAK, None, 0);
    restore_ca(paths, ctx.host, target, &v, req.ca, state.apps.is_empty(), summary);
    if v.manifest.konak_files.iter().any(|f| f == "settings.json") {
        summary.notes.push("restore_settings_kept");
    }

    // The second read, in archive order; user files first in a pass of their own when an app that
    // uses them comes before them in the file.
    let passes = if v.order.folders_late(req, &v.manifest.apps) {
        log(paths, "restore: user files come after the apps in this file; restoring them first in a pass of their own");
        vec![Request { apps: vec![], ca: false, ..req.clone() }, Request { libraries: vec![], content: vec![], ..req.clone() }]
    } else {
        vec![req.clone()]
    };
    ctx.total.set(v.total * passes.len() as u64);
    let count = Cell::new(0u64);
    let mut seen = vec![];
    let mut walked = Ok(());
    let mut disarmed = Disarmed::default();
    for (i, pass) in passes.iter().enumerate() {
        if stamp(file) != before {
            return Err(fail(VERIFY, "restore_file_changed"));
        }
        let backup = reopen().map_err(|e| fail(VERIFY, e.code))?;
        let mut walk = Walk { ctx, target, req: pass, roots: &roots, manifest: &v.manifest, changed: &v.changed, count: &count, current: Current::None, seen: vec![], summary, case_flag_logged: false, rollback_failed: false, disarmed: &mut disarmed };
        let mut read = 0;
        // Each entry is checked against the verified one as it is read, before the next is handed
        // out (so before the app it ends is committed): a share that serves other bytes the
        // second time fails the run as `restore_file_changed`.
        walked = backup.for_each_entry_again(&v.entries, |e, _, mtime, r| walk.entry(e, mtime, r).inspect(|()| read += 1)).map(|_| ());
        match &walked {
            Ok(()) => walk.end_current(),
            Err(e) => {
                walk.fail_current(if e.code == "restore_file_changed" { e.code } else if ctx.stopped.get() { CANCELLED } else { "backup_damaged" }.into());
                log(paths, &format!("restore: the second read ended: {e}"));
            }
        }
        seen.append(&mut walk.seen);
        // A cancel that found only what was not chosen left to read stopped nothing. (The first
        // verified entry is the manifest, which the walk is not given.)
        let left = |req: &Request, from: usize| v.entries.iter().skip(from).any(|e| chosen_entry(req, &e.path));
        if ctx.stopped.get() && !summary.failed.iter().any(|f| [CANCELLED, PUT_BACK_FAILED, OLD_NOT_STARTED].contains(&f.error.as_str())) && !left(pass, 1 + read) && !passes[i + 1..].iter().any(|p| left(p, 1)) {
            ctx.stopped.set(false);
            walked = Ok(());
            break;
        }
        if walked.is_err() || ctx.stopped.get() {
            for e in v.entries.iter().skip(1 + read).filter(|e| chosen_entry(pass, &e.path)) {
                match fmt::parse_entry(&e.path) {
                    Some(Entry::Library { library, .. }) => summary.libraries.entry(library).or_default().unfinished = true,
                    Some(Entry::Content { app, .. }) => summary.content.entry(app).or_default().unfinished = true,
                    _ => {}
                }
            }
            break;
        }
    }
    for (app, results) in [(false, &summary.libraries), (true, &summary.content)] {
        for (key, r) in results {
            let label = folder_label(app.then_some(key.as_str()), key);
            log(paths, &format!("restore {label}: {} written, {} identical, {} kept both, {} replaced, {} failed", r.written, r.identical, r.kept_both, r.replaced, r.failed));
        }
    }
    if let Some(first) = &disarmed.first {
        log(paths, &format!("restore: {} files Explorer would act on by itself are restored with .disabled added (the first: {first})", disarmed.count));
        summary.notes.push("restore_shell_files_disabled");
    }
    if ctx.stopped.get() && !walked.as_ref().is_err_and(|e| e.code == "restore_file_changed") {
        return Err(fail(APP, CANCELLED));
    }
    for id in &req.apps {
        if !seen.contains(id) && !summary.failed.iter().any(|f| &f.id == id) {
            summary.failed.push(app_failure(id, "restore_app_not_in_backup", None));
        }
    }
    walked.map_err(|e| fail(VERIFY, if e.code == "backup_restore_failed" { "backup_damaged" } else { e.code }))
}

/// What a restore writes, per destination: the distro (the chosen apps' folders and volumes, once:
/// `restore_bytes`) and the Windows folders of the chosen user files. The sizes are the archive's,
/// so a merge that finds identical files needs less. `restore_no_space` when a destination lacks room for its part plus
/// a margin; nothing has been changed then (`short_of_space`).
fn check_space(paths: &Paths, target: &dyn Target, req: &Request, roots: &BTreeMap<String, Result<BTreeMap<String, String>, String>>, sizes: &[(String, u64)]) -> Result<(), String> {
    let mut per_app: BTreeMap<String, u64> = BTreeMap::new();
    let mut folders: Vec<(PathBuf, u64)> = vec![];
    let mut add = |dir: PathBuf, size: u64| match folders.iter_mut().find(|(d, _)| *d == dir) {
        Some(f) => f.1 += size,
        None => folders.push((dir, size)),
    };
    for (path, size) in sizes {
        match fmt::parse_entry(path) {
            Some(Entry::AppFolder { app, .. } | Entry::AppVolume { app, .. }) if req.apps.contains(&app) => *per_app.entry(app).or_default() += size,
            Some(Entry::Library { library, .. }) if req.libraries.contains(&library) => {
                if let Some(dir) = paths.library(&library) {
                    add(dir.clone(), *size);
                }
            }
            Some(Entry::Content { app, var, .. }) => {
                if let Some(Ok(roots)) = roots.get(&app) {
                    if let Some(dir) = roots.get(&var) {
                        add(PathBuf::from(dir), *size);
                    }
                }
            }
            _ => {}
        }
    }
    let others: Vec<(&Path, u64)> = folders.iter().map(|(d, n)| (d.as_path(), *n)).collect();
    // Apps are restored one after another, each staged inside the state store and renamed into
    // place: every app's data is written once.
    let apps = per_app.values().sum::<u64>();
    match short_of_space(paths, apps, &others, &|| target.distro_free(), &|d| target.windows_free(d))? {
        None => Ok(()),
        Some(why) => {
            log(paths, &format!("restore: {why}"));
            Err("restore_no_space".into())
        }
    }
}

/// The distro room a restore of `apps` bytes of app data needs: the archive is unpacked in a staging
/// subvolume inside the state store and renamed into place, so the data is written once, plus
/// `DISTRO_MARGIN` for the running apps' databases. Too little room fills the outer disk under the
/// store, and btrfs then turns every app's state read-only.
pub(crate) fn restore_bytes(apps: u64) -> u64 {
    apps.saturating_add(DISTRO_MARGIN)
}

/// The room a restore needs: `apps` bytes of app data into the distro, and `others` bytes into
/// Windows folders (Photos, Media).
///
/// The apps' part needs room inside the distro (its ext4): `restore_bytes`, and also on the
/// Windows volume of the distro's VHDX, which grows (and never shrinks), with the distro's margin on
/// top, since a full volume stops every app's database. Parts on one Windows volume count together,
/// with `backup::SPACE_MARGIN` once per volume. `Ok(Some(why))` names the destination that lacks room.
pub(crate) fn short_of_space(
    paths: &Paths,
    apps: u64,
    others: &[(&Path, u64)],
    distro_free: &dyn Fn() -> Result<u64, String>,
    windows_free: &dyn Fn(&Path) -> Result<u64, String>,
) -> Result<Option<String>, String> {
    if apps > 0 {
        let free = distro_free()?;
        if free < restore_bytes(apps) {
            return Ok(Some(format!("{free} bytes free in the distro, {apps} needed plus a margin")));
        }
    }
    let volume = |p: &Path| p.ancestors().last().map(|r| r.to_string_lossy().to_lowercase());
    let distro_dir = paths.distro_dir();
    let mut wanted: Vec<(&Path, u64, u64)> = vec![];
    let parts = std::iter::once((distro_dir.as_path(), apps, DISTRO_MARGIN)).chain(others.iter().map(|(d, n)| (*d, *n, 0)));
    for (dir, need, margin) in parts {
        if need == 0 {
            continue;
        }
        match wanted.iter_mut().find(|(d, _, _)| volume(d) == volume(dir)) {
            Some(w) => {
                w.1 = w.1.saturating_add(need);
                w.2 += margin;
            }
            None => wanted.push((dir, need, margin)),
        }
    }
    for (dir, need, margin) in wanted {
        let free = windows_free(dir)?;
        if free < need.saturating_add(margin).saturating_add(crate::backup::SPACE_MARGIN) {
            return Ok(Some(format!("{free} bytes free for {}, {need} needed plus a margin", dir.display())));
        }
    }
    Ok(None)
}

fn restore_ca(paths: &Paths, host: &dyn Host, target: &dyn Target, v: &Verified, chosen: bool, fresh: bool, summary: &mut Summary) {
    let Some((crt, key)) = &v.ca else { return };
    let current = std::fs::read_to_string(paths.ca_cert()).ok().filter(|_| paths.ca_key().is_file());
    let same = current.as_deref().and_then(crate::ca::restored_fingerprint).is_some_and(|f| Some(f) == crate::ca::restored_fingerprint(crt));
    match ca_action(chosen, same, fresh) {
        CaAction::Nothing => {}
        CaAction::Keep => {
            log(paths, "restore: this Konak's root CA differs from the backup's and is in use; kept");
            summary.notes.push("restore_ca_kept");
        }
        CaAction::Install => match crate::ca::check_restored_root(crt, key) {
            Err(e) => {
                log(paths, &format!("restore: the backup's root CA is not a Konak root ({e}); not restored"));
                summary.notes.push("restore_ca_invalid");
            }
            Ok(root) => match target.untrust_old_root() {
                Err(e) => {
                    log(paths, &format!("restore: the root CA was not restored: {e}"));
                    summary.notes.push("restore_ca_failed");
                }
                Ok(did) => {
                    log(paths, &format!("restore: {did}"));
                    match crate::ca::install_root(paths, &root) {
                        Ok(()) => {
                            log(paths, &format!("restore: root CA {} installed", root.fingerprint));
                            summary.notes.push("restore_ca_restored");
                            host.ca_changed();
                        }
                        Err(e) => {
                            log(paths, &format!("restore: the root CA was not restored: {e}"));
                            // The current root stays in use: trusted again if it was untrusted above.
                            match (did == crate::ca::UNTRUSTED).then(|| target.trust_old_root()) {
                                Some(Err(e)) => {
                                    log(paths, &format!("restore: the current root could not be trusted again: {e}"));
                                    summary.notes.push("restore_ca_untrusted");
                                }
                                _ => summary.notes.push("restore_ca_failed"),
                            }
                        }
                    }
                }
            },
        },
    }
}

#[derive(PartialEq, Clone, Debug)]
enum Stage {
    Folder,
    Volume(String),
}

/// One app's restore in progress.
struct Turn {
    am: AppManifest,
    /// The definition the app is restored from, and the record saved once it is up.
    def: AppDef,
    record: InstallRecord,
    name: String,
    renamed_from: Option<String>,
    _reservation: apps::Reservation,
    /// The app's port on this PC (`def.port`, `record.definition.port`), held until the record is
    /// saved; when the save fails, for the life of the process (`end_current`).
    port: Option<apps::PortLease>,
    /// The content folders chosen for it, an app new here (`Request::content_folders`): its mounts
    /// are written from them, as a new install's. Empty for any other app.
    chosen: BTreeMap<String, String>,
    old: Option<InstalledApp>,
    had_old: bool,
    /// Its place in `state.json`'s lists before the turn, put back with `old`.
    lists: Lists,
    sink: Option<(Stage, Box<dyn Sink>)>,
    next_index: u32,
    folder_done: bool,
    volumes_done: Vec<String>,
    /// Volumes of the manifest the catalog does not declare: their entries are read past.
    ignored_volumes: Vec<String>,
    /// `bring_up` was called: a failure from here on saves the containers' logs.
    up_tried: bool,
    /// Its old `state.json` entry could not be put back after `complete` wrote the new one: the
    /// rollback keeps the restore-phase mark, so the next start's `recover` puts the entry back.
    keep_mark: bool,
    /// Its user folders this run left empty, told at its folder step (`files_missing`); in the
    /// summary whether the turn commits or fails.
    files_missing: Vec<FilesMissing>,
}

enum Current {
    None,
    /// Entries of an app not chosen, or one that failed: read past.
    Skip(String),
    Turn(Box<Turn>),
}

struct Walk<'a> {
    ctx: &'a Ctx<'a>,
    target: &'a dyn Target,
    req: &'a Request,
    /// This PC's content folders of each chosen app (`content_roots`).
    roots: &'a BTreeMap<String, Result<BTreeMap<String, String>, String>>,
    manifest: &'a Manifest,
    /// `Verified::changed`.
    changed: &'a [String],
    count: &'a Cell<u64>,
    current: Current,
    seen: Vec<String>,
    summary: &'a mut Summary,
    /// A folder could not be marked case-sensitive and that is logged (once per restore).
    case_flag_logged: bool,
    /// An app's rollback failed and its marker stays for the next start: no later app's turn may
    /// begin (its marker would replace that one).
    rollback_failed: bool,
    /// The library files written with `.disabled` added, over every pass.
    disarmed: &'a mut Disarmed,
}

/// How install.log names a folder step: the library (`photos`), or `content of <app>`.
fn folder_label(app: Option<&str>, key: &str) -> String {
    match app {
        Some(a) => format!("content of {a}"),
        None => key.to_string(),
    }
}

/// The library files a restore wrote under `disarmed`'s name: told once, after the walk, in the
/// log (the count and the first) and as a summary note.
#[derive(Default)]
struct Disarmed {
    count: u64,
    first: Option<String>,
}

impl Walk<'_> {
    fn current_id(&self) -> Option<&str> {
        match &self.current {
            Current::None => None,
            Current::Skip(id) => Some(id),
            Current::Turn(t) => Some(&t.am.id),
        }
    }

    /// One archive entry. An error is the archive's (it cannot be read further); an app's own
    /// failure is recorded and the walk goes on.
    /// `mtime`: the entry's modification time (Unix seconds), given to a user file written.
    fn entry(&mut self, e: &Entry, mtime: u64, r: &mut dyn Read) -> Result<(), String> {
        if self.ctx.cancelled() {
            return Err(CANCELLED.into());
        }
        let mut t = Tracked { ctx: self.ctx, inner: r, count: self.count, error: None, ended: false };
        match e {
            Entry::AppFolder { app, index } | Entry::AppVolume { app, index, .. } => {
                if self.current_id() != Some(app.as_str()) {
                    self.end_current();
                    // Seen while that app was completed: no other begins.
                    if self.ctx.cancelled() {
                        return Err(CANCELLED.into());
                    }
                    self.current = self.begin(app);
                }
                if matches!(self.current, Current::Turn(_)) {
                    let volume = if let Entry::AppVolume { volume, .. } = e { Some(volume.as_str()) } else { None };
                    if let Err(err) = self.feed(volume, *index, &mut t) {
                        if let Some(read) = t.error.take() {
                            return Err(read);
                        }
                        self.fail_current(err);
                    }
                }
            }
            Entry::Library { library, rel } => {
                self.end_current();
                if self.req.libraries.contains(library) {
                    let root = self.ctx.paths.library(library).cloned().ok_or_else(|| format!("unknown library {library}"));
                    let replace = self.req.replace_libraries.contains(library);
                    let inert = disarmed(rel);
                    let result = root.and_then(|root| match &inert {
                        Some(inert) => disarmed_file(&root, rel, inert, replace, &mut t, mtime),
                        None if replace => replace_file(&root, rel, &mut t, mtime),
                        None => merge_file(&root, rel, &mut t, mtime),
                    });
                    if let Some(read) = t.error.take() {
                        return Err(read);
                    }
                    if inert.is_some() && matches!(result, Ok(Merged::Written | Merged::KeptBoth | Merged::Replaced)) {
                        self.disarmed.count += 1;
                        self.disarmed.first.get_or_insert_with(|| rel.clone());
                    }
                    let flagged = self.flagged(&format!("{library}/{rel}"), &result);
                    self.count_file(library_step(library), None, library, result);
                    if let Some(entry) = flagged {
                        self.note_changed(&entry, library_step(library), library, None);
                    }
                }
            }
            Entry::Content { app, var, rel } => {
                self.end_current();
                if self.req.content.contains(app) {
                    let root = match self.roots.get(app) {
                        Some(Ok(r)) => r.get(var).cloned().ok_or_else(|| format!("{var} is not a content folder of {app} here")),
                        Some(Err(e)) => Err(e.clone()),
                        None => Err("restore_app_not_in_backup".into()),
                    };
                    let replace = self.req.replace_content.contains(app);
                    // Under its own name, Explorer-active or not: the app's database tracks its
                    // files by name, so a rename would drop them (and their shares) everywhere. Only
                    // `desktop.ini` is disarmed: Explorer reads it as soon as the folder is opened, and
                    // sync clients leave it out, so its rename reaches no other device.
                    let inert = disarmed(rel).filter(|_| rel.rsplit('/').next().is_some_and(|n| n.eq_ignore_ascii_case("desktop.ini")));
                    let result = root.and_then(|root| {
                        let root = PathBuf::from(root);
                        match &inert {
                            Some(inert) => disarmed_file(&root, rel, inert, replace, &mut t, mtime),
                            None if replace => replace_file(&root, rel, &mut t, mtime),
                            None => merge_file(&root, rel, &mut t, mtime),
                        }
                    });
                    if let Some(read) = t.error.take() {
                        return Err(read);
                    }
                    if inert.is_some() && matches!(result, Ok(Merged::Written | Merged::KeptBoth | Merged::Replaced)) {
                        self.disarmed.count += 1;
                        self.disarmed.first.get_or_insert_with(|| rel.clone());
                    }
                    let flagged = self.flagged(&format!("content/{app}/{var}/{rel}"), &result);
                    self.count_file(CONTENT, Some(app), app, result);
                    if let Some(entry) = flagged {
                        self.note_changed(&entry, CONTENT, app, Some(app));
                    }
                }
            }
            _ => self.end_current(),
        }
        io::copy(&mut t, &mut io::sink()).map(|_| ()).map_err(|e| e.to_string())
    }

    /// `entry` when it was written and the backup flagged it as changed while it read it.
    fn flagged(&self, entry: &str, result: &Result<Merged, String>) -> Option<String> {
        (matches!(result, Ok(Merged::Written | Merged::KeptBoth | Merged::Replaced)) && self.changed.iter().any(|c| c == entry)).then(|| entry.to_string())
    }

    /// A `flagged` file: counted in its folder's `FolderResult::incomplete`, logged, and noted once
    /// (`restore_files_incomplete`).
    fn note_changed(&mut self, entry: &str, step: &str, key: &str, app: Option<&str>) {
        log(self.ctx.paths, &format!("restore {step} {key}: {entry} was changing while it was backed up; restored, but it may be incomplete"));
        let slots = if app.is_some() { &mut self.summary.content } else { &mut self.summary.libraries };
        slots.entry(key.to_string()).or_default().incomplete += 1;
        if !self.summary.notes.contains(&"restore_files_incomplete") {
            self.summary.notes.push("restore_files_incomplete");
        }
    }

    /// One user file's result in its folder's `FolderResult` (`summary.content` for an app's
    /// content, keyed by `app`; else `summary.libraries`).
    fn count_file(&mut self, step: &'static str, app: Option<&str>, key: &str, result: Result<Merged, String>) {
        // Once per restore: on a disk that cannot hold the flag every folder fails the same way.
        if let Some(e) = crate::paths::take_case_flag_failure() {
            if !self.case_flag_logged {
                self.case_flag_logged = true;
                log(self.ctx.paths, &format!("restore {step} {key}: {e}; file names that differ only in case share one file there"));
            }
        }
        // A restore root (the first file's `safe_target` makes it) made without the private
        // permissions; each root is made once, so each reason is logged once.
        if let Some(e) = crate::paths::take_private_failure() {
            log(self.ctx.paths, &format!("restore {step} {key}: {e}"));
        }
        let slots = if app.is_some() { &mut self.summary.content } else { &mut self.summary.libraries };
        let first = !slots.contains_key(key);
        if first {
            let into: Vec<String> = match app {
                None => self.ctx.paths.library(key).map(|p| p.display().to_string()).into_iter().collect(),
                Some(a) => self.roots.get(a).and_then(|r| r.as_ref().ok()).map(|r| r.values().cloned().collect()).unwrap_or_default(),
            };
            log(self.ctx.paths, &format!("restore {}: restoring files into {}", folder_label(app, key), into.join(", ")));
        }
        let f = slots.entry(key.to_string()).or_default();
        match result {
            Ok(Merged::Written) => f.written += 1,
            Ok(Merged::Identical) => f.identical += 1,
            Ok(Merged::KeptBoth) => f.kept_both += 1,
            Ok(Merged::Replaced) => f.replaced += 1,
            Err(err) => {
                f.failed += 1;
                if f.error.is_none() {
                    log(self.ctx.paths, &format!("restore {step} {key}: {err}"));
                    f.error = Some(err);
                }
            }
        }
        if first {
            self.ctx.step(step, app, self.count.get());
        } else {
            self.ctx.bytes(step, app, self.count.get());
        }
    }

    /// Starts app `id`'s turn: checks, name, and its old data set aside (with `replace`).
    fn begin(&mut self, id: &str) -> Current {
        self.seen.push(id.to_string());
        let skip = Current::Skip(id.to_string());
        if !self.req.apps.iter().any(|a| a == id) {
            return skip;
        }
        if self.rollback_failed {
            log(self.ctx.paths, &format!("restore {id}: skipped, an earlier app's rollback failed and its marker stays for the next start"));
            self.record_failure(id, "restore_rollback_pending".into());
            return skip;
        }
        if crate::update::inflight_app(self.ctx.paths).as_deref() == Some(id) {
            self.record_failure(id, "update_unfinished".into());
            return skip;
        }
        let Some(mut am) = self.manifest.apps.iter().find(|a| a.id == id).cloned() else {
            self.record_failure(id, "backup_damaged: the app is not in the manifest".into());
            return skip;
        };
        let (def, record) = match restore_definition(&am, own_backup(self.ctx.paths, self.manifest), self.manifest.format) {
            Ok(d) => d,
            Err(e) => {
                self.record_failure(id, e);
                return skip;
            }
        };
        if let Some(e) = local_record_blocks(self.ctx.paths, id) {
            self.record_failure(id, e);
            return skip;
        }
        // The app's port on this PC: an installed or kept app's own, else the backup's when it is
        // still free here, else another (`apps::port_for`, probed through the target). None left
        // fails the app here, before anything of it changes.
        let port = match apps::port_for_with(self.ctx.paths, id, Some(def.port()).filter(|p| *p != 0), &|p| self.target.port_free(p)) {
            Ok(p) => p,
            Err(e) => {
                self.record_failure(id, e);
                return skip;
            }
        };
        let def = def.with_port(port.port);
        // The content folders are this PC's (the render mounts them the same way), never the
        // backup's: those name another PC's folders.
        let mut record = record;
        record.definition = record.definition.with_port(port.port);
        record.storage_paths = local_folders(self.ctx.paths, &def, self.req);
        let chosen = self.req.content_folders.get(id).filter(|_| new_here(self.ctx.paths, id)).cloned().unwrap_or_default();
        let (ignored_volumes, missing_volumes) = catalog_volumes(&def, &mut am);
        if !ignored_volumes.is_empty() {
            log(self.ctx.paths, &format!("restore {id}: volumes {ignored_volumes:?} of the backup are not the catalog's; ignored"));
            if !self.summary.notes.contains(&"restore_volume_ignored") {
                self.summary.notes.push("restore_volume_ignored");
            }
        }
        if !missing_volumes.is_empty() {
            log(self.ctx.paths, &format!("restore {id}: the backup has no volumes {missing_volumes:?} (made before the catalog declared them); they keep their current data, or start empty"));
            if !self.summary.notes.contains(&"restore_volume_missing") {
                self.summary.notes.push("restore_volume_missing");
            }
        }
        if !self.ctx.host.try_busy(id) {
            self.record_failure(id, "busy".into());
            return skip;
        }
        self.ctx.step(APP, Some(id), self.count.get());
        let prepared = (|| {
            let state = State::try_load(self.ctx.paths)?;
            let old = state.apps.iter().find(|a| a.id == id).cloned();
            let lists = Lists { rerender: state.rerender.iter().any(|r| r == id), rewind: state.rewind.iter().any(|r| r == id) };
            let volumes: Vec<&str> = am.volumes.iter().map(|v| v.podman_name.as_str()).collect();
            let probe = self.target.probe(id, &volumes)?;
            if probe.aside {
                return Err(format!("restore_aside_exists: {id}: data an earlier restore set aside is still in the distro"));
            }
            let had_old = old.is_some() || probe.folder || probe.volumes;
            if had_old && !self.req.replace.iter().any(|r| r == id) {
                return Err(if old.is_some() { "restore_app_exists" } else { "restore_app_data_left" }.to_string());
            }
            let (name, reservation) = pick_name(self.ctx.paths, &state, &am, def.default_name(), old.as_ref().map(|a| a.name.as_str()), self.target)?;
            Ok((old, had_old, name, reservation, lists))
        })();
        let (old, had_old, name, reservation, lists) = match prepared {
            Ok(p) => p,
            Err(e) => {
                self.release_failed(id, &e);
                self.record_failure(id, e);
                return skip;
            }
        };
        let renamed_from = (name != am.name).then(|| am.name.clone());
        if let Some(from) = &renamed_from {
            log(self.ctx.paths, &format!("restore {id}: {from}.local is taken; restoring it as {name}.local"));
        }
        // Recorded before anything changes, so a Konak that ends mid-turn rolls it back at its next start.
        if let Err(e) = mark(self.ctx.paths, &Inflight { lists: Some(lists), app: id.to_string(), had_old, old: old.clone(), phase: "restore".into(), record: None }) {
            self.release_failed(id, &e);
            self.record_failure(id, e);
            return skip;
        }
        self.current = Current::Turn(Box::new(Turn { am, def, record, name, renamed_from, _reservation: reservation, port: Some(port), chosen, old, had_old, lists, sink: None, next_index: 0, folder_done: false, volumes_done: vec![], ignored_volumes, up_tried: false, keep_mark: false, files_missing: vec![] }));
        if had_old {
            let kept: Vec<String> = missing_volumes.iter().map(|v| format!("{id}_{v}")).collect();
            if let Err(e) = self.target.set_aside(id, &kept) {
                self.fail_current(e);
                return std::mem::replace(&mut self.current, Current::None);
            }
        }
        std::mem::replace(&mut self.current, Current::None)
    }

    /// Streams one chunk into the app's folder or one of its volumes.
    fn feed(&mut self, volume: Option<&str>, index: u32, data: &mut Tracked) -> Result<(), String> {
        let Current::Turn(t) = &mut self.current else { return Ok(()) };
        if volume.is_some_and(|v| t.ignored_volumes.iter().any(|i| i == v)) {
            return Ok(());
        }
        let id = t.am.id.clone();
        let stage = match volume {
            None => Stage::Folder,
            Some(v) => Stage::Volume(v.to_string()),
        };
        if t.sink.as_ref().map(|(s, _)| s) != Some(&stage) {
            if let Some((s, sink)) = t.sink.take() {
                sink.finish().map_err(|e| format!("{} of {id}: {e}", stage_name(&s)))?;
                match s {
                    Stage::Folder => {
                        t.folder_done = true;
                        load_redactor(self.target, t.def.secrets());
                    }
                    Stage::Volume(v) => t.volumes_done.push(v),
                }
            }
            let sink = match &stage {
                Stage::Folder if t.folder_done || !t.volumes_done.is_empty() => return Err("backup_damaged: folder chunks out of order".into()),
                Stage::Folder => {
                    // Before the app's mounts and start, which make mount points inside its folders.
                    t.files_missing = files_missing(self.ctx.paths, &t.def, &t.record, self.summary);
                    self.target.folder(&id, &t.def.state_dirs())?
                }
                Stage::Volume(_) if !t.folder_done => return Err("backup_damaged: a volume before the folder".into()),
                Stage::Volume(v) if t.volumes_done.contains(v) => return Err("backup_damaged: volume chunks out of order".into()),
                Stage::Volume(v) => {
                    let vm = t.am.volumes.iter().find(|m| &m.name == v).ok_or_else(|| format!("backup_damaged: volume {v} is not in the manifest"))?;
                    self.target.volume(&id, vm)?
                }
            };
            t.sink = Some((stage.clone(), sink));
            t.next_index = 0;
        }
        if index != t.next_index {
            return Err("backup_damaged: a missing chunk".into());
        }
        t.next_index += 1;
        let (_, sink) = t.sink.as_mut().expect("set above");
        let ctx = self.ctx;
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let n = read_full(data, &mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                return Ok(());
            }
            sink.write_all(&buf[..n]).map_err(|e| format!("writing {} of {id}: {e}", stage_name(&stage)))?;
            ctx.bytes(APP, Some(&id), data.count.get());
        }
    }

    /// Ends the current app: an open stream is finished and a turn completed.
    fn end_current(&mut self) {
        let Current::Turn(mut t) = std::mem::replace(&mut self.current, Current::None) else { return };
        let id = t.am.id.clone();
        let paths = self.ctx.paths;
        // The record is written only once the turn can no longer be rolled back, so a crash never
        // leaves the backup's record next to rolled-back data. The mark that says so carries the
        // record, so a crash from here on still ends with it (`recover`). A mark that cannot be
        // written fails the turn: without it a crash would roll back an app whose set-aside copy the
        // commit deleted.
        let mut not_put_back = false;
        let result = complete(self.ctx, self.target, &mut t).and_then(|note| {
            let record = match serde_json::to_value(&t.record) {
                Ok(v) => Some(v),
                Err(e) => {
                    log(paths, &format!("restore {id}: the install record cannot be put in the restore's mark: {e}"));
                    None
                }
            };
            // From here a crash redoes the commit instead of rolling back.
            mark(paths, &Inflight { lists: Some(t.lists), app: id.clone(), had_old: t.had_old, old: t.old.clone(), phase: "commit".into(), record }).map(|()| note).inspect_err(|_| {
                // `complete` wrote the app's entry; the rollback below puts the old data back.
                if let Err(s) = put_back_entry(paths, &id, t.old.clone(), Some(t.lists)) {
                    log(paths, &format!("restore {id}: its previous state.json entry was not put back: {s}; the next start puts it back"));
                    not_put_back = true;
                }
            })
        });
        match result {
            Ok(note) => {
                if let Some(note) = note.filter(|n| !self.summary.notes.contains(n)) {
                    self.summary.notes.push(note);
                }
                // A save that fails is logged and noted: the app runs, but no record holds its port
                // (or the record already here keeps its own), so it is unrouted until the next start
                // backfills the record from its `.env`; its port stays reserved until then.
                let saved = match records::save(paths, &t.record) {
                    Ok(()) => true,
                    Err(e) => {
                        log(paths, &format!("restore {id}: the install record was not saved: {e}"));
                        false
                    }
                };
                // A failed save is final for this run: the mark (and the record in it) is dropped below
                // instead of kept for `recover`. A refusal (a newer or unreadable record file) would
                // repeat at every start, and a mark that stays blocks every later restore.
                if !saved && !self.summary.notes.contains(&"restore_record_not_saved") {
                    self.summary.notes.push("restore_record_not_saved");
                }
                if !saved {
                    // The app runs on this port and no record holds it: no install or restore of this
                    // process may be given it.
                    if let Some(lease) = t.port.take() {
                        lease.keep();
                    }
                }
                if t.had_old {
                    match self.target.commit(&id) {
                        Ok(()) => unmark(paths),
                        // The marker stays: the next start deletes the set-aside copy.
                        Err(e) => log(paths, &format!("restore {id}: the set-aside copy was not deleted: {e}")),
                    }
                    drop_update_snapshots(paths, self.target, &id);
                } else {
                    // The mark stayed until the record was saved.
                    unmark(paths);
                }
                self.ctx.host.release(&id, &Ok(()));
                self.ctx.host.apps_changed();
                log(self.ctx.paths, &format!("restore {id}: restored as {}.local", t.name));
                self.summary.files_missing.append(&mut t.files_missing);
                self.summary.restored.push(Restored { id, name: t.name.clone(), renamed_from: t.renamed_from.clone() });
            }
            Err(e) => {
                t.keep_mark = not_put_back;
                self.current = Current::Turn(t);
                self.fail_current(e);
                self.current = Current::None;
            }
        }
    }

    /// The current app failed: its containers' logs are saved when it had been started, what it
    /// changed is undone, its old data put back and started again.
    fn fail_current(&mut self, error: String) {
        let Current::Turn(mut t) = std::mem::replace(&mut self.current, Current::None) else { return };
        let id = t.am.id.clone();
        self.current = Current::Skip(id.clone());
        let mut error = error;
        if let Some((_, sink)) = t.sink.take() {
            let said = sink.abort();
            if !said.is_empty() {
                error = format!("{error} ({said})");
            }
        }
        // Before the rollback, which removes the containers and their logs.
        let saved_log = if t.up_tried { save_logs(self.ctx.paths, self.target, &id) } else { None };
        if let Err(e) = self.target.roll_back(&id, t.had_old) {
            // The marker stays: the next start tries the rollback again, and no later app begins.
            self.rollback_failed = true;
            log(self.ctx.paths, &format!("restore {id}: rolling back failed, the set-aside data stays in the distro: {e}"));
            error = format!("{PUT_BACK_FAILED}: {error}; rolling back failed: {e}");
        } else {
            if t.keep_mark {
                // The restore-phase mark is what puts the entry back at the next start; a later
                // app's turn would replace it, so none begins.
                self.rollback_failed = true;
                error = format!("{PUT_BACK_FAILED}: {error}");
            } else {
                unmark(self.ctx.paths);
            }
            if t.old.as_ref().is_some_and(|a| !a.stopped) {
                if let Err(e) = self.target.start_old(&id) {
                    error = format!("{error}; the previous {id} did not start again: {e}");
                    // A missing Windows folder keeps its own code: the panel names the folder to bring back.
                    if !t.keep_mark && !error.starts_with(apps::FOLDER_MISSING) {
                        error = format!("{OLD_NOT_STARTED}: {error}");
                    }
                }
            }
        }
        let logs = saved_log.as_deref().map(|l| format!(" (container logs: {l})")).unwrap_or_default();
        log(self.ctx.paths, &format!("restore {id} failed: {error}{logs}"));
        self.release_failed(&id, &error);
        self.summary.failed.push(app_failure(&id, &error, saved_log));
        self.summary.files_missing.append(&mut t.files_missing);
    }

    fn record_failure(&mut self, id: &str, error: String) {
        self.summary.failed.push(app_failure(id, &error, None));
    }

    /// Ends the app's busy mark with the failure's code (the summary has the detail). An app a cancel
    /// put back whole did not fail.
    fn release_failed(&self, id: &str, error: &str) {
        let code = app_failure(id, error, None).error;
        self.ctx.host.release(id, &if code == CANCELLED { Ok(()) } else { Err(code) });
    }
}

/// Saves the containers' logs of app `id` (redacted) to `<home>\logs\restore-<id>-<local time>.log`;
/// returns the file's path. A failure to get or save them is logged.
fn save_logs(paths: &Paths, target: &dyn Target, id: &str) -> Option<String> {
    let saved = target.app_logs(id).and_then(|text| {
        let t = crate::backup::local_of(now()).ok_or("cannot read the local time")?;
        let file = paths.log_dir().join(format!("restore-{id}-{:04}{:02}{:02}-{:02}{:02}{:02}.log", t.year(), t.month() as u8, t.day(), t.hour(), t.minute(), t.second()));
        std::fs::create_dir_all(paths.log_dir()).and_then(|()| std::fs::write(&file, REDACTOR.with(|c| c.borrow().apply(&text)))).map_err(|e| format!("cannot write {}: {e}", file.display()))?;
        Ok(file.display().to_string())
    });
    saved.map_err(|e| log(paths, &format!("restore {id}: the containers' logs were not saved: {e}"))).ok()
}

fn stage_name(s: &Stage) -> String {
    match s {
        Stage::Folder => "the folder".into(),
        Stage::Volume(v) => format!("volume {v}"),
    }
}

/// The definition an app is restored from and the record to save for it: the backup's record,
/// or for a backup made before records or with a legacy record (`records::legacy`) the catalog's
/// entry. A record of a newer format
/// (`restore_record_newer`) or of a revision above this catalog's newest
/// (`restore_update_konak_first`) is refused; one that does not hold together is damage.
///
/// A record runs as root on this PC (its compose, its `post_rename`), so it is used only when the
/// backup was made by this Konak install (`own`), or when it equals one of this catalog's
/// definitions of the app (any revision this Konak embeds, whatever revision the record names;
/// then the record saved is made from that definition). Any other record is refused
/// (`restore_record_not_trusted`, or `unknown_app` when the catalog lacks the app): rendering
/// another definition over its data would be an update nobody asked for.
/// `file_format`: the backup file's format. An app of a file older than Konak's storage roles
/// without a record (`STORAGE_ROLES_FORMAT`) was backed up from the layout before them: refused
/// with `restore_legacy_app`, as a legacy record is.
fn restore_definition(am: &AppManifest, own: bool, file_format: u32) -> Result<(AppDef, InstallRecord), String> {
    if am.record.is_none() && file_format < fmt::STORAGE_ROLES_FORMAT {
        return Err(LEGACY_APP.into());
    }
    restore_definition_with(am, own, &catalog::definitions(&am.id))
}

/// An app backed up before Konak's storage change: its folder layout (and named volumes) is not
/// what this Konak's definitions use, so it is never restored by this version.
const LEGACY_APP: &str = "restore_legacy_app";

/// `restore_definition` over `defs`, the app's definitions in ascending revision (the last is the newest).
fn restore_definition_with(am: &AppManifest, own: bool, defs: &[&AppDef]) -> Result<(AppDef, InstallRecord), String> {
    // The id names files and is an argument of scripts: checked before anything else uses it.
    if !catalog::valid_label(&am.id) {
        return Err(format!("backup_damaged: {:?} is not an app id", am.id));
    }
    let newest = defs.last().copied();
    let Some(value) = &am.record else {
        let m = newest.ok_or("unknown_app")?;
        return Ok((m.clone(), records::from_catalog(m)));
    };
    let damaged = |why: &str| format!("backup_damaged: the record of {} {why}", am.id);
    let format = value.get("format").and_then(|f| f.as_u64()).ok_or_else(|| damaged("has no format"))?;
    if format > u64::from(records::FORMAT) {
        return Err("restore_record_newer".into());
    }
    // A record of the layout before storage roles (a backup of an older Konak): its data is laid
    // out for definitions this Konak no longer has.
    if records::legacy(format) {
        return Err(LEGACY_APP.into());
    }
    // Made with a newer catalog than this Konak's: this Konak cannot tell what it runs, nor judge
    // the record's definition (a newer revision may use what this Konak's checks refuse). Read
    // before the record is decoded or validated.
    if let (Some(r), Some(n)) = (value.get("revision").and_then(|r| r.as_u64()), newest) {
        if r > u64::from(n.revision()) {
            return Err("restore_update_konak_first".into());
        }
    }
    // A definition of a newer format may carry what this Konak cannot read or judge.
    if value.get("definition").map_or(1, catalog::definition_format) > u64::from(catalog::FORMAT) {
        return Err("restore_update_konak_first".into());
    }
    // Newer and legacy formats are told above: any other than the current one is unknown.
    if format != u64::from(records::FORMAT) {
        return Err(damaged("has an unknown format"));
    }
    let rec: InstallRecord = records::decode(value.clone()).map_err(|e| damaged(&format!("cannot be read: {e}")))?;
    if rec.definition.id() != am.id {
        return Err(damaged("is of another app"));
    }
    // The record comes from a file: it must pass what a catalog entry passes.
    catalog::validate(&rec.definition).map_err(|e| damaged(&format!("is not valid: {e}")))?;
    if own {
        return Ok((rec.definition.clone(), rec));
    }
    // Equal to one of this catalog's definitions, `images` and the port aside
    // (`catalog::same_definition`): that definition (the highest revision if several) on the
    // backup's port, and a record made from it. A record without a revision (backfilled before
    // records had one) is matched the same way.
    newest.ok_or("unknown_app")?;
    let d = defs.iter().copied().filter(|d| catalog::same_definition(d, &rec.definition)).max_by_key(|d| d.revision()).ok_or("restore_record_not_trusted")?;
    let d = d.with_port(rec.definition.port());
    Ok((d.clone(), records::from_catalog(&d)))
}

/// An app whose local record a newer Konak wrote (`record_newer`) or that cannot be read
/// (`record_unreadable`): its replace is refused before anything of it is touched, so a restore
/// never renders over a record this Konak does not understand.
fn local_record_blocks(paths: &Paths, id: &str) -> Option<String> {
    // Whether or not the app is installed: a stale record a newer Konak wrote (or damage) would be
    // replaced by this restore's record just the same.
    match records::load(paths, id) {
        Ok(records::Loaded::Newer { .. }) => Some("record_newer".into()),
        Err(_) => Some("record_unreadable".into()),
        Ok(_) => None,
    }
}

/// Whether the backup was made by this Konak install: its `own_proof` verifies with this PC's
/// install key over its install id, time and apps' records (`backup::proves_own`). The install
/// id alone is not enough (it is copied with the Konak home), so backups made before proofs are not own.
pub(crate) fn own_backup(paths: &Paths, m: &Manifest) -> bool {
    crate::backup::proves_own(paths, m)
}

/// Sets the app's volumes to those the definition's compose declares for it,
/// with the Podman names docker-compose gives them (`<id>_<name>`), never the manifest's names.
/// Returns the manifest's other volumes (ignored), and the declared ones the backup does not have
/// (made before the definition declared them: the app starts with them empty, as a new install does).
/// The manifest is authenticated with the file, so a missing volume is not damage; a volume the
/// manifest lists but the file lacks is (`complete`).
fn catalog_volumes(m: &catalog::Manifest, am: &mut AppManifest) -> (Vec<String>, Vec<String>) {
    let id = am.id.clone();
    let declared = m.named_volumes();
    let mut ignored = vec![];
    let mut kept: Vec<VolumeManifest> = vec![];
    for v in std::mem::take(&mut am.volumes) {
        if !declared.contains(&v.name) {
            ignored.push(v.name);
        } else if !kept.iter().any(|k| k.name == v.name) {
            kept.push(VolumeManifest { podman_name: format!("{id}_{}", v.name), name: v.name });
        }
    }
    let missing = declared.into_iter().filter(|d| !kept.iter().any(|k| &k.name == d)).collect();
    am.volumes = kept;
    (ignored, missing)
}

/// Databases that refuse data of another major version (Postgres), or upgrade only one major at a
/// time (Nextcloud): the image repository and how many majors it can step up by itself.
const MIGRATION_LIMITS: [(&str, u64); 3] = [("docker.io/library/postgres", 0), ("ghcr.io/immich-app/postgres", 0), ("docker.io/library/nextcloud", 1)];

#[derive(Default, Debug, PartialEq)]
struct ImageVersions {
    /// `repo: backup major > catalog major`: this Konak's images would downgrade the data.
    newer: Vec<String>,
    /// `repo: backup major < catalog major` beyond what the image migrates by itself.
    older: Vec<String>,
}

/// `(repository, major)` of an image reference such as `docker.io/library/postgres:18.7-alpine@sha256:..`
/// or `ghcr.io/immich-app/immich-server:v3.4.2`; the major is `None` without a numeric tag.
fn image_major(image: &str) -> (&str, Option<u64>) {
    let image = image.split('@').next().unwrap_or(image);
    let slash = image.rfind('/').map_or(0, |i| i + 1);
    let (repo, tag) = match image[slash..].rfind(':') {
        Some(i) => (&image[..slash + i], &image[slash + i + 1..]),
        None => (image, ""),
    };
    let digits: String = tag.trim_start_matches('v').chars().take_while(char::is_ascii_digit).collect();
    (repo, digits.parse().ok())
}

/// The backup's image versions against the catalog's, per repository both have. A backup made
/// before the manifest recorded images has none and passes.
fn image_versions(cm: &catalog::Manifest, am: &AppManifest) -> ImageVersions {
    let ours = fmt::compose_images(cm.compose());
    let mut out = ImageVersions::default();
    for theirs in &am.images {
        let (repo, Some(was)) = image_major(theirs) else { continue };
        let Some(now) = ours.iter().map(|i| image_major(i)).find(|(r, _)| *r == repo).and_then(|(_, m)| m) else { continue };
        if was > now {
            out.newer.push(format!("{repo} {was} > {now}"));
        } else if MIGRATION_LIMITS.iter().any(|(r, step)| *r == repo && now - was > *step) {
            out.older.push(format!("{repo} {was} < {now}"));
        }
    }
    out
}

/// The app's data is all in: render, start, check, run its `after_state_rewind` (`rewind_hook`;
/// before `state.json` lists it, so before it is reachable; for an app restored stopped, listed in
/// `rewind` for its next start), and record it. A note for the summary about that hook.
fn complete(ctx: &Ctx, target: &dyn Target, t: &mut Turn) -> Result<Option<&'static str>, String> {
    let id = t.am.id.clone();
    if ctx.cancelled() {
        return Err(CANCELLED.into());
    }
    if let Some((s, sink)) = t.sink.take() {
        sink.finish().map_err(|e| format!("{} of {id}: {e}", stage_name(&s)))?;
        match s {
            Stage::Folder => t.folder_done = true,
            Stage::Volume(v) => t.volumes_done.push(v),
        }
    }
    if !t.folder_done {
        return Err("backup_damaged: the app's folder is missing".into());
    }
    if let Some(v) = t.am.volumes.iter().find(|v| !t.volumes_done.contains(&v.name)) {
        return Err(format!("backup_damaged: volume {} is missing", v.name));
    }
    t.up_tried = true;
    // The restored .env is in place: its secrets are masked in the log from here, those the
    // backup's definition names too (its record is not on disk yet).
    load_redactor(target, t.def.secrets());
    // A missing Windows folder keeps its own code, so the panel names the folder to bring back.
    let up = target.bring_up(&t.def, &t.name, t.am.claimed, !t.am.stopped, &t.chosen);
    // Before the hook, which may run for hours. A start the cancel ended is no failure of the app.
    if ctx.cancelled() {
        return Err(CANCELLED.into());
    }
    up.map_err(|e| match () {
        _ if e.starts_with(apps::FOLDER_MISSING) => e,
        _ if apps::health_failed(&e) => format!("restore_app_unhealthy: {e}"),
        _ => format!("restore_app_failed: {e}"),
    })?;
    let hook = rewind_hook(&t.def);
    let pending = hook.is_some() && t.am.stopped;
    let note = match hook {
        None => None,
        Some(_) if pending => {
            log(ctx.paths, &format!("restore {id}: restored stopped; its after_state_rewind runs when it next starts"));
            Some("restore_after_state_rewind_pending")
        }
        Some(hook) => match target.after_state_rewind(&t.def, hook) {
            Ok(out) => {
                log(ctx.paths, &format!("restore {id}: after_state_rewind done: {}", shell::tail(&out, 3)));
                None
            }
            Err(e) => {
                log(ctx.paths, &format!("restore {id}: after_state_rewind failed: {e}"));
                Some(if e.starts_with(apps::HOOK_TIMEOUT) { "restore_after_state_rewind_timed_out" } else { "restore_after_state_rewind_failed" })
            }
        },
    };
    // The last moment a cancel counts for this app: from here it is recorded as restored.
    if ctx.cancelled() {
        return Err(CANCELLED.into());
    }
    let (name, claimed, stopped) = (t.name.clone(), t.am.claimed, t.am.stopped);
    apps::update_state(ctx.paths, |s| {
        s.rerender.retain(|r| *r != id);
        s.rewind.retain(|r| *r != id);
        if pending {
            s.rewind.push(id.clone());
        }
        match s.apps.iter_mut().find(|a| a.id == id) {
            Some(a) => {
                a.name = name;
                a.claimed = claimed;
                a.stopped = stopped;
                // Undo would rewind the restored data to before the old update; its snapshots go
                // once the turn is committed (`drop_update_snapshots`).
                a.last_update = None;
            }
            None => s.apps.push(InstalledApp { id: id.clone(), name, installed_unix: now(), claimed, stopped, last_update: None, skipped_revision: None }),
        }
    })?;
    Ok(note)
}

/// Deletes the `update-*` snapshots of an app a restore replaced: they hold its state from before
/// an update of the data now gone. A failure is logged; `update::prune_snapshots` deletes an update
/// snapshot no `last_update` names once it is older than `UNDO_DAYS`.
fn drop_update_snapshots(paths: &Paths, target: &dyn Target, id: &str) {
    let names = match target.snapshots(id) {
        Ok(n) => n,
        Err(e) => return log(paths, &format!("restore {id}: its update snapshots were not listed: {e}")),
    };
    for name in names.iter().filter(|n| n.starts_with("update-")) {
        if let Err(e) = target.snapshot_delete(id, name) {
            log(paths, &format!("restore {id}: update snapshot {name} was not deleted: {e}"));
        }
    }
}

/// Whether no device on the LAN answers for `name`. A PC with no LAN address (offline) has no device
/// to ask, so the name is free there; its sites by IP follow when an address appears (the supervisor
/// renders them again).
fn free_on_lan(paths: &Paths, target: &dyn Target, name: &str) -> Result<bool, String> {
    match target.name_free_on_lan(name) {
        Err(e) if e == "no_lan_ip" => {
            log(paths, &format!("restore: no LAN address, so {name} is not checked on the LAN"));
            Ok(true)
        }
        r => r,
    }
}

/// The app's backed-up name, or with `-2`, `-3`, ... when that one is taken by another installed
/// app, held by another operation, or answers on the LAN. `own` is the app's current name when it
/// is being replaced: Konak itself may announce it, so it is not asked on the LAN.
fn pick_name(paths: &Paths, state: &State, am: &AppManifest, default_name: &str, own: Option<&str>, target: &dyn Target) -> Result<(String, apps::Reservation), String> {
    let base = if catalog::valid_label(&am.name) && am.name != HOME_NAME { am.name.clone() } else { default_name.to_string() };
    for i in 1..=MAX_SUFFIX {
        let cand = if i == 1 { base.clone() } else { format!("{base}-{i}") };
        let held = apps::reserved_by_other(&apps::RESERVED.lock().unwrap_or_else(|e| e.into_inner()), &am.id, &cand);
        if held || apps::validate_name(state, &am.id, &cand).is_err() {
            continue;
        }
        if own == Some(cand.as_str()) || free_on_lan(paths, target, &cand)? {
            if let Ok(r) = apps::reserve(paths, &am.id, &cand) {
                return Ok((cand, r));
            }
        }
    }
    Err("restore_no_free_name".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup_format::tests::{pw, TEST_LOG_N};
    use std::cell::RefCell;
    use std::collections::{BTreeMap, HashMap};
    use std::rc::Rc;

    type Data = Rc<RefCell<BTreeMap<String, Vec<u8>>>>;

    #[derive(Default)]
    struct FakeTarget {
        calls: RefCell<Vec<String>>,
        probes: HashMap<String, Probe>,
        lan_taken: Vec<String>,
        /// The PC has no LAN address: the LAN name check cannot run.
        no_lan: bool,
        fail_up: Vec<String>,
        data: Data,
        /// Free bytes in the distro and on Windows; `None`: plenty.
        distro_free: Option<u64>,
        windows_free: Option<u64>,
        fail_rollback: bool,
        fail_start_old: bool,
        /// The text a failing rollback gives (default `rollback failed`).
        rollback_error: Option<String>,
        panic_up: bool,
        /// A file whose presence `bring_up` records (`seen <name> true|false`).
        watch: Option<PathBuf>,
        /// `untrust_old_root` fails (the user declined Windows' confirmation).
        keep_old_root: bool,
        /// `bring_up` fails with this text.
        up_error: Option<String>,
        /// `distro_free` (between the verify and the second read) tries to change the backup file:
        /// `(file, replacement)` appends a byte to `file`, then moves `replacement` over it; whether
        /// each worked goes to `tampered`.
        tamper_on_space: Option<(PathBuf, PathBuf)>,
        tampered: RefCell<Vec<bool>>,
        /// `distro_free` sets this file's time a minute later (changing its attributes only, which
        /// the restore's hold does not stop), as a share that ignores the hold could change it.
        touch_on_space: Option<PathBuf>,
        fail_commit: bool,
        /// `(id, compose)` of the definition each `bring_up` was given.
        defs: RefCell<Vec<(String, String)>>,
        /// `(id, port)` of the definition each `bring_up` was given.
        up_ports: RefCell<Vec<(String, u16)>>,
        /// Ports something on this PC listens on (`port_free` says no); every other is free.
        busy_ports: Vec<u16>,
        /// `(id, chosen folders)` each `bring_up` was given.
        up_folders: RefCell<Vec<(String, BTreeMap<String, String>)>>,
        /// The extra secret names each `redactor` call was given.
        redactor_extras: RefCell<Vec<Vec<String>>>,
        /// `(restore-inflight.json, the app's record file)`: `commit` notes what it finds there.
        commit_view: Option<(PathBuf, PathBuf)>,
        /// `bring_up` makes a directory here (a record save that then fails).
        block_record: Option<PathBuf>,
        /// `bring_up` puts a directory in place of this file (`restore-inflight.json`): the turn's
        /// commit mark then cannot be written.
        block_mark: Option<PathBuf>,
        /// `after_state_rewind` fails with this text.
        rewind_error: Option<String>,
        /// `(id, dirs)` of each `folder` call: what the extract is told the state folders are.
        folder_dirs: RefCell<Vec<(String, Vec<String>)>>,
        /// Each app's snapshots, as `snapshots` lists them.
        snapshots: HashMap<String, Vec<String>>,
        /// `snapshots <id>` and `snapshot-delete <id> <name>`, in order.
        snapshot_calls: RefCell<Vec<String>>,
        /// `snapshots` fails.
        fail_snapshots: bool,
        /// `snapshot_delete` fails.
        fail_snapshot_delete: bool,
        /// The user cancels the run while this call runs (`up <id>`, `commit <id>`).
        cancel_at: Option<(&'static str, std::rc::Rc<Cell<bool>>)>,
    }

    struct FakeSink {
        key: String,
        buf: Vec<u8>,
        data: Data,
    }

    impl Write for FakeSink {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.buf.extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Sink for FakeSink {
        fn finish(self: Box<Self>) -> Result<(), String> {
            self.data.borrow_mut().insert(self.key, self.buf);
            Ok(())
        }
        fn abort(self: Box<Self>) -> String {
            String::new()
        }
    }

    impl FakeTarget {
        fn call(&self, c: String) {
            if let Some((at, cancel)) = &self.cancel_at {
                if c == *at || c.starts_with(&format!("{at} ")) {
                    cancel.set(true);
                }
            }
            self.calls.borrow_mut().push(c);
        }
        fn sink(&self, key: String) -> Box<dyn Sink> {
            Box::new(FakeSink { key, buf: vec![], data: self.data.clone() })
        }
    }

    impl Target for FakeTarget {
        fn probe(&self, id: &str, _: &[&str]) -> Result<Probe, String> {
            self.call(format!("probe {id}"));
            Ok(self.probes.get(id).cloned().unwrap_or_default())
        }
        fn set_aside(&self, id: &str, kept: &[String]) -> Result<(), String> {
            self.call(format!("aside {id}{}", kept.iter().map(|k| format!(" {k}")).collect::<String>()));
            Ok(())
        }
        fn roll_back(&self, id: &str, had_old: bool) -> Result<(), String> {
            self.call(format!("rollback {id} {had_old}"));
            if self.fail_rollback {
                return Err(self.rollback_error.clone().unwrap_or_else(|| "rollback failed".into()));
            }
            Ok(())
        }
        fn commit(&self, id: &str) -> Result<(), String> {
            self.call(format!("commit {id}"));
            if let Some((marker, record)) = &self.commit_view {
                let phase = std::fs::read(marker).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()).and_then(|v| v["phase"].as_str().map(String::from));
                self.call(format!("commit-saw marker={phase:?} record={}", record.is_file()));
            }
            if self.fail_commit {
                return Err("commit failed".into());
            }
            Ok(())
        }
        fn folder(&self, id: &str, dirs: &[String]) -> Result<Box<dyn Sink>, String> {
            self.call(format!("folder {id}"));
            self.folder_dirs.borrow_mut().push((id.to_string(), dirs.to_vec()));
            Ok(self.sink(format!("{id}/folder")))
        }
        fn volume(&self, id: &str, v: &VolumeManifest) -> Result<Box<dyn Sink>, String> {
            self.call(format!("volume {id} {}", v.podman_name));
            Ok(self.sink(format!("{id}/{}", v.podman_name)))
        }
        fn bring_up(&self, def: &AppDef, name: &str, claimed: bool, up: bool, folders: &BTreeMap<String, String>) -> Result<(), String> {
            let id = def.id();
            self.defs.borrow_mut().push((id.to_string(), def.compose().to_string()));
            self.up_ports.borrow_mut().push((id.to_string(), def.port()));
            self.up_folders.borrow_mut().push((id.to_string(), folders.clone()));
            self.call(format!("up {id} {name} claimed={claimed} up={up}"));
            assert!(!self.panic_up, "a bug in the middle of a restore");
            if let Some(p) = &self.block_record {
                std::fs::create_dir_all(p).unwrap();
            }
            if let Some(p) = &self.block_mark {
                std::fs::remove_file(p).unwrap();
                std::fs::create_dir_all(p.join("held")).unwrap();
            }
            if let Some(w) = &self.watch {
                self.call(format!("seen {} {}", w.file_name().unwrap().to_string_lossy(), w.exists()));
            }
            if self.fail_up.iter().any(|f| f == id) {
                return Err(format!("{id} did not answer on /health within 5 minutes"));
            }
            if let Some(e) = &self.up_error {
                return Err(e.clone());
            }
            Ok(())
        }
        fn start_old(&self, id: &str) -> Result<(), String> {
            self.call(format!("start_old {id}"));
            if self.fail_start_old { Err("compose failed".into()) } else { Ok(()) }
        }
        fn port_free(&self, port: u16) -> bool {
            !self.busy_ports.contains(&port)
        }
        fn after_state_rewind(&self, def: &AppDef, hook: &str) -> Result<String, String> {
            self.call(format!("rewind {} {hook}", def.id()));
            if let Some(e) = &self.rewind_error {
                return Err(e.clone());
            }
            Ok("scanned".into())
        }
        fn app_logs(&self, id: &str) -> Result<String, String> {
            self.call(format!("logs {id}"));
            Ok(format!("{id}_server  | 2026-11-27T08:20:00Z Failed to read /data/.immich; password=hunter22"))
        }
        fn name_free_on_lan(&self, name: &str) -> Result<bool, String> {
            self.call(format!("lan {name}"));
            if self.no_lan {
                return Err("no_lan_ip".into());
            }
            Ok(!self.lan_taken.iter().any(|t| t == name))
        }
        fn distro_free(&self) -> Result<u64, String> {
            if let Some((file, other)) = &self.tamper_on_space {
                let appended = std::fs::OpenOptions::new().append(true).open(file).and_then(|mut f| f.write_all(b"x")).is_ok();
                let moved = std::fs::rename(other, file).is_ok();
                self.tampered.borrow_mut().extend([appended, moved]);
            }
            if let Some(file) = &self.touch_on_space {
                use std::os::windows::fs::OpenOptionsExt;
                /// FILE_WRITE_ATTRIBUTES
                const WRITE_ATTRIBUTES: u32 = 0x100;
                let later = std::fs::metadata(file).unwrap().modified().unwrap() + Duration::from_secs(60);
                std::fs::OpenOptions::new().access_mode(WRITE_ATTRIBUTES).open(file).unwrap().set_modified(later).unwrap();
            }
            Ok(self.distro_free.unwrap_or(u64::MAX / 2))
        }
        fn windows_free(&self, _: &Path) -> Result<u64, String> {
            Ok(self.windows_free.unwrap_or(u64::MAX / 2))
        }
        fn redactor(&self, extra: &[String]) -> crate::redact::Redactor {
            self.redactor_extras.borrow_mut().push(extra.to_vec());
            crate::redact::Redactor::new(vec![FAKE_SECRET.into()])
        }
        fn untrust_old_root(&self) -> Result<String, String> {
            self.call("untrust old root".into());
            if self.keep_old_root {
                return Err("the current root is still trusted on this PC (removal declined?)".into());
            }
            Ok(crate::ca::UNTRUSTED.into())
        }
        fn trust_old_root(&self) -> Result<(), String> {
            self.call("trust old root".into());
            Ok(())
        }
        fn snapshots(&self, id: &str) -> Result<Vec<String>, String> {
            self.snapshot_calls.borrow_mut().push(format!("snapshots {id}"));
            if self.fail_snapshots {
                return Err("the state store is not mounted".into());
            }
            Ok(self.snapshots.get(id).cloned().unwrap_or_default())
        }
        fn snapshot_delete(&self, id: &str, name: &str) -> Result<(), String> {
            self.snapshot_calls.borrow_mut().push(format!("snapshot-delete {id} {name}"));
            if self.fail_snapshot_delete {
                return Err("snapshot delete failed".into());
            }
            Ok(())
        }
    }

    /// A secret value of an app's `.env`, as the fake target reports it.
    const FAKE_SECRET: &str = "s3cr3t-from-the-env-file";

    type OnProgress = Box<dyn Fn(&Progress)>;

    #[derive(Default)]
    struct FakeHost {
        events: RefCell<Vec<Progress>>,
        released: RefCell<Vec<(String, bool)>>,
        busy_refused: Vec<String>,
        ca_changes: Cell<u32>,
        /// Runs at every progress event (a test looks at the world during the run).
        on_progress: Option<OnProgress>,
        cancel: std::rc::Rc<Cell<bool>>,
    }

    impl Host for FakeHost {
        fn progress(&self, p: &Progress) {
            self.events.borrow_mut().push(p.clone());
            if let Some(f) = &self.on_progress {
                f(p);
            }
        }
        fn try_busy(&self, id: &str) -> bool {
            !self.busy_refused.iter().any(|b| b == id)
        }
        fn release(&self, id: &str, r: &Result<(), String>) {
            self.released.borrow_mut().push((id.to_string(), r.is_ok()));
        }
        fn apps_changed(&self) {}
        fn ca_changed(&self) {
            self.ca_changes.set(self.ca_changes.get() + 1);
        }
        fn cancelled(&self) -> bool {
            self.cancel.get()
        }
    }

    fn app(id: &str, name: &str, stopped: bool, volumes: &[&str]) -> AppManifest {
        AppManifest {
            id: id.into(),
            name: name.into(),
            claimed: true,
            stopped,
            size_bytes: 100,
            volumes: volumes.iter().map(|v| VolumeManifest { name: v.to_string(), podman_name: format!("{id}_{v}") }).collect(),
            images: vec![],
            record: None,
            older_than_installed: false,
        }
    }

    /// Bytes zstd cannot shrink, so a file with them reaches past age's first 64 KiB chunk (a byte
    /// changed there leaves the manifest readable).
    fn noise(len: usize) -> Vec<u8> {
        let mut x = 0x9e37_79b9_u32;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect()
    }

    fn stream(tag: &str, len: usize) -> Vec<u8> {
        (0..len).map(|i| (i as u8).wrapping_mul(31) ^ tag.as_bytes()[i % tag.len()]).collect()
    }

    /// A backup with the given apps (folder and volume streams from `stream`), a CA when given, and
    /// photos `(rel, content)`.
    fn write_backup(path: &Path, apps: &[AppManifest], ca: Option<(&str, &str)>, photos: &[(&str, &[u8])]) {
        write_backup_ordered(path, apps, ca, photos, false);
    }

    /// `photos_first`: Photos before the apps; without, apps first and Photos last (the order the
    /// backup writes, so Immich's database never references a photo the file misses).
    fn write_backup_ordered(path: &Path, apps: &[AppManifest], ca: Option<(&str, &str)>, photos: &[(&str, &[u8])], photos_first: bool) {
        write_backup_from(path, apps, ca, photos, photos_first, None, None);
    }

    /// A backup made by this PC's Konak (its install id and its proof made with this PC's key).
    fn write_own_backup(paths: &Paths, path: &Path, apps: &[AppManifest]) {
        write_backup_from(path, apps, None, &[], false, Some(crate::backup::install_id(paths)), Some(paths));
    }

    /// `install_id`: the Konak install that made the backup (`None`: unknown, never this PC's);
    /// `proven_by`: the Konak home whose key signs the manifest (`backup::own_proof`), for a backup made on this PC.
    fn write_backup_from(path: &Path, apps: &[AppManifest], ca: Option<(&str, &str)>, photos: &[(&str, &[u8])], photos_first: bool, install_id: Option<String>, proven_by: Option<&Paths>) {
        let mut m = Manifest {
            format: fmt::FORMAT,
            konak_version: "0.1.0".into(),
            install_id,
            own_proof: None,
            created_unix: 1,
            apps: apps.to_vec(),
            libraries: if photos.is_empty() { BTreeMap::new() } else { BTreeMap::from([("photos".to_string(), photos.iter().map(|p| p.1.len() as u64).sum())]) },
            content: BTreeMap::new(),
            konak_files: ca.iter().flat_map(|_| ["ca/root.crt".to_string(), "ca/root.key".to_string()]).chain(["state.json".into(), "settings.json".into()]).collect(),
        };
        if let Some(p) = proven_by {
            m.own_proof = crate::backup::own_proof(p, &m);
        }
        let file = io::BufWriter::new(std::fs::File::create(path).unwrap());
        let mut w = fmt::Writer::new(file, &pw("the backup password"), &m, TEST_LOG_N).unwrap();
        let add_photos = |w: &mut fmt::Writer<io::BufWriter<std::fs::File>>| {
            for (rel, body) in photos {
                w.add_reader(&format!("photos/{rel}"), body.len() as u64, *body, 0o644, 1).unwrap();
            }
        };
        if photos_first {
            add_photos(&mut w);
        }
        for a in apps {
            w.add_stream(&format!("apps/{}/folder", a.id), stream(&a.id, 3000).as_slice(), 1, &mut |_| {}).unwrap();
            for v in &a.volumes {
                w.add_stream(&format!("apps/{}/volumes/{}", a.id, v.name), stream(&v.podman_name, 5000).as_slice(), 1, &mut |_| {}).unwrap();
            }
        }
        if let Some((crt, key)) = ca {
            w.add_bytes("konak/ca/root.crt", crt.as_bytes(), 0o600, 1).unwrap();
            w.add_bytes("konak/ca/root.key", key.as_bytes(), 0o600, 1).unwrap();
        }
        w.add_bytes("konak/state.json", b"{}", 0o600, 1).unwrap();
        w.add_bytes("konak/settings.json", b"{}", 0o600, 1).unwrap();
        if !photos_first {
            add_photos(&mut w);
        }
        let (mut f, _) = w.finish(1).unwrap();
        f.flush().unwrap();
    }

    fn setup(tag: &str, installed: &[(&str, &str, bool)]) -> (Paths, PathBuf) {
        let paths = crate::settings::tests::temp_paths(&format!("restore-{tag}"));
        let st = State { done: true, apps: installed.iter().map(|(id, name, stopped)| InstalledApp { id: id.to_string(), name: name.to_string(), installed_unix: 7, claimed: true, stopped: *stopped, last_update: None, skipped_revision: None }).collect(), ..State::default() };
        st.save(&paths);
        let file = paths.home.join("b.konakbackup");
        (paths, file)
    }

    /// `photos`: the Photos library is chosen too.
    fn request(file: &Path, apps: &[&str], replace: bool, photos: bool) -> Request {
        Request {
            path: file.to_string_lossy().to_string(),
            password: "the backup password".into(),
            apps: apps.iter().map(|a| a.to_string()).collect(),
            replace: if replace { apps.iter().map(|a| a.to_string()).collect() } else { vec![] },
            libraries: if photos { vec!["photos".into()] } else { vec![] },
            ..Request::default()
        }
    }

    /// A backup of `apps` made by this PC's Konak, with user files at their entry paths
    /// (`content/<app>/<VAR>/<rel>`, `photos/<rel>`) after the apps, as a backup writes them.
    fn write_backup_with_files(paths: &Paths, path: &Path, apps: &[AppManifest], files: &[(&str, &[u8])]) {
        let mut m = Manifest {
            format: fmt::FORMAT,
            konak_version: "0.1.0".into(),
            install_id: Some(crate::backup::install_id(paths)),
            own_proof: None,
            created_unix: 1,
            apps: apps.to_vec(),
            libraries: BTreeMap::new(),
            content: BTreeMap::new(),
            konak_files: vec!["state.json".into()],
        };
        for (entry, body) in files {
            let n = body.len() as u64;
            match fmt::parse_entry(entry) {
                Some(Entry::Content { app, .. }) => *m.content.entry(app).or_default() += n,
                Some(Entry::Library { library, .. }) => *m.libraries.entry(library).or_default() += n,
                other => panic!("not a user file: {entry} {other:?}"),
            }
        }
        m.own_proof = crate::backup::own_proof(paths, &m);
        let file = io::BufWriter::new(std::fs::File::create(path).unwrap());
        let mut w = fmt::Writer::new(file, &pw("the backup password"), &m, TEST_LOG_N).unwrap();
        for a in apps {
            w.add_stream(&format!("apps/{}/folder", a.id), stream(&a.id, 3000).as_slice(), 1, &mut |_| {}).unwrap();
        }
        w.add_bytes("konak/state.json", b"{}", 0o600, 1).unwrap();
        w.add_bytes("konak/settings.json", b"{}", 0o600, 1).unwrap();
        for (entry, body) in files {
            w.add_reader(entry, body.len() as u64, *body, 0o644, 1).unwrap();
        }
        let (mut f, _) = w.finish(1).unwrap();
        f.flush().unwrap();
    }

    /// The catalog's vaultwarden definition with one content folder (`FILES`) and an
    /// `after_state_rewind` hook, as a record of this PC's own backup (so it is trusted).
    fn app_with_content(name: &str, stopped: bool) -> AppManifest {
        let mut rec = foreign_record();
        rec.definition.definition_mut().storage.insert("FILES".into(), catalog::Storage::Content { owner: 33, mode: "0770".into() });
        rec.definition.definition_mut().runs_as = Some((33, 33));
        rec.definition.definition_mut().after_state_rewind = Some("occ files:scan --all".into());
        let mut a = app("vaultwarden", name, stopped, &[]);
        a.record = Some(serde_json::to_value(&rec).unwrap());
        a
    }

    fn restore(paths: &Paths, host: &FakeHost, target: &FakeTarget, req: &Request) -> Result<Summary, Failed> {
        // Other tests (backup's) hold the guard for a moment.
        let guard = crate::backup::tests::test_guard();
        run(paths, host, target, &guard, req)
    }

    /// A saved record with the port this PC gave it (checked to be one of the block) set back to 0, to
    /// compare with a backup's record that has none.
    fn portless(saved: Result<crate::records::Loaded, String>) -> Result<crate::records::Loaded, String> {
        saved.map(|l| match l {
            crate::records::Loaded::Known(mut r) => {
                assert!(records::has_port(r.definition.port()), "{}", r.definition.port());
                r.definition.definition_mut().port = 0;
                crate::records::Loaded::Known(r)
            }
            other => other,
        })
    }

    /// The catalog's definition of `id`, its compose changed so a restore from the backup's record
    /// can be told from one from the catalog.
    fn frozen_record(id: &str) -> crate::records::InstallRecord {
        let mut rec = crate::records::from_catalog(catalog::get(id).unwrap());
        rec.definition.definition_mut().compose.push_str("
# frozen in the backup
");
        rec
    }

    #[test]
    fn restore_renders_from_the_backup_record() {
        let (paths, file) = setup("record", &[]);
        let rec = frozen_record("vaultwarden");
        let mut a = app("vaultwarden", "vault-rec", false, &[]);
        a.record = Some(serde_json::to_value(&rec).unwrap());
        write_own_backup(&paths, &file, &[a]);
        let (host, target) = (FakeHost::default(), FakeTarget::default());
        let summary = restore(&paths, &host, &target, &request(&file, &["vaultwarden"], false, false)).unwrap();
        let saved = crate::records::load(&paths, "vaultwarden");
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(summary.restored.len(), 1, "{summary:?}");
        assert_eq!(*target.defs.borrow(), [("vaultwarden".to_string(), rec.definition.compose().to_string())]);
        assert_ne!(rec.definition.compose(), catalog::get("vaultwarden").unwrap().compose());
        assert_eq!(portless(saved), Ok(crate::records::Loaded::Known(rec)), "the record is written after the restore");
    }

    /// While an update of the app did not finish, a restore refuses it before anything changes (its
    /// recovery would rewind the app's state over it).
    #[test]
    fn a_restore_refuses_an_app_an_unfinished_update_names() {
        let (paths, file) = setup("update-unfinished", &[("vaultwarden", "vault", false)]);
        write_own_backup(&paths, &file, &[app("vaultwarden", "vault", false, &[])]);
        std::fs::write(paths.home.join("update-inflight.json"), br#"{"id":"vaultwarden"}"#).unwrap();
        let (host, target) = (FakeHost::default(), FakeTarget::default());
        let refused = restore(&paths, &host, &target, &request(&file, &["vaultwarden"], true, false));
        let untouched = target.defs.borrow().is_empty();
        let _ = std::fs::remove_dir_all(&paths.home);
        let f = refused.unwrap_err();
        assert_eq!((f.step, f.error.as_str()), (CHECK, "update_unfinished"));
        assert!(untouched);
    }

    /// The catalog's vaultwarden record with a `post_rename` of its own (run as root on a rename).
    fn foreign_record() -> crate::records::InstallRecord {
        let mut rec = frozen_record("vaultwarden");
        rec.definition.definition_mut().post_rename = Some("touch /root/not-from-this-catalog".into());
        assert_ne!(rec.definition.hook(Moment::AfterRename), catalog::get("vaultwarden").unwrap().hook(Moment::AfterRename));
        rec
    }

    /// A record not proven this install's that equals none of the catalog's definitions is never
    /// run, and no other definition is rendered over its data: that app is refused before anything
    /// of it is touched; the other apps are restored.
    #[test]
    fn a_foreign_backups_differing_record_is_refused_for_that_app() {
        for (tag, install_id) in [("foreign-other", Some("0".repeat(32))), ("foreign-none", None)] {
            let (paths, file) = setup(&format!("record-{tag}"), &[]);
            let mut a = app("vaultwarden", "vault-f", false, &[]);
            a.record = Some(serde_json::to_value(foreign_record()).unwrap());
            write_backup_from(&file, &[a, app("nextcloud", "git-f", false, &[])], None, &[], false, install_id, None);
            let (host, target) = (FakeHost::default(), FakeTarget::default());
            let summary = restore(&paths, &host, &target, &request(&file, &["vaultwarden", "nextcloud"], false, false)).unwrap();
            let saved = crate::records::load(&paths, "vaultwarden");
            let _ = std::fs::remove_dir_all(&paths.home);
            let failed: Vec<(&str, &str)> = summary.failed.iter().map(|f| (f.id.as_str(), f.error.as_str())).collect();
            assert_eq!(failed, [("vaultwarden", "restore_record_not_trusted")], "{tag}");
            assert_eq!(summary.restored.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["nextcloud"], "{tag}");
            assert!(target.calls.borrow().iter().all(|c| !c.contains("vaultwarden")), "{tag}: {:?}", target.calls.borrow());
            assert_eq!(saved, Ok(crate::records::Loaded::Missing), "{tag}: no record written");
        }
    }

    /// A backup's record from before the catalog folder (the format-3 fixtures: a port, hooks inline)
    /// is trusted as the catalog's definition on the backup's port; this PC's own backup keeps the
    /// record as it is.
    #[test]
    fn a_format3_record_of_a_backup_keeps_its_port() {
        // The frozen files, not the catalog: an app added later has none, and a later revision of
        // an app is compared as the fixture's own revision.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/testdata/records/format3");
        let mut seen = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let file = entry.unwrap().path();
            if file.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            seen += 1;
            let value: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
            let rec = records::decode(value.clone()).unwrap();
            // An app that left the catalog: this install's own backup still restores from the record, a
            // backup of another install is refused (`unknown_app`), as no definition can vouch for it.
            if catalog::departed(rec.definition.id()) {
                let mut am = app(rec.definition.id(), rec.definition.default_name(), false, &[]);
                am.record = Some(value);
                assert_eq!(restore_definition_with(&am, true, &[]), Ok((rec.definition.clone(), rec.clone())), "{}", file.display());
                assert_eq!(restore_definition_with(&am, false, &[]), Err("unknown_app".to_string()), "{}", file.display());
                continue;
            }
            let m = catalog::definition(rec.definition.id(), rec.definition.revision()).unwrap_or_else(|| panic!("{}: revision not in the catalog", file.display()));
            assert!(records::has_port(rec.definition.port()), "{}", m.id());
            let mut am = app(m.id(), m.default_name(), false, &[]);
            am.record = Some(value);
            let defs = catalog::definitions(m.id());
            let (def, saved) = restore_definition_with(&am, false, &defs).unwrap();
            assert_eq!(def, m.with_port(rec.definition.port()), "{}: the catalog's, on the backup's port", m.id());
            assert_eq!(saved, records::from_catalog(&def), "{}", m.id());
            assert_eq!(restore_definition_with(&am, true, &defs), Ok((rec.definition.clone(), rec)), "{}", m.id());
        }
        assert!(seen >= 5, "the fixtures are read ({seen})");
    }

    /// The turn gives the app its port on this PC: the backup's when no record here holds it and it
    /// is free; another when an app here took it since (and the saved record holds that one); the
    /// installed app's own when it is replaced.
    #[test]
    fn a_restored_app_gets_a_port_on_this_pc() {
        let run = |tag: &str, installed: &[(&str, &str, bool)], here: &[(&str, u16)], busy: &[u16]| {
            let (paths, file) = setup(tag, installed);
            for (id, port) in here {
                crate::records::save(&paths, &records::from_catalog(&catalog::get(id).unwrap().with_port(*port))).unwrap();
            }
            let mut a = app("vaultwarden", &format!("vault-{tag}"), false, &[]);
            a.record = Some(serde_json::to_value(records::from_catalog(&catalog::get("vaultwarden").unwrap().with_port(17166))).unwrap());
            write_backup(&file, &[a], None, &[]);
            let (host, target) = (FakeHost::default(), FakeTarget { busy_ports: busy.to_vec(), ..FakeTarget::default() });
            let summary = restore(&paths, &host, &target, &request(&file, &["vaultwarden"], !installed.is_empty(), false)).unwrap();
            let saved = match crate::records::load(&paths, "vaultwarden") {
                Ok(crate::records::Loaded::Known(r)) => r.definition.port(),
                other => panic!("{tag}: {other:?}"),
            };
            let up: Vec<u16> = target.up_ports.borrow().iter().map(|(_, p)| *p).collect();
            let _ = std::fs::remove_dir_all(&paths.home);
            assert_eq!(summary.restored.len(), 1, "{tag}: {summary:?}");
            assert_eq!(up, [saved], "{tag}: rendered on the port it saves");
            saved
        };
        // The probe is the fake's (`FakeTarget::port_free`): no test needs a real port to be free.
        assert_eq!(run("port-kept", &[], &[], &[]), 17166);
        let moved = run("port-taken", &[], &[("nextcloud", 17166)], &[]);
        assert!(moved != 17166 && catalog::PORT_RANGE.contains(&moved), "{moved}");
        // Something else on this PC listens on it: another one, never probed for real.
        let busy = run("port-busy", &[], &[], &[17166]);
        assert!(busy != 17166 && catalog::PORT_RANGE.contains(&busy), "{busy}");
        // The installed app's own port is never probed (the app may be running on it).
        assert_eq!(run("port-replaced", &[("vaultwarden", "vault", false)], &[("vaultwarden", 17167)], &[17167]), 17167);
    }

    /// A database image refuses data of another major version: a restore of an older backup must
    /// know its limit (`image_versions`), or it would bring the old data under the new image. So
    /// every database image of the catalog (`catalog::is_db_image`, any revision) has its entry; a
    /// new app with one adds it to `MIGRATION_LIMITS`.
    #[test]
    fn every_database_image_of_the_catalog_has_a_migration_limit() {
        let mut seen = 0;
        for m in catalog::all().iter().flat_map(|m| catalog::definitions(m.id())) {
            for repo in m.images().keys().filter(|r| catalog::is_db_image(r)) {
                seen += 1;
                assert!(MIGRATION_LIMITS.iter().any(|(r, _)| r == repo), "{}: {repo} has no MIGRATION_LIMITS entry", m.id());
            }
        }
        assert!(seen > 0, "the catalog has database images");
    }

    /// A backup of an app installed before 2026-11-27 holds a port of the old 47100-47199 block: it
    /// restores. Over the app on this PC it keeps the port of its own record; on another PC it gets
    /// one from the block, as any port Konak assigns.
    #[test]
    fn a_backup_on_an_old_block_port_restores() {
        let run = |tag: &str, installed: &[(&str, &str, bool)], here: &[(&str, u16)]| {
            let (paths, file) = setup(tag, installed);
            for (id, port) in here {
                crate::records::save(&paths, &records::from_catalog(&catalog::get(id).unwrap().with_port(*port))).unwrap();
            }
            let mut a = app("vaultwarden", &format!("vault-{tag}"), false, &[]);
            a.record = Some(serde_json::to_value(records::from_catalog(&catalog::get("vaultwarden").unwrap().with_port(47101))).unwrap());
            write_backup(&file, &[a], None, &[]);
            let (host, target) = (FakeHost::default(), FakeTarget::default());
            let summary = restore(&paths, &host, &target, &request(&file, &["vaultwarden"], !installed.is_empty(), false)).unwrap();
            let saved = crate::records::load(&paths, "vaultwarden");
            let _ = std::fs::remove_dir_all(&paths.home);
            assert_eq!(summary.restored.len(), 1, "{tag}: {summary:?}");
            match saved {
                Ok(crate::records::Loaded::Known(r)) => r.definition.port(),
                other => panic!("{tag}: {other:?}"),
            }
        };
        assert_eq!(run("old-block-here", &[("vaultwarden", "vault", false)], &[("vaultwarden", 47101)]), 47101);
        let elsewhere = run("old-block-elsewhere", &[], &[]);
        assert!(catalog::PORT_RANGE.contains(&elsewhere), "{elsewhere}");
    }

    /// No port left on this PC: that app fails with `install_no_free_port` before anything of it
    /// changes (no busy mark, no marker, nothing in the distro, no record).
    #[test]
    fn a_restore_without_a_free_port_fails_the_app_before_it_changes() {
        let (paths, file) = setup("port-none", &[]);
        for (i, port) in catalog::PORT_RANGE.enumerate() {
            let mut m = catalog::get("jellyfin").unwrap().with_port(port);
            m.definition_mut().id = format!("app{i}");
            crate::records::save(&paths, &records::from_catalog(&m)).unwrap();
        }
        write_backup(&file, &[app("vaultwarden", "vault-none", false, &[])], None, &[]);
        let (host, target) = (FakeHost::default(), FakeTarget::default());
        let summary = restore(&paths, &host, &target, &request(&file, &["vaultwarden"], false, false)).unwrap();
        let saved = crate::records::load(&paths, "vaultwarden");
        let marker = paths.home.join("restore-inflight.json").exists();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(summary.restored.is_empty(), "{summary:?}");
        assert_eq!(summary.failed.iter().map(|f| f.error.as_str()).collect::<Vec<_>>(), ["install_no_free_port"]);
        // Only the plan's read-only look at the distro.
        assert_eq!(*target.calls.borrow(), ["probe vaultwarden"]);
        assert!(host.released.borrow().is_empty(), "never marked busy");
        assert_eq!(saved, Ok(crate::records::Loaded::Missing));
        assert!(!marker);
    }

    /// A backup's record without a revision (backfilled before records had one) equal to an older
    /// embedded definition is restored on that definition, never on the newest.
    #[test]
    fn a_record_without_a_revision_equal_to_an_older_definition_is_restored_on_it() {
        // The test catalog's demo app has revisions 1 and 2.
        let cat = catalog::parse_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src/testdata/catalog")).unwrap();
        let defs = cat.definitions("demo");
        let r1 = defs[0];
        assert!(cat.get("demo").unwrap().revision() > 1, "demo has a newer revision than 1");
        let mut rec = records::from_catalog(r1);
        rec.revision = None;
        let mut am = app("demo", "films", false, &[]);
        am.record = Some(serde_json::to_value(&rec).unwrap());
        assert_eq!(restore_definition_with(&am, false, &defs), Ok((r1.clone(), records::from_catalog(r1))));
    }

    #[test]
    fn this_pcs_own_backup_keeps_a_record_that_differs_from_the_catalog() {
        let (paths, file) = setup("record-own", &[]);
        let rec = foreign_record();
        let mut a = app("vaultwarden", "vault-own", false, &[]);
        a.record = Some(serde_json::to_value(&rec).unwrap());
        write_own_backup(&paths, &file, &[a]);
        let (host, target) = (FakeHost::default(), FakeTarget::default());
        let summary = restore(&paths, &host, &target, &request(&file, &["vaultwarden"], false, false)).unwrap();
        let saved = crate::records::load(&paths, "vaultwarden");
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(summary.restored.len(), 1, "{summary:?}");
        assert_eq!(*target.defs.borrow(), [("vaultwarden".to_string(), rec.definition.compose().to_string())]);
        assert_eq!(portless(saved), Ok(crate::records::Loaded::Known(rec)));
    }

    /// A restore never saves the other PC's content folders: on a PC without the app the record gets
    /// this PC's default folder, over an installed app it keeps that app's own folder here.
    /// An app whose state comes back while a folder of its user files (content, a library it writes
    /// to) got nothing in this run and is empty here is named with that folder: it may not start
    /// until its files are restored too. A folder that holds files here, a restored one, a
    /// read-only library and an app without user files are not named.
    #[test]
    fn restored_apps_name_their_empty_user_folders_that_were_not_restored() {
        let run = |tag: &str, photos_here: bool, photos_chosen: bool| {
            let (paths, file) = setup(tag, &[]);
            // Folders only (the mount points a run of the app leaves) are still empty.
            std::fs::create_dir_all(paths.photos.join("thumbs").join("x")).unwrap();
            if photos_here {
                std::fs::write(paths.photos.join("thumbs").join("x").join("here.jpg"), b"x").unwrap();
            }
            let apps = [app("immich", "pics", false, &[]), app("nextcloud", "files", false, &[]), app("jellyfin", "films", false, &[]), app("vaultwarden", "vault", false, &[])];
            write_backup(&file, &apps, None, &[("a.jpg", b"photo")]);
            let (host, target) = (FakeHost::default(), FakeTarget::default());
            let summary = restore(&paths, &host, &target, &request(&file, &["immich", "nextcloud", "jellyfin", "vaultwarden"], false, photos_chosen)).unwrap();
            let nc_folder = match crate::records::load(&paths, "nextcloud") {
                Ok(crate::records::Loaded::Known(r)) => r.storage_paths["NC_FILES"].clone(),
                other => panic!("{tag}: {other:?}"),
            };
            let photos = paths.photos.to_string_lossy().into_owned();
            let _ = std::fs::remove_dir_all(&paths.home);
            assert!(summary.failed.is_empty(), "{tag}: {:?}", summary.failed);
            let got: Vec<(String, String)> = summary.files_missing.iter().map(|f| (f.id.clone(), f.folder.clone())).collect();
            (got, photos, nc_folder)
        };
        let (none, photos, nc) = run("missing-none", false, false);
        assert_eq!(none, [("immich".to_string(), photos), ("nextcloud".to_string(), nc.clone())]);
        let (here, _, nc) = run("missing-here", true, false);
        assert_eq!(here, [("nextcloud".to_string(), nc)], "the Photos folder holds files here");
        let (chosen, _, nc) = run("missing-chosen", false, true);
        assert_eq!(chosen, [("nextcloud".to_string(), nc)], "the Photos library was restored");
    }

    /// A folder is empty only when Konak could read all of it: a link or junction inside (not
    /// followed) or a folder that cannot be read is "could not tell" (`None`), never named as empty.
    /// A missing folder, or one with folders only, is empty.
    #[test]
    fn a_folder_that_cannot_be_read_whole_is_not_called_empty() {
        let base = std::env::temp_dir().join(format!("konak-holds-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let elsewhere = base.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("photo.jpg"), b"x").unwrap();
        let (folders, file, linked) = (base.join("folders"), base.join("file"), base.join("linked"));
        std::fs::create_dir_all(folders.join("a").join("b")).unwrap();
        std::fs::create_dir_all(&file).unwrap();
        std::fs::write(file.join("x"), b"x").unwrap();
        std::fs::create_dir_all(&linked).unwrap();
        let made = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(linked.join("photos")).arg(&elsewhere).stdout(std::process::Stdio::null()).status().unwrap();
        let got = [holds_a_file(&base.join("missing")), holds_a_file(&folders), holds_a_file(&file), holds_a_file(&linked)];
        let _ = std::fs::remove_dir(linked.join("photos"));
        let _ = std::fs::remove_dir_all(&base);
        assert!(made.success(), "junction");
        assert_eq!(got, [Some(false), Some(false), Some(true), None]);
    }

    /// An app that fails its health checks because its files are missing is named with the empty
    /// folder too, next to its failure.
    #[test]
    fn a_failed_app_names_its_empty_user_folder() {
        let (paths, file) = setup("missing-failed", &[]);
        write_backup(&file, &[app("immich", "pics", false, &[])], None, &[]);
        let host = FakeHost::default();
        let target = FakeTarget { fail_up: vec!["immich".into()], ..Default::default() };
        let summary = restore(&paths, &host, &target, &request(&file, &["immich"], false, false)).unwrap();
        let photos = paths.photos.to_string_lossy().into_owned();
        let _ = std::fs::remove_dir_all(&paths.home);
        let failed: Vec<(&str, &str)> = summary.failed.iter().map(|f| (f.id.as_str(), f.error.as_str())).collect();
        assert_eq!(failed, [("immich", "restore_app_unhealthy")]);
        assert!(summary.restored.is_empty());
        assert_eq!(summary.files_missing, [FilesMissing { id: "immich".into(), folder: photos }]);
    }

    #[test]
    fn a_restored_record_names_this_pcs_content_folders() {
        let backup_rec = || {
            let mut rec = foreign_record();
            rec.definition.definition_mut().storage.insert("FILES".into(), catalog::Storage::Content { owner: 33, mode: "0770".into() });
            // Content comes with who the app runs as and its rewind hook (`catalog::check_contract`).
            rec.definition.definition_mut().runs_as = Some((33, 33));
            rec.definition.definition_mut().after_state_rewind = Some("true".into());
            rec.storage_paths.insert("FILES".into(), r"Z:\OtherPC\files".into());
            rec
        };
        let run = |tag: &str, installed: &[(&str, &str, bool)], local: Option<&str>| {
            let (paths, file) = setup(tag, installed);
            if let Some(folder) = local {
                let mut here = backup_rec();
                here.storage_paths.insert("FILES".into(), folder.into());
                crate::records::save(&paths, &here).unwrap();
            }
            let mut a = app("vaultwarden", "vault-own", false, &[]);
            a.record = Some(serde_json::to_value(backup_rec()).unwrap());
            write_own_backup(&paths, &file, &[a]);
            let (host, target) = (FakeHost::default(), FakeTarget::default());
            let summary = restore(&paths, &host, &target, &request(&file, &["vaultwarden"], local.is_some(), false)).unwrap();
            let saved = crate::records::load(&paths, "vaultwarden");
            let default = paths.data.join(backup_rec().definition.default_name()).to_string_lossy().into_owned();
            let _ = std::fs::remove_dir_all(&paths.home);
            assert_eq!(summary.restored.len(), 1, "{tag}: {summary:?}");
            let Ok(crate::records::Loaded::Known(saved)) = saved else { panic!("{tag}: {saved:?}") };
            (saved.storage_paths, default)
        };
        let (new_pc, default) = run("folders-new-pc", &[], None);
        assert_eq!(new_pc, [("FILES".to_string(), default)].into_iter().collect());
        let (over, _) = run("folders-over", &[("vaultwarden", "vault-own", false)], Some(r"D:\Here\files"));
        assert_eq!(over, [("FILES".to_string(), r"D:\Here\files".to_string())].into_iter().collect());
    }

    #[test]
    fn a_foreign_record_equal_to_this_catalog_is_used() {
        let (paths, file) = setup("record-foreign-equal", &[]);
        let mut rec = crate::records::from_catalog(catalog::get("vaultwarden").unwrap());
        // Told apart from a record made from the catalog by its revision.
        rec.revision = None;
        let mut a = app("vaultwarden", "vault-eq", false, &[]);
        a.record = Some(serde_json::to_value(&rec).unwrap());
        write_backup_from(&file, &[a], None, &[], false, Some("0".repeat(32)), None);
        let (host, target) = (FakeHost::default(), FakeTarget::default());
        let summary = restore(&paths, &host, &target, &request(&file, &["vaultwarden"], false, false)).unwrap();
        let saved = crate::records::load(&paths, "vaultwarden");
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(summary.restored.len(), 1, "{summary:?}");
        // Equal to the catalog's definition: the record saved is made from that definition.
        assert_eq!(portless(saved), Ok(crate::records::Loaded::Known(crate::records::from_catalog(catalog::get("vaultwarden").unwrap()))));
    }

    #[test]
    fn a_replace_over_a_newer_or_unreadable_local_record_is_refused_for_that_app() {
        let newer = format!(r#"{{"format":{},"definition":{{"port":17150,"health_path":"/h"}}}}"#, records::FORMAT + 1);
        // `installed` false: the app is not installed here, only a stale record is (it blocks just the same).
        for (tag, text, code, installed) in [
            ("newer", newer.as_str(), "record_newer", true),
            ("unreadable", "{oops", "record_unreadable", true),
            ("newer-not-installed", newer.as_str(), "record_newer", false),
            ("unreadable-not-installed", "{oops", "record_unreadable", false),
        ] {
            let on_pc: &[(&str, &str, bool)] = if installed { &[("vaultwarden", "vault-l", false), ("nextcloud", "git-l", false)] } else { &[("nextcloud", "git-l", false)] };
            let (paths, file) = setup(&format!("replace-local-{tag}"), on_pc);
            write_backup(&file, &[app("vaultwarden", "vault-l", false, &[]), app("nextcloud", "git-l", false, &[])], None, &[]);
            std::fs::create_dir_all(paths.records_dir()).unwrap();
            std::fs::write(paths.records_dir().join("vaultwarden.json"), text).unwrap();
            let (host, target) = (FakeHost::default(), FakeTarget::default());
            let summary = restore(&paths, &host, &target, &request(&file, &["vaultwarden", "nextcloud"], true, false)).unwrap();
            let left = std::fs::read_to_string(paths.records_dir().join("vaultwarden.json")).unwrap();
            let _ = std::fs::remove_dir_all(&paths.home);
            let failed: Vec<(&str, &str)> = summary.failed.iter().map(|f| (f.id.as_str(), f.error.as_str())).collect();
            assert_eq!(failed, [("vaultwarden", code)], "{tag}");
            assert_eq!(summary.restored.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["nextcloud"], "{tag}");
            assert!(target.calls.borrow().iter().all(|c| !c.contains("vaultwarden")), "{tag}: {:?}", target.calls.borrow());
            assert_eq!(left, text, "{tag}: the local record is left alone");
        }
    }

    #[test]
    fn a_foreign_record_of_an_app_this_catalog_lacks_is_refused() {
        let (paths, file) = setup("record-foreign-unknown", &[]);
        let mut rec = foreign_record();
        rec.definition.definition_mut().id = "gone-app".into();
        let mut a = app("gone-app", "gone", false, &[]);
        a.record = Some(serde_json::to_value(&rec).unwrap());
        write_backup_from(&file, &[a], None, &[], false, Some("0".repeat(32)), None);
        let (host, target) = (FakeHost::default(), FakeTarget::default());
        let r = restore(&paths, &host, &target, &request(&file, &["gone-app"], false, false));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.unwrap_err().error, "unknown_app");
        assert!(target.defs.borrow().is_empty());
    }

    #[test]
    fn restore_without_record_uses_catalog_and_writes_record() {
        let (paths, file) = setup("no-record", &[]);
        write_backup(&file, &[app("vaultwarden", "vault-nr", false, &[])], None, &[]);
        let (host, target) = (FakeHost::default(), FakeTarget::default());
        let summary = restore(&paths, &host, &target, &request(&file, &["vaultwarden"], false, false)).unwrap();
        let saved = crate::records::load(&paths, "vaultwarden");
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(summary.restored.len(), 1, "{summary:?}");
        let cat = catalog::get("vaultwarden").unwrap();
        assert_eq!(*target.defs.borrow(), [("vaultwarden".to_string(), cat.compose().to_string())]);
        assert_eq!(portless(saved), Ok(crate::records::Loaded::Known(crate::records::from_catalog(cat))));
    }

    /// app-restore.sh's exit 8 (the state store is not mounted) is `storage_not_ready`, with or
    /// without the data stream; another exit 8 or failure keeps its text.
    #[test]
    fn a_step_without_the_store_is_storage_not_ready() {
        let paths = crate::settings::tests::temp_paths("restore-no-store");
        let fake = shell::fake::distro(|_, args| match args[0] {
            "commit" => shell::Out { ok: false, code: Some(8), text: "the state store is not mounted at /var/lib/konak/apps\n".into() },
            _ => shell::Out { ok: false, code: Some(8), text: "something else\n".into() },
        });
        let commit = DistroTarget(&paths).commit("jellyfin");
        let other = DistroTarget(&paths).set_aside("jellyfin", &[]);
        drop(fake);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(commit, Err("storage_not_ready".into()));
        assert!(other.unwrap_err().starts_with("aside of jellyfin failed"));
        assert_eq!(store_error(true, "exit Some(8): the state store is not mounted at /x"), Some("storage_not_ready".into()));
        assert_eq!(store_error(false, "the state store is not mounted"), None);
    }

    /// A rollback of an app new to this PC also removes its mount units, then its subvolume and
    /// cache (`app-delete`); one with data from before puts that back and rewrites its mount units
    /// from its own record (the failed render wrote the backup definition's), without starting them.
    #[test]
    fn a_rollback_of_a_new_app_removes_its_units_and_cache() {
        let paths = crate::settings::tests::temp_paths("restore-rollback-new");
        let calls = std::rc::Rc::new(RefCell::new(vec![]));
        let seen = calls.clone();
        let fake = shell::fake::distro(move |script, args| {
            let name = if script == RESTORE_SH { "restore" } else if script == crate::installer::STORAGE_SH { "storage" } else { "other" };
            seen.borrow_mut().push(format!("{name} {}", args.join(" ")));
            shell::Out { ok: true, code: Some(0), text: String::new() }
        });
        let new = DistroTarget(&paths).roll_back("jellyfin", false);
        let new_calls = std::mem::take(&mut *calls.borrow_mut());
        let rec = apps::new_record(&paths, catalog::get("jellyfin").unwrap(), &BTreeMap::new()).unwrap();
        crate::records::save(&paths, &rec).unwrap();
        let spec = apps::mount_spec(&paths, &rec.definition, Some(&rec.storage_paths), &BTreeMap::new(), false).unwrap();
        let old = DistroTarget(&paths).roll_back("jellyfin", true);
        drop(fake);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!((new, old), (Ok(()), Ok(())));
        assert_eq!(new_calls, ["restore rollback jellyfin 0", "storage mounts-remove jellyfin", "storage app-delete jellyfin"]);
        assert!(spec.contains("MEDIA"), "{spec}");
        assert_eq!(*calls.borrow(), ["restore rollback jellyfin 1".to_string(), format!("storage mounts-write jellyfin {}", apps::b64(&spec))]);
    }

    /// The extract of every catalog app is given the folders its state uses (`state_dirs`): what
    /// `FOLDER_SH` puts at the top of its backup besides `.env` and `compose.yml`.
    #[test]
    fn the_extract_is_given_the_state_folders_of_the_definition() {
        for m in catalog::all() {
            let (paths, file) = setup(&format!("state-dirs-{}", m.id()), &[]);
            write_own_backup(&paths, &file, &[app(m.id(), &format!("{}-sd", m.id()), false, &[])]);
            let (host, target) = (FakeHost::default(), FakeTarget::default());
            let summary = restore(&paths, &host, &target, &request(&file, &[m.id()], false, false)).unwrap();
            let _ = std::fs::remove_dir_all(&paths.home);
            assert_eq!(summary.restored.len(), 1, "{}: {summary:?}", m.id());
            let dirs = m.state_dirs();
            assert!(!dirs.is_empty(), "{}", m.id());
            assert_eq!(*target.folder_dirs.borrow(), [(m.id().to_string(), dirs)]);
        }
    }

    #[test]
    fn restore_refuses_a_newer_record() {
        let (paths, file) = setup("record-newer", &[]);
        let mut newer = app("vaultwarden", "vault-new", false, &[]);
        newer.record = Some(serde_json::json!({ "format": records::FORMAT + 1, "anything": [1, 2] }));
        write_backup(&file, &[newer, app("nextcloud", "git-new", false, &[])], None, &[]);
        let (host, target) = (FakeHost::default(), FakeTarget::default());
        let summary = restore(&paths, &host, &target, &request(&file, &["vaultwarden", "nextcloud"], false, false)).unwrap();
        let record_of_newer = crate::records::load(&paths, "vaultwarden");
        let _ = std::fs::remove_dir_all(&paths.home);
        let failed: Vec<(&str, &str)> = summary.failed.iter().map(|f| (f.id.as_str(), f.error.as_str())).collect();
        assert_eq!(failed, [("vaultwarden", "restore_record_newer")]);
        assert_eq!(summary.restored.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["nextcloud"]);
        assert!(target.calls.borrow().iter().all(|c| !c.contains("vaultwarden") || c.starts_with("probe")), "{:?}", target.calls.borrow());
        assert_eq!(record_of_newer, Ok(crate::records::Loaded::Missing));
    }

    #[test]
    fn the_backups_secret_names_are_masked_during_the_turn() {
        let (paths, file) = setup("record-secrets", &[]);
        let mut rec = frozen_record("vaultwarden");
        rec.definition.definition_mut().secrets.push("ONLY_IN_THE_BACKUP".into());
        let mut a = app("vaultwarden", "vault-sec", false, &[]);
        a.record = Some(serde_json::to_value(&rec).unwrap());
        write_own_backup(&paths, &file, &[a]);
        let (host, target) = (FakeHost::default(), FakeTarget::default());
        restore(&paths, &host, &target, &request(&file, &["vaultwarden"], false, false)).unwrap();
        let _ = std::fs::remove_dir_all(&paths.home);
        let extras = target.redactor_extras.borrow();
        let with: Vec<_> = extras.iter().filter(|e| e.iter().any(|n| n == "ONLY_IN_THE_BACKUP")).collect();
        assert!(!with.is_empty(), "loaded before bring_up: {extras:?}");
        assert!(extras.last().is_some_and(|e| e.iter().any(|n| n == "ONLY_IN_THE_BACKUP")), "still set when a failure saves the logs: {extras:?}");
    }

    #[test]
    fn the_record_is_written_only_once_the_turn_is_recorded_as_committed() {
        let (paths, file) = setup("record-order", &[("vaultwarden", "vault-o", false), ("nextcloud", "git-o", false)]);
        write_backup(&file, &[app("vaultwarden", "vault-o", false, &[]), app("nextcloud", "git-o", false, &[])], None, &[]);
        std::fs::remove_file(paths.home.join("state.json")).ok();
        let st = State { done: true, apps: vec![InstalledApp { id: "vaultwarden".into(), name: "vault-o".into(), installed_unix: 7, claimed: true, stopped: false, last_update: None, skipped_revision: None }], ..State::default() };
        st.save(&paths);
        let target = FakeTarget { commit_view: Some((inflight_file(&paths), paths.records_dir().join("vaultwarden.json"))), ..Default::default() };
        let host = FakeHost::default();
        restore(&paths, &host, &target, &Request { replace: vec!["vaultwarden".into()], ..request(&file, &["vaultwarden", "nextcloud"], false, false) }).unwrap();
        let marker_after = inflight_file(&paths).exists();
        let (v, f) = (paths.records_dir().join("vaultwarden.json").is_file(), paths.records_dir().join("nextcloud.json").is_file());
        let _ = std::fs::remove_dir_all(&paths.home);
        let saw: Vec<String> = target.calls.borrow().iter().filter(|c| c.starts_with("commit-saw")).cloned().collect();
        assert_eq!(saw, ["commit-saw marker=Some(\"commit\") record=true"], "a replaced app: marked as committed before its record is written");
        assert!(!marker_after && v && f, "no marker is left; both records are written (the app without old data after its marker is cleared)");
    }

    #[test]
    fn a_record_that_is_not_valid_is_refused_as_damage_before_anything_is_touched() {
        for (tag, edit) in [
            ("bad-id", Box::new(|r: &mut crate::records::InstallRecord| r.definition.definition_mut().id = "../x".into()) as Box<dyn Fn(&mut crate::records::InstallRecord)>),
            ("unpinned", Box::new(|r| r.definition.definition_mut().compose = r.definition.compose().replace("@sha256:", "@sha000:"))),
            ("bad-port", Box::new(|r| r.definition.definition_mut().port = 80)),
        ] {
            let (paths, file) = setup(&format!("record-invalid-{tag}"), &[]);
            let mut rec = frozen_record("vaultwarden");
            edit(&mut rec);
            let mut a = app("vaultwarden", "vault-bad", false, &[]);
            a.record = Some(serde_json::to_value(&rec).unwrap());
            write_backup(&file, &[a], None, &[]);
            let (host, target) = (FakeHost::default(), FakeTarget::default());
            let r = restore(&paths, &host, &target, &request(&file, &["vaultwarden"], false, false));
            let calls = target.calls.borrow().clone();
            let records = paths.records_dir().exists() && std::fs::read_dir(paths.records_dir()).unwrap().count() > 0;
            let _ = std::fs::remove_dir_all(&paths.home);
            let err = r.unwrap_err();
            assert!(err.error.starts_with("backup_damaged"), "{tag}: {err:?}");
            assert!(calls.is_empty() && !records, "{tag}: {calls:?}");
        }
    }

    #[test]
    fn a_record_of_another_valid_app_or_of_a_lower_format_is_damage() {
        let own_record = |edit: &dyn Fn(&mut serde_json::Value)| {
            let mut am = app("vaultwarden", "vault-x", false, &[]);
            let mut v = serde_json::to_value(frozen_record("vaultwarden")).unwrap();
            edit(&mut v);
            am.record = Some(v);
            restore_definition(&am, true, fmt::FORMAT)
        };
        assert!(own_record(&|_| {}).is_ok(), "the unedited record is fine");
        let other = own_record(&|v| v["definition"]["id"] = "nextcloud".into()).unwrap_err();
        assert!(other.starts_with("backup_damaged") && other.contains("another app"), "{other}");
        let low = own_record(&|v| v["format"] = 0.into()).unwrap_err();
        assert_eq!(low, "backup_damaged: the record of vaultwarden has an unknown format");
    }

    /// A backup of an older Konak holds records of the layout before storage roles (format 1, 2), or
    /// no record in a file older than the storage roles: the app is refused with
    /// `restore_legacy_app`, own backup or not, whatever revision the record names. A file of this
    /// format without a record is restored from the catalog's entry.
    #[test]
    fn an_app_backed_up_before_the_storage_change_is_refused() {
        let text = include_str!("testdata/records/format1/jellyfin.json");
        for format in [1, 2] {
            for own in [true, false] {
                let mut v: serde_json::Value = serde_json::from_str(text).unwrap();
                v["format"] = format.into();
                v["revision"] = 999.into();
                let mut am = app("jellyfin", "films", false, &[]);
                am.record = Some(v);
                for file_format in [1, fmt::FORMAT] {
                    assert_eq!(restore_definition(&am, own, file_format), Err("restore_legacy_app".into()), "format {format} own {own} file {file_format}");
                }
            }
        }
        let bare = app("jellyfin", "films", false, &[]);
        assert_eq!(restore_definition(&bare, true, 1), Err("restore_legacy_app".into()));
        let newest = catalog::get("jellyfin").unwrap();
        assert_eq!(restore_definition(&bare, true, fmt::STORAGE_ROLES_FORMAT), Ok((newest.clone(), records::from_catalog(newest))));
    }

    /// The restore check refuses such an app before the file is read.
    #[test]
    fn a_restore_refuses_a_legacy_app_at_the_check() {
        let (paths, file) = setup("legacy-app", &[]);
        let mut am = app("jellyfin", "films", false, &[]);
        let mut v: serde_json::Value = serde_json::from_str(include_str!("testdata/records/format1/jellyfin.json")).unwrap();
        v["format"] = 2.into();
        am.record = Some(v);
        write_own_backup(&paths, &file, &[am]);
        let (host, target) = (FakeHost::default(), FakeTarget::default());
        let r = restore(&paths, &host, &target, &request(&file, &["jellyfin"], false, false));
        let _ = std::fs::remove_dir_all(&paths.home);
        let failed = r.unwrap_err();
        assert_eq!(failed.error, "restore_legacy_app", "{failed:?}");
        assert!(!target.calls.borrow().iter().any(|c| c.starts_with("folder") || c.starts_with("aside")), "{:?}", target.calls.borrow());
    }

    #[test]
    fn an_app_id_that_is_not_a_label_is_damage_even_without_a_record() {
        let bad = app("../x", "x", false, &[]);
        let err = restore_definition(&bad, true, fmt::FORMAT).unwrap_err();
        assert!(err.starts_with("backup_damaged"), "{err}");
    }

    #[test]
    fn crash_after_commit_mark_writes_record_at_recover() {
        for had_old in [true, false] {
            let (paths, _) = setup(&format!("crash-record-{had_old}"), &[("vaultwarden", "vault-cr", false)]);
            let rec = frozen_record("vaultwarden");
            let old = had_old.then(|| InstalledApp { id: "vaultwarden".into(), name: "vault-old".into(), installed_unix: 3, claimed: true, stopped: false, last_update: None, skipped_revision: None });
            mark(&paths, &Inflight { lists: None, app: "vaultwarden".into(), had_old, old, phase: "commit".into(), record: Some(serde_json::to_value(&rec).unwrap()) }).unwrap();
            let target = FakeTarget::default();
            let recovered = recover(&paths, &target);
            let loaded = crate::records::load(&paths, "vaultwarden");
            let marker_left = inflight_file(&paths).exists();
            let calls = target.calls.borrow().clone();
            let _ = std::fs::remove_dir_all(&paths.home);
            assert_eq!(recovered.as_deref(), Some("vaultwarden"));
            assert!(matches!(loaded, Ok(crate::records::Loaded::Known(r)) if r.definition.compose() == rec.definition.compose()), "had_old={had_old}");
            assert!(!marker_left, "had_old={had_old}");
            assert_eq!(calls, if had_old { vec!["commit vaultwarden".to_string()] } else { vec![] }, "had_old={had_old}");
        }
    }

    #[test]
    fn a_restore_marks_the_commit_with_the_record_and_keeps_the_mark_for_a_new_app_until_it_is_saved() {
        let (paths, file) = setup("record-in-mark", &[]);
        write_backup(&file, &[app("vaultwarden", "vault-m", false, &[])], None, &[]);
        let target = FakeTarget { commit_view: Some((inflight_file(&paths), paths.records_dir().join("vaultwarden.json"))), ..Default::default() };
        let summary = restore(&paths, &FakeHost::default(), &target, &request(&file, &["vaultwarden"], false, false)).unwrap();
        let marker_after = inflight_file(&paths).exists();
        let saved = paths.records_dir().join("vaultwarden.json").is_file();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(summary.restored.len(), 1);
        assert!(saved && !marker_after);
    }

    /// A turn whose commit mark cannot be written does not commit: a crash after it would find the
    /// mark of the `restore` phase and roll back an app whose set-aside copy is already deleted. The
    /// turn fails and is rolled back now instead, its old data put back.
    #[test]
    fn a_turn_whose_commit_mark_cannot_be_written_fails_and_rolls_back() {
        for installed in [true, false] {
            let here: &[(&str, &str, bool)] = if installed { &[("vaultwarden", "vault-cm", true)] } else { &[] };
            let (paths, file) = setup(&format!("commit-mark-fails-{installed}"), here);
            write_backup(&file, &[app("vaultwarden", "vault-cm", false, &[])], None, &[]);
            let target = FakeTarget { block_mark: Some(inflight_file(&paths)), ..Default::default() };
            let summary = restore(&paths, &FakeHost::default(), &target, &request(&file, &["vaultwarden"], installed, false)).unwrap();
            let calls = target.calls.borrow().clone();
            let record_saved = paths.records_dir().join("vaultwarden.json").is_file();
            let state: Vec<(String, bool)> = State::load(&paths).apps.iter().map(|a| (a.id.clone(), a.stopped)).collect();
            let _ = std::fs::remove_dir_all(&paths.home);
            assert!(summary.restored.is_empty(), "{summary:?}");
            assert_eq!(summary.failed.iter().map(|f| f.id.as_str()).collect::<Vec<_>>(), ["vaultwarden"], "{summary:?}");
            assert!(!calls.contains(&"commit vaultwarden".to_string()), "{calls:?}");
            assert!(calls.contains(&format!("rollback vaultwarden {installed}")), "{calls:?}");
            assert!(!record_saved, "no record of a turn that did not commit");
            // The entry from before the turn: the installed app as it was (stopped), or none.
            assert_eq!(state, if installed { vec![("vaultwarden".to_string(), true)] } else { vec![] }, "installed={installed}");
        }
    }

    /// Audit X1: the commit mark and the put-back of the old `state.json` entry both fail (a full
    /// drive). The rollback puts the old data back, so the restore-phase mark must stay: the next
    /// start puts the entry back, instead of leaving `state.json` out of step with the data.
    #[test]
    fn a_failed_commit_mark_whose_entry_is_not_put_back_keeps_the_mark_for_the_next_start() {
        for installed in [true, false] {
            let here: &[(&str, &str, bool)] = if installed { &[("vaultwarden", "vault-pb", true)] } else { &[] };
            let (paths, file) = setup(&format!("put-back-fails-{installed}"), here);
            // A later app would replace the mark with its own: it does not begin.
            write_backup(&file, &[app("vaultwarden", "vault-pb", false, &[]), app("nextcloud", "cloud-pb", false, &[])], None, &[]);
            let target = FakeTarget::default();
            COMMIT_MARK_FAULT.set(true);
            let summary = restore(&paths, &FakeHost::default(), &target, &request(&file, &["vaultwarden", "nextcloud"], installed, false)).unwrap();
            COMMIT_MARK_FAULT.set(false);
            let kept = std::fs::read(inflight_file(&paths)).ok().and_then(|b| serde_json::from_slice::<Inflight>(&b).ok());
            let mut p = std::fs::metadata(paths.state_file()).unwrap().permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            p.set_readonly(false);
            std::fs::set_permissions(paths.state_file(), p).unwrap();
            let recovered = recover(&paths, &target);
            let state: Vec<(String, bool)> = State::load(&paths).apps.iter().map(|a| (a.id.clone(), a.stopped)).collect();
            let _ = std::fs::remove_dir_all(&paths.home);
            assert_eq!(summary.failed.iter().map(|f| f.id.as_str()).collect::<Vec<_>>(), ["vaultwarden", "nextcloud"], "{summary:?}");
            assert_eq!(summary.failed[1].error, "restore_rollback_pending", "{summary:?}");
            assert_eq!(kept.map(|m| (m.app, m.phase)), Some(("vaultwarden".to_string(), "restore".to_string())), "installed={installed}");
            assert_eq!(recovered.as_deref(), Some("vaultwarden"));
            assert_eq!(state, if installed { vec![("vaultwarden".to_string(), true)] } else { vec![] }, "installed={installed}");
        }
    }

    /// A host whose user cancels the run at the first progress event `at` accepts.
    fn cancelling_host(at: impl Fn(&Progress) -> bool + 'static) -> FakeHost {
        let cancel = std::rc::Rc::new(Cell::new(false));
        let flag = cancel.clone();
        let on_progress: OnProgress = Box::new(move |p| if at(p) { flag.set(true) });
        FakeHost { cancel, on_progress: Some(on_progress), ..Default::default() }
    }

    fn failures(s: &Summary) -> Vec<(&str, &str)> {
        s.failed.iter().map(|f| (f.id.as_str(), f.error.as_str())).collect()
    }

    /// Cancel while the file is checked: the run ends before it changes anything.
    #[test]
    fn a_cancel_while_the_file_is_checked_changes_nothing() {
        let (paths, file) = setup("cancel-verify", &[("vaultwarden", "vault-cv", false)]);
        write_backup(&file, &[app("vaultwarden", "vault-cv", false, &[])], None, &[]);
        let host = cancelling_host(|p| p.step == VERIFY);
        let target = FakeTarget::default();
        let r = restore(&paths, &host, &target, &request(&file, &["vaultwarden"], true, false));
        let calls = target.calls.borrow().clone();
        let left = inflight_file(&paths).exists();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r, Err(Failed { step: VERIFY, error: "restore_cancelled".into() }));
        assert!(!calls.iter().any(|c| c.starts_with("aside") || c.starts_with("folder") || c.starts_with("up")), "{calls:?}");
        assert!(!left);
        let last = host.events.borrow().last().cloned().unwrap();
        assert_eq!((last.state, last.error.as_deref()), ("cancelled", Some("restore_cancelled")));
        assert_eq!(failures(last.summary.as_ref().unwrap()), [("vaultwarden", "restore_cancelled")]);
    }

    /// Cancel in the second of three apps: the first stays restored, the second goes back to its
    /// earlier data and runs again, the third is never touched.
    #[test]
    fn a_cancel_keeps_the_restored_apps_puts_the_current_one_back_and_starts_no_other() {
        let here = [("vaultwarden", "vault-c3", false), ("nextcloud", "cloud-c3", false), ("jellyfin", "films-c3", false)];
        let (paths, file) = setup("cancel-second", &here);
        write_backup(&file, &[app("vaultwarden", "vault-c3", true, &[]), app("nextcloud", "cloud-c3", true, &[]), app("jellyfin", "films-c3", true, &[])], None, &[]);
        let host = cancelling_host(|p| p.step == APP && p.app.as_deref() == Some("nextcloud"));
        let target = FakeTarget::default();
        let r = restore(&paths, &host, &target, &request(&file, &["vaultwarden", "nextcloud", "jellyfin"], true, false));
        let calls = target.calls.borrow().clone();
        let left = inflight_file(&paths).exists();
        let stopped: Vec<(String, bool)> = State::load(&paths).apps.iter().map(|a| (a.id.clone(), a.stopped)).collect();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.unwrap_err().error, "restore_cancelled");
        let last = host.events.borrow().last().cloned().unwrap();
        let s = last.summary.unwrap();
        assert_eq!(last.state, "cancelled");
        assert_eq!(s.restored.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["vaultwarden"]);
        assert_eq!(failures(&s), [("nextcloud", "restore_cancelled"), ("jellyfin", "restore_cancelled")]);
        assert!(calls.contains(&"commit vaultwarden".to_string()) && !calls.contains(&"commit nextcloud".to_string()), "{calls:?}");
        assert!(calls.contains(&"rollback nextcloud true".to_string()) && calls.contains(&"start_old nextcloud".to_string()), "{calls:?}");
        assert!(!calls.iter().any(|c| c.contains("jellyfin") && !c.starts_with("probe")), "{calls:?}");
        assert_eq!(stopped, [("vaultwarden".to_string(), true), ("nextcloud".to_string(), false), ("jellyfin".to_string(), false)]);
        assert!(!left);
        // An app a cancel put back whole did not fail.
        assert_eq!(*host.released.borrow(), [("vaultwarden".to_string(), true), ("nextcloud".to_string(), true)]);
    }

    /// The earlier data is back but the app did not start again: never told as "as it was before".
    #[test]
    fn an_old_app_that_does_not_start_again_is_told() {
        for cancel in [false, true] {
            let (paths, file) = setup(&format!("old-down-{cancel}"), &[("vaultwarden", "vault-od", false)]);
            write_backup(&file, &[app("vaultwarden", "vault-od", false, &[])], None, &[]);
            let host = FakeHost::default();
            let mut target = FakeTarget { fail_start_old: true, ..Default::default() };
            if cancel {
                target.cancel_at = Some(("up vaultwarden", host.cancel.clone()));
            } else {
                target.fail_up = vec!["vaultwarden".into()];
            }
            let _ = restore(&paths, &host, &target, &request(&file, &["vaultwarden"], true, false));
            let _ = std::fs::remove_dir_all(&paths.home);
            let s = host.events.borrow().last().unwrap().summary.clone().unwrap();
            assert_eq!(failures(&s), [("vaultwarden", "restore_old_not_started")], "cancel={cancel}");
            assert!(s.failed[0].detail.as_deref().unwrap().contains("compose failed"), "{s:?}");
            assert_eq!(*host.released.borrow(), [("vaultwarden".to_string(), false)]);
        }
    }

    /// A cancel while the app starts ends before its `after_state_rewind`, which may run for hours.
    #[test]
    fn a_cancel_while_the_app_starts_skips_its_hook() {
        let (paths, file) = setup("cancel-hook", &[("nextcloud", "cloud-ch", false)]);
        write_backup(&file, &[app("nextcloud", "cloud-ch", false, &[])], None, &[]);
        let host = FakeHost::default();
        let target = FakeTarget { cancel_at: Some(("up nextcloud", host.cancel.clone())), ..Default::default() };
        let r = restore(&paths, &host, &target, &request(&file, &["nextcloud"], true, false));
        let calls = target.calls.borrow().clone();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.unwrap_err().error, "restore_cancelled");
        assert!(calls.iter().any(|c| c.starts_with("up nextcloud")) && !calls.iter().any(|c| c.starts_with("rewind ")), "{calls:?}");
    }

    /// `stop_when` stops a step that waits once the cancel comes, and leaves any other alone.
    #[test]
    fn a_cancel_stops_a_waiting_step() {
        let (tx, rx) = std::sync::mpsc::channel();
        let tx = std::sync::Mutex::new(tx);
        let waited = stop_when(|| true, || { let _ = tx.lock().unwrap().send(()); }, || rx.recv_timeout(Duration::from_secs(20)).is_ok());
        let stops = std::sync::atomic::AtomicU32::new(0);
        let count = || { stops.fetch_add(1, std::sync::atomic::Ordering::SeqCst); };
        stop_when(|| false, count, || std::thread::sleep(Duration::from_millis(600)));
        assert!(waited);
        assert_eq!(stops.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// Cancel while the restored app starts: it is rolled back, never committed, and its
    /// `state.json` entry stays the old one.
    #[test]
    fn a_cancel_while_the_app_starts_rolls_it_back() {
        let (paths, file) = setup("cancel-up", &[("vaultwarden", "vault-cu", false)]);
        write_backup(&file, &[app("vaultwarden", "vault-cu", true, &[])], None, &[]);
        let host = FakeHost::default();
        let target = FakeTarget { cancel_at: Some(("up vaultwarden", host.cancel.clone())), ..Default::default() };
        let r = restore(&paths, &host, &target, &request(&file, &["vaultwarden"], true, false));
        let calls = target.calls.borrow().clone();
        let stopped = State::load(&paths).apps[0].stopped;
        let record = paths.records_dir().join("vaultwarden.json").is_file();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.unwrap_err().error, "restore_cancelled");
        assert!(calls.contains(&"rollback vaultwarden true".to_string()) && !calls.contains(&"commit vaultwarden".to_string()), "{calls:?}");
        assert!(!stopped && !record);
    }

    /// Cancel once the last app is committed: everything chosen is restored, so the run is done.
    #[test]
    fn a_cancel_after_the_last_app_is_committed_ends_as_done() {
        let (paths, file) = setup("cancel-late", &[("vaultwarden", "vault-cl", false)]);
        write_backup(&file, &[app("vaultwarden", "vault-cl", true, &[])], None, &[]);
        let host = FakeHost::default();
        let target = FakeTarget { cancel_at: Some(("commit vaultwarden", host.cancel.clone())), ..Default::default() };
        let r = restore(&paths, &host, &target, &request(&file, &["vaultwarden"], true, false));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.unwrap().restored.len(), 1);
        assert_eq!(host.events.borrow().last().unwrap().state, "done");
    }

    /// Cancel among the user files: those already written stay whole, no other is begun and no
    /// temporary file is left.
    #[test]
    fn a_cancel_among_the_photos_keeps_the_written_ones() {
        let (paths, file) = setup("cancel-photos", &[]);
        write_backup(&file, &[], None, &[("a.jpg", b"first"), ("b.jpg", b"second"), ("c.jpg", b"third")]);
        let host = cancelling_host(|p| p.step == library_step("photos"));
        let req = Request { apps: vec![], ..request(&file, &[], false, true) };
        let r = restore(&paths, &host, &FakeTarget::default(), &req);
        let mut names: Vec<String> = std::fs::read_dir(&paths.photos).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        let first = std::fs::read(paths.photos.join("a.jpg"));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.unwrap_err().error, "restore_cancelled");
        assert_eq!(names, ["a.jpg"]);
        assert_eq!(first.unwrap(), b"first");
        assert_eq!(host.events.borrow().last().unwrap().summary.as_ref().unwrap().libraries["photos"].written, 1);
        assert!(host.events.borrow().last().unwrap().summary.as_ref().unwrap().libraries["photos"].unfinished);
    }

    /// A cancel that comes as the last file is finished stopped nothing; one before the first file
    /// says that nothing of the folder is back.
    #[test]
    fn a_cancel_tells_whether_all_of_the_photos_are_back() {
        for (tag, at_step, unfinished) in [("last", library_step("photos"), false), ("before", VERIFY, true)] {
            let (paths, file) = setup(&format!("cancel-photos-{tag}"), &[]);
            write_backup(&file, &[], None, &[("a.jpg", b"only")]);
            let host = cancelling_host(move |p| p.step == at_step);
            let req = Request { apps: vec![], ..request(&file, &[], false, true) };
            let r = restore(&paths, &host, &FakeTarget::default(), &req);
            let _ = std::fs::remove_dir_all(&paths.home);
            let last = host.events.borrow().last().cloned().unwrap();
            assert_eq!((r.is_err(), last.state), (unfinished, if unfinished { "cancelled" } else { "done" }), "{tag}");
            assert_eq!(last.summary.unwrap().libraries["photos"].unfinished, unfinished, "{tag}");
        }
    }

    /// An app whose earlier data could not be put back is never told as put back, whether it failed
    /// or the run was cancelled.
    #[test]
    fn a_failed_rollback_is_told_as_one() {
        for cancel in [false, true] {
            let (paths, file) = setup(&format!("rollback-told-{cancel}"), &[("vaultwarden", "vault-rt", false)]);
            write_backup(&file, &[app("vaultwarden", "vault-rt", false, &[])], None, &[]);
            let host = FakeHost::default();
            let mut target = FakeTarget { fail_rollback: true, ..Default::default() };
            if cancel {
                target.cancel_at = Some(("up vaultwarden", host.cancel.clone()));
            } else {
                target.fail_up = vec!["vaultwarden".into()];
            }
            let _ = restore(&paths, &host, &target, &request(&file, &["vaultwarden"], true, false));
            let _ = std::fs::remove_dir_all(&paths.home);
            let s = host.events.borrow().last().unwrap().summary.clone().unwrap();
            assert_eq!(failures(&s), [("vaultwarden", "restore_put_back_failed")], "cancel={cancel}");
            assert!(s.failed[0].detail.as_deref().unwrap().contains("rolling back failed"), "{s:?}");
        }
    }

    /// Audit X3: putting back an app's `state.json` entry also puts back whether it was waiting for
    /// a re-render or a rewind; `complete` takes it off (or adds it to) those lists.
    #[test]
    fn a_rollback_puts_back_the_apps_rerender_and_rewind_entries() {
        let lists = |p: &Paths| {
            let s = State::load(p);
            (s.rerender.contains(&"vaultwarden".to_string()), s.rewind.contains(&"vaultwarden".to_string()))
        };
        // In a run: the commit mark fails after `complete` took the app off the re-render list.
        let (paths, file) = setup("lists-run", &[("vaultwarden", "vault-ls", true)]);
        apps::update_state(&paths, |s| s.rerender.push("vaultwarden".into())).unwrap();
        write_backup(&file, &[app("vaultwarden", "vault-ls", false, &[])], None, &[]);
        let target = FakeTarget { block_mark: Some(inflight_file(&paths)), ..Default::default() };
        let summary = restore(&paths, &FakeHost::default(), &target, &request(&file, &["vaultwarden"], true, false)).unwrap();
        let in_run = lists(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        // At start: the turn's mark says the app was waiting for a re-render, not a rewind.
        let (paths, _) = setup("lists-start", &[("vaultwarden", "vault-ls", true)]);
        apps::update_state(&paths, |s| s.rewind.push("vaultwarden".into())).unwrap();
        let old = State::load(&paths).apps[0].clone();
        mark(&paths, &Inflight { app: "vaultwarden".into(), had_old: true, old: Some(old), phase: "restore".into(), record: None, lists: Some(Lists { rerender: true, rewind: false }) }).unwrap();
        recover(&paths, &FakeTarget::default());
        let at_start = lists(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(summary.failed.len(), 1, "{summary:?}");
        assert_eq!(in_run, (true, false));
        assert_eq!(at_start, (true, false));
    }

    #[test]
    fn failed_record_save_is_a_summary_note() {
        let (paths, file) = setup("record-note", &[]);
        write_backup(&file, &[app("vaultwarden", "vault-rn", false, &[])], None, &[]);
        let target = FakeTarget { block_record: Some(paths.records_dir().join("vaultwarden.json")), ..Default::default() };
        let summary = restore(&paths, &FakeHost::default(), &target, &request(&file, &["vaultwarden"], false, false)).unwrap();
        let marker_after = inflight_file(&paths).exists();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(summary.restored.len(), 1, "{summary:?}");
        assert!(summary.notes.contains(&"restore_record_not_saved"), "{:?}", summary.notes);
        assert!(!marker_after);
    }

    /// A restored app whose record could not be saved runs on its port with no record holding it:
    /// the port stays reserved for the life of the process, so no install or restore is given it
    /// meanwhile. The next start backfills the record from the app's `.env`.
    #[test]
    fn failed_record_save_keeps_the_port_reserved() {
        let (paths, file) = setup("record-port-kept", &[]);
        write_backup(&file, &[app("vaultwarden", "vault-pk", false, &[])], None, &[]);
        let target = FakeTarget { block_record: Some(paths.records_dir().join("vaultwarden.json")), ..Default::default() };
        let summary = restore(&paths, &FakeHost::default(), &target, &request(&file, &["vaultwarden"], false, false)).unwrap();
        let up: Vec<u16> = target.up_ports.borrow().iter().map(|(_, p)| *p).collect();
        let held = {
            let mut reserved = apps::PORT_RESERVED.lock().unwrap_or_else(|e| e.into_inner());
            let held = up.first().and_then(|p| reserved.iter().position(|q| q == p));
            // The test's own reservation goes, so other tests are not short of a port.
            if let Some(i) = held {
                reserved.remove(i);
            }
            held.is_some()
        };
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(summary.notes.contains(&"restore_record_not_saved"), "{:?}", summary.notes);
        assert_eq!(up.len(), 1, "{up:?}");
        assert!(held, "port {up:?} is still reserved");
    }

    #[test]
    fn failed_record_save_for_a_replaced_app_still_commits_and_notes_it() {
        let (paths, file) = setup("record-note-old", &[("vaultwarden", "vault-ro", false)]);
        write_backup(&file, &[app("vaultwarden", "vault-ro", false, &[])], None, &[]);
        let target = FakeTarget { block_record: Some(paths.records_dir().join("vaultwarden.json")), ..Default::default() };
        let summary = restore(&paths, &FakeHost::default(), &target, &request(&file, &["vaultwarden"], true, false)).unwrap();
        let marker_after = inflight_file(&paths).exists();
        let calls = target.calls.borrow().clone();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(summary.restored.len(), 1, "{summary:?}");
        assert!(calls.contains(&"commit vaultwarden".to_string()), "{calls:?}");
        assert!(summary.notes.contains(&"restore_record_not_saved"), "{:?}", summary.notes);
        assert!(!marker_after);
    }

    #[test]
    fn a_save_failure_does_not_fail_a_committed_restore() {
        let (paths, file) = setup("record-save-fails", &[]);
        write_backup(&file, &[app("vaultwarden", "vault-sf", false, &[])], None, &[]);
        // A directory appears where the record file goes while the app comes up: the save fails after it is up.
        let target = FakeTarget { block_record: Some(paths.records_dir().join("vaultwarden.json")), ..Default::default() };
        let host = FakeHost::default();
        let summary = restore(&paths, &host, &target, &request(&file, &["vaultwarden"], false, false)).unwrap();
        let state = State::load(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!((summary.restored.len(), summary.failed.len()), (1, 0), "{summary:?}");
        assert_eq!(state.apps.len(), 1);
    }

    #[test]
    fn nothing_changes_before_the_whole_file_is_verified() {
        let (paths, file) = setup("verify", &[]);
        write_backup(&file, &[app("vaultwarden", "vault-v", false, &[])], None, &[("a.jpg", &noise(200_000))]);
        // A byte changed near the end: the apps come first in the file, so a restore that did not
        // verify first would already have unpacked them.
        let mut raw = std::fs::read(&file).unwrap();
        let n = raw.len();
        raw[n - 40] ^= 1;
        std::fs::write(&file, &raw).unwrap();
        let (host, target) = (FakeHost::default(), FakeTarget::default());
        let r = restore(&paths, &host, &target, &request(&file, &["vaultwarden"], true, true));
        let wrong = restore(&paths, &host, &target, &Request { password: "not the password".into(), ..request(&file, &["vaultwarden"], true, true) });
        let state = State::load(&paths);
        let photos_exist = paths.photos.exists();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.unwrap_err(), fail(VERIFY, "backup_damaged"));
        assert_eq!(wrong.unwrap_err(), fail(CHECK, "backup_wrong_password"));
        assert!(target.calls.borrow().is_empty(), "{:?}", target.calls.borrow());
        assert!(state.apps.is_empty() && !photos_exist && host.released.borrow().is_empty());
        let events = host.events.borrow();
        let damaged = events.iter().find(|e| e.state == "failed").unwrap();
        assert_eq!((damaged.step, damaged.error.as_deref()), (VERIFY, Some("backup_damaged")));
        assert!(damaged.detail.as_deref().is_some_and(|d| !d.is_empty()), "the technical text apart: {damaged:?}");
        let last = events.last().cloned().unwrap();
        assert_eq!((last.state, last.step, last.error.as_deref()), ("failed", CHECK, Some("backup_wrong_password")));
    }

    /// A PC with no LAN address (offline, cable out) still restores: no other device can answer for a
    /// name there, so the name is free; the sites by IP follow when an address appears.
    #[test]
    fn a_restore_on_a_pc_without_a_lan_address_keeps_the_name() {
        let (paths, file) = setup("no-lan", &[]);
        write_backup(&file, &[app("vaultwarden", "vault-n", false, &[])], None, &[]);
        let host = FakeHost::default();
        let target = FakeTarget { no_lan: true, ..Default::default() };
        let summary = restore(&paths, &host, &target, &request(&file, &["vaultwarden"], false, false));
        let _ = std::fs::remove_dir_all(&paths.home);
        let summary = summary.unwrap();
        assert_eq!(summary.restored, [Restored { id: "vaultwarden".into(), name: "vault-n".into(), renamed_from: None }]);
        assert!(summary.failed.is_empty(), "{:?}", summary.failed);
    }

    #[test]
    fn new_apps_are_restored_and_renamed_when_their_name_is_taken() {
        // Jellyfin is installed as "vault-n" here; "cloud-n" answers on the LAN.
        let (paths, file) = setup("rename", &[("jellyfin", "vault-n", false)]);
        let apps = [app("vaultwarden", "vault-n", false, &[]), app("nextcloud", "cloud-n", true, &[])];
        write_backup(&file, &apps, None, &[]);
        let host = FakeHost::default();
        let target = FakeTarget { lan_taken: vec!["cloud-n".into()], ..Default::default() };
        let summary = restore(&paths, &host, &target, &request(&file, &["vaultwarden", "nextcloud"], false, false)).unwrap();
        let state = State::load(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(
            summary.restored,
            [
                Restored { id: "vaultwarden".into(), name: "vault-n-2".into(), renamed_from: Some("vault-n".into()) },
                Restored { id: "nextcloud".into(), name: "cloud-n-2".into(), renamed_from: Some("cloud-n".into()) }
            ]
        );
        assert!(summary.failed.is_empty());
        // Nextcloud's state came back without its content (files): its rescan waits for its start.
        assert_eq!(summary.notes, ["restore_settings_kept", "restore_after_state_rewind_pending"]);
        assert_eq!(
            *target.calls.borrow(),
            [
                // The check before the long read.
                "probe vaultwarden",
                "probe nextcloud",
                "probe vaultwarden",
                "lan vault-n-2",
                "folder vaultwarden",
                "up vaultwarden vault-n-2 claimed=true up=true",
                "probe nextcloud",
                "lan cloud-n",
                "lan cloud-n-2",
                "folder nextcloud",
                // Stopped in the backup: rendered, not started.
                "up nextcloud cloud-n-2 claimed=true up=false",
            ]
        );
        let data = target.data.borrow();
        assert_eq!(data["vaultwarden/folder"], stream("vaultwarden", 3000));
        assert_eq!(data["nextcloud/folder"], stream("nextcloud", 3000));
        let names: Vec<(&str, &str, bool)> = state.apps.iter().map(|a| (a.id.as_str(), a.name.as_str(), a.stopped)).collect();
        assert_eq!(names, [("jellyfin", "vault-n", false), ("vaultwarden", "vault-n-2", false), ("nextcloud", "cloud-n-2", true)]);
        let last = host.events.borrow().last().cloned().unwrap();
        assert_eq!((last.state, last.summary.is_some()), ("done", true));
        assert_eq!(last.done_bytes, last.total_bytes);
        assert_eq!(*host.released.borrow(), [("vaultwarden".to_string(), true), ("nextcloud".to_string(), true)]);
    }

    #[test]
    fn a_choice_that_cannot_be_served_is_refused_before_the_long_read() {
        let (paths, file) = setup("noreplace", &[("vaultwarden", "vault-r", false)]);
        let apps = [app("vaultwarden", "vault-r", false, &[]), app("nextcloud", "git-r", false, &[]), app("jellyfin", "films-r", false, &[])];
        write_backup(&file, &apps, None, &[("big.raw", &noise(200_000))]);
        // Damaged near the end: a refusal that read the file through would say backup_damaged.
        let mut raw = std::fs::read(&file).unwrap();
        let n = raw.len();
        raw[n - 40] ^= 1;
        std::fs::write(&file, &raw).unwrap();
        let host = FakeHost::default();
        // Jellyfin is not in state.json, but its folder was kept by an earlier remove: existing data too.
        let target = FakeTarget { probes: HashMap::from([("jellyfin".to_string(), Probe { folder: true, ..Default::default() })]), ..Default::default() };
        let refused = restore(&paths, &host, &target, &request(&file, &["vaultwarden", "nextcloud", "jellyfin", "immich"], false, false));
        // Media chosen, but the backup has none: nothing left to restore.
        let nothing = restore(&paths, &FakeHost::default(), &FakeTarget::default(), &Request { libraries: vec!["media".into()], ..request(&file, &[], false, false) });
        // Replace agreed for Vaultwarden only: Jellyfin's kept data is still refused.
        let host2 = FakeHost::default();
        let target2 = FakeTarget { probes: target.probes.clone(), ..Default::default() };
        let one = restore(&paths, &host2, &target2, &Request { replace: vec!["vaultwarden".into()], ..request(&file, &["vaultwarden", "jellyfin"], false, false) });
        let state = State::load(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(refused.unwrap_err(), fail(CHECK, "restore_app_exists"));
        assert_eq!(nothing.unwrap_err(), fail(CHECK, "restore_nothing_chosen"));
        let last = host.events.borrow().last().cloned().unwrap();
        let summary = last.summary.unwrap();
        let failed: Vec<(&str, &str)> = summary.failed.iter().map(|f| (f.id.as_str(), f.error.as_str())).collect();
        assert_eq!(failed, [("vaultwarden", "restore_app_exists"), ("jellyfin", "restore_app_data_left"), ("immich", "restore_app_not_in_backup")]);
        assert!(summary.restored.is_empty());
        assert_eq!(*target.calls.borrow(), ["probe nextcloud", "probe jellyfin"], "only looked at");
        assert_eq!(state.apps.len(), 1);
        assert_eq!((last.state, last.step, last.error.as_deref()), ("failed", CHECK, Some("restore_app_exists")));
        assert!(!host.events.borrow().iter().any(|e| e.step == VERIFY), "no verify step");
        assert_eq!(one.unwrap_err(), fail(CHECK, "restore_app_data_left"));
        let failed2: Vec<String> = host2.events.borrow().last().cloned().unwrap().summary.unwrap().failed.iter().map(|f| format!("{} {}", f.id, f.error)).collect();
        assert_eq!(failed2, ["jellyfin restore_app_data_left"], "consent for one app covers only that app");
    }

    /// A restore over an installed app ends its Undo: Undo would rewind the restored data to before
    /// the old update. Its `last_update` is cleared and its update snapshots deleted (its backup
    /// snapshots are not this rule's); a restore of an app new to this PC touches no snapshot.
    #[test]
    fn a_replace_restore_ends_the_apps_undo() {
        let (paths, file) = setup("undo-ends", &[("vaultwarden", "vault-u", false)]);
        let mut st = State::load(&paths);
        st.apps[0].last_update = Some(crate::installer::LastUpdate { from: Some(1), to: 2, unix: 5, snapshot: "update-5".into(), old_record: serde_json::json!({"id": "vaultwarden"}) });
        st.save(&paths);
        assert!(State::load(&paths).apps[0].last_update.is_some());
        write_backup(&file, &[app("vaultwarden", "vault-u", false, &[]), app("nextcloud", "cloud-u", false, &["db", "nextcloud"])], None, &[]);
        let snapshots = HashMap::from([("vaultwarden".to_string(), vec!["backup-9".to_string(), "update-5".to_string()]), ("nextcloud".to_string(), vec!["update-3".to_string()])]);
        let target = FakeTarget { snapshots, ..Default::default() };
        let replaced = restore(&paths, &FakeHost::default(), &target, &Request { replace: vec!["vaultwarden".into()], ..request(&file, &["vaultwarden"], false, false) }).unwrap();
        let after = State::load(&paths);
        let replace_calls = target.snapshot_calls.take();
        let fresh = restore(&paths, &FakeHost::default(), &target, &request(&file, &["nextcloud"], false, false)).unwrap();
        let fresh_calls = target.snapshot_calls.take();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(replaced.failed.is_empty() && fresh.failed.is_empty(), "{replaced:?} {fresh:?}");
        assert_eq!(after.apps[0].last_update, None);
        assert_eq!(replace_calls, ["snapshots vaultwarden", "snapshot-delete vaultwarden update-5"]);
        assert!(fresh_calls.is_empty(), "{fresh_calls:?}");
    }

    /// Ending the replaced app's Undo is upkeep: a snapshot listing or delete that fails is logged,
    /// and the restore still commits (the app restored, its `last_update` cleared, no marker left).
    #[test]
    fn a_failed_snapshot_cleanup_is_logged_and_the_restore_still_commits() {
        for (tag, list_fails) in [("list", true), ("delete", false)] {
            let (paths, file) = setup(&format!("undo-ends-fail-{tag}"), &[("vaultwarden", "vault-f", false)]);
            let mut st = State::load(&paths);
            st.apps[0].last_update = Some(crate::installer::LastUpdate { from: Some(1), to: 2, unix: 5, snapshot: "update-5".into(), old_record: serde_json::json!({"id": "vaultwarden"}) });
            st.save(&paths);
            write_backup(&file, &[app("vaultwarden", "vault-f", false, &[])], None, &[]);
            let snapshots = HashMap::from([("vaultwarden".to_string(), vec!["update-5".to_string()])]);
            let target = FakeTarget { snapshots, fail_snapshots: list_fails, fail_snapshot_delete: !list_fails, ..Default::default() };
            let summary = restore(&paths, &FakeHost::default(), &target, &Request { replace: vec!["vaultwarden".into()], ..request(&file, &["vaultwarden"], false, false) }).unwrap();
            let after = State::load(&paths);
            let marker = inflight_file(&paths).exists();
            let logged = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
            let _ = std::fs::remove_dir_all(&paths.home);
            assert!(summary.failed.is_empty(), "{tag}: {summary:?}");
            assert_eq!(after.apps[0].last_update, None, "{tag}");
            assert!(!marker, "{tag}: committed, no marker left");
            let line = if list_fails { "restore vaultwarden: its update snapshots were not listed: the state store is not mounted" } else { "restore vaultwarden: update snapshot update-5 was not deleted: snapshot delete failed" };
            assert!(logged.contains(line), "{tag}: {logged}");
        }
    }

    #[test]
    fn a_replaced_app_is_moved_aside_and_put_back_when_the_restore_fails() {
        let (paths, file) = setup("aside", &[("vaultwarden", "vault-a", false), ("nextcloud", "cloud-a", false)]);
        let apps = [app("vaultwarden", "vault-a", false, &[]), app("nextcloud", "files-a", false, &[])];
        write_backup(&file, &apps, None, &[]);
        let host = FakeHost::default();
        let target = FakeTarget { fail_up: vec!["vaultwarden".into()], ..Default::default() };
        let summary = restore(&paths, &host, &target, &request(&file, &["vaultwarden", "nextcloud"], true, false)).unwrap();
        let state = State::load(&paths);
        let log_file = summary.failed[0].log.clone().unwrap();
        let saved = std::fs::read_to_string(&log_file).unwrap();
        let _ = std::fs::remove_dir_all(&paths.home);
        let f = &summary.failed[0];
        assert_eq!((f.id.as_str(), f.error.as_str()), ("vaultwarden", "restore_app_unhealthy"));
        assert!(f.detail.as_deref().is_some_and(|d| d.contains("did not answer") && !d.starts_with("restore_")), "{f:?}");
        let name = Path::new(&log_file).file_name().unwrap().to_string_lossy().to_string();
        assert!(Path::new(&log_file).starts_with(paths.log_dir()) && name.starts_with("restore-vaultwarden-") && name.ends_with(".log"), "{log_file}");
        assert!(saved.contains("Failed to read /data/.immich") && saved.contains("password=[redacted]") && !saved.contains("hunter22"), "{saved}");
        let rewind = format!("rewind nextcloud {}", catalog::get("nextcloud").unwrap().hook(Moment::AfterRewind).unwrap());
        assert_eq!(
            *target.calls.borrow(),
            [
                // Its own name is not asked on the LAN (Konak announces it itself).
                "probe vaultwarden",
                "aside vaultwarden",
                "folder vaultwarden",
                "up vaultwarden vault-a claimed=true up=true",
                // Its logs are saved before the rollback removes the containers.
                "logs vaultwarden",
                "rollback vaultwarden true",
                "start_old vaultwarden",
                "probe nextcloud",
                "lan files-a",
                "aside nextcloud",
                "folder nextcloud",
                "up nextcloud files-a claimed=true up=true",
                // Its state came back without its content (files): the rescan runs before the commit.
                rewind.as_str(),
                "commit nextcloud",
            ]
        );
        assert_eq!(summary.failed.len(), 1);
        let names: Vec<(&str, &str, u64)> = state.apps.iter().map(|a| (a.id.as_str(), a.name.as_str(), a.installed_unix)).collect();
        assert_eq!(names, [("vaultwarden", "vault-a", 7), ("nextcloud", "files-a", 7)], "the failed one unchanged, the replaced one renamed");
        assert_eq!(*host.released.borrow(), [("vaultwarden".to_string(), false), ("nextcloud".to_string(), true)]);
    }

    /// Volume names come from the definition's compose, never from the manifest. No catalog
    /// definition declares a named volume any more (`catalog::check_contract`), so a backup's
    /// volumes are all ignored; the mapping itself is checked on a definition that declares two.
    #[test]
    fn volume_names_come_from_the_catalog_not_the_manifest() {
        let mut def = catalog::get("nextcloud").unwrap().clone();
        def.definition_mut().compose = "services: {}\nvolumes:\n  db:\n  nextcloud:\n".into();
        // The manifest points nextcloud's db at Immich's volume and adds a volume of its own.
        let mut nc = app("nextcloud", "cloud-v", false, &["db", "nextcloud", "pgdata"]);
        nc.volumes[0].podman_name = "immich_pgdata".into();
        let (ignored, missing) = catalog_volumes(&def, &mut nc);
        let kept: Vec<(&str, &str)> = nc.volumes.iter().map(|v| (v.name.as_str(), v.podman_name.as_str())).collect();
        assert_eq!((ignored, missing), (vec!["pgdata".to_string()], vec![]));
        assert_eq!(kept, [("db", "nextcloud_db"), ("nextcloud", "nextcloud_nextcloud")]);
        // Without its file volume (declared later): that one is missing, it starts empty.
        let mut short = app("nextcloud", "cloud-s", false, &["db"]);
        assert_eq!(catalog_volumes(&def, &mut short), (vec![], vec!["nextcloud".to_string()]));

        let (paths, file) = setup("volumes", &[]);
        write_backup(&file, &[app("nextcloud", "cloud-v", false, &["db", "nextcloud"]), app("vaultwarden", "git-v", false, &["extra"])], None, &[]);
        let (host, target) = (FakeHost::default(), FakeTarget::default());
        let summary = restore(&paths, &host, &target, &request(&file, &["nextcloud", "vaultwarden"], false, false)).unwrap();
        let calls = target.calls.borrow().clone();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(summary.failed.is_empty(), "{:?}", summary.failed);
        assert_eq!(summary.restored.len(), 2);
        assert!(summary.notes.contains(&"restore_volume_ignored"), "{:?}", summary.notes);
        assert!(!calls.iter().any(|c| c.starts_with("volume ")), "{calls:?}");
    }

    /// A restore that fails because a Windows folder of the app is missing reports that code with
    /// the folder (the panel words it), not a generic failure; a rollback's own trouble goes to the
    /// details.
    #[test]
    fn a_missing_folder_is_reported_with_its_code() {
        let f = app_failure("jellyfin", r"storage_folder_missing: D:\Films", None);
        assert_eq!((f.error.as_str(), f.detail), (r"storage_folder_missing: D:\Films", None));
        let f = app_failure("jellyfin", r"storage_folder_missing: D:\Films; rolling back failed: x", None);
        assert_eq!((f.error.as_str(), f.detail.as_deref()), (r"storage_folder_missing: D:\Films", Some("rolling back failed: x")));
        // A folder whose name holds "; " is kept whole.
        let f = app_failure("jellyfin", r"storage_folder_missing: D:\Films; 2024", None);
        assert_eq!((f.error.as_str(), f.detail), (r"storage_folder_missing: D:\Films; 2024", None));
        let f = app_failure("jellyfin", r"storage_folder_missing: D:\Films; 2024; the previous jellyfin did not start again: y", None);
        assert_eq!((f.error.as_str(), f.detail.as_deref()), (r"storage_folder_missing: D:\Films; 2024", Some("the previous jellyfin did not start again: y")));
        let f = app_failure("jellyfin", "restore_app_failed: install of jellyfin failed: x", None);
        assert_eq!(f.error, "restore_app_failed");
        // Through a whole restore whose render meets the missing folder.
        let (paths, file) = setup("folder-missing", &[]);
        write_backup(&file, &[app("vaultwarden", "vault-fm", false, &[])], None, &[]);
        let target = FakeTarget { up_error: Some(r"storage_folder_missing: D:\Vault".into()), ..Default::default() };
        let summary = restore(&paths, &FakeHost::default(), &target, &request(&file, &["vaultwarden"], false, false)).unwrap();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(summary.failed.len(), 1, "{summary:?}");
        assert_eq!(summary.failed[0].error, r"storage_folder_missing: D:\Vault");
    }

    /// Several apps need their sum once: each app's staging subvolume is renamed into place before
    /// the next starts.
    #[test]
    fn several_apps_need_their_sum() {
        let (paths, file) = setup("space-two", &[]);
        // nextcloud: 3000 + 2 * 5000; vaultwarden: 3000.
        write_backup(&file, &[app("nextcloud", "cloud-2", false, &["db", "nextcloud"]), app("vaultwarden", "vault-2", false, &[])], None, &[]);
        let host = FakeHost::default();
        let tight = FakeTarget { distro_free: Some(DISTRO_MARGIN + 15_999), ..Default::default() };
        let refused = restore(&paths, &host, &tight, &request(&file, &["nextcloud", "vaultwarden"], false, false));
        let enough = FakeTarget { distro_free: Some(DISTRO_MARGIN + 16_000), ..Default::default() };
        let ok = restore(&paths, &host, &enough, &request(&file, &["nextcloud", "vaultwarden"], false, false));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(refused.unwrap_err(), fail(CHECK, "restore_no_space"));
        assert!(ok.unwrap().failed.is_empty());
    }

    /// The restore stages inside the state store, so an app's data is written once: its size plus
    /// the margin is enough, one byte less is not.
    #[test]
    fn restore_needs_the_apps_size_once() {
        const GIB: u64 = 1 << 30;
        assert_eq!(restore_bytes(5000), 5000 + GIB);
        let (paths, file) = setup("space-once", &[]);
        write_backup(&file, &[app("nextcloud", "cloud-o", false, &["db", "nextcloud"])], None, &[]);
        let host = FakeHost::default();
        let short = FakeTarget { distro_free: Some(13_000 + GIB - 1), ..Default::default() };
        let refused = restore(&paths, &host, &short, &request(&file, &["nextcloud"], false, false));
        let boundary = FakeTarget { distro_free: Some(13_000 + GIB), ..Default::default() };
        let ok = restore(&paths, &host, &boundary, &request(&file, &["nextcloud"], false, false));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(refused.unwrap_err(), fail(CHECK, "restore_no_space"));
        assert!(ok.unwrap().failed.is_empty());
    }

    #[test]
    fn a_restore_without_room_changes_nothing() {
        let (paths, file) = setup("space", &[]);
        let photo = vec![7u8; 100_000];
        write_backup(&file, &[app("nextcloud", "cloud-f", false, &["db", "nextcloud"])], None, &[("big.jpg", &photo)]);
        let host = FakeHost::default();
        // The app's streams are 3000 + 2 * 5000 bytes: just below that plus the margin is too little.
        let tight_distro = FakeTarget { distro_free: Some(DISTRO_MARGIN + 12_999), ..Default::default() };
        let no_distro = restore(&paths, &host, &tight_distro, &request(&file, &["nextcloud"], false, false));
        let enough_distro = FakeTarget { distro_free: Some(DISTRO_MARGIN + 13_000), ..Default::default() };
        let ok = restore(&paths, &host, &enough_distro, &request(&file, &["nextcloud"], false, false));
        let tight_photos = FakeTarget { windows_free: Some(crate::backup::SPACE_MARGIN + 99_999), ..Default::default() };
        let no_photos = restore(&paths, &host, &tight_photos, &request(&file, &[], false, true));
        let photos_written = paths.photos.join("big.jpg").exists();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(no_distro.unwrap_err(), fail(CHECK, "restore_no_space"));
        assert_eq!(*tight_distro.calls.borrow(), ["probe nextcloud"], "only looked at");
        assert!(ok.unwrap().failed.is_empty());
        assert_eq!(no_photos.unwrap_err(), fail(CHECK, "restore_no_space"));
        assert!(!photos_written);
    }

    #[test]
    fn a_restore_that_panics_mid_app_is_rolled_back_at_the_next_start() {
        let (paths, file) = setup("crash", &[("vaultwarden", "vault-x", false)]);
        write_backup(&file, &[app("vaultwarden", "vault-new", true, &[])], None, &[]);
        let target = FakeTarget { panic_up: true, ..Default::default() };
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| restore(&paths, &FakeHost::default(), &target, &request(&file, &["vaultwarden"], true, false))));
        let marker = std::fs::read(inflight_file(&paths)).ok().and_then(|b| serde_json::from_slice::<Inflight>(&b).ok());
        let calls_at_crash = target.calls.borrow().len();
        // The next start.
        let recovered = recover(&paths, &target);
        let again = recover(&paths, &target);
        let state = State::load(&paths);
        let calls = target.calls.borrow()[calls_at_crash..].to_vec();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(r.is_err());
        let m = marker.unwrap();
        assert_eq!((m.app.as_str(), m.had_old, m.phase.as_str()), ("vaultwarden", true, "restore"));
        assert_eq!(recovered.as_deref(), Some("vaultwarden"));
        assert_eq!(again, None, "the marker is gone once rolled back");
        assert_eq!(calls, ["rollback vaultwarden true", "start_old vaultwarden"]);
        assert_eq!(state.apps[0].name, "vault-x");
    }

    #[test]
    fn recovery_puts_the_state_entry_back_commits_a_recorded_commit_and_keeps_a_failed_rollback() {
        let (paths, _) = setup("recover", &[("vaultwarden", "git-restored", true), ("nextcloud", "cloud-restored", false)]);
        let old = InstalledApp { id: "vaultwarden".into(), name: "git-old".into(), installed_unix: 3, claimed: true, stopped: true, last_update: None, skipped_revision: None };
        // A new app (no old data): its entry, which a crash left behind, is removed again.
        mark(&paths, &Inflight { lists: None, app: "nextcloud".into(), had_old: false, old: None, phase: "restore".into(), record: None }).unwrap();
        let t = FakeTarget::default();
        recover(&paths, &t);
        let after_new = State::load(&paths).apps.iter().map(|a| a.id.clone()).collect::<Vec<_>>();
        // A replaced, stopped app: its old entry comes back, it is not started.
        mark(&paths, &Inflight { lists: None, app: "vaultwarden".into(), had_old: true, old: Some(old.clone()), phase: "restore".into(), record: None }).unwrap();
        let new_app_notice = rolled_back_app(&paths);
        recover(&paths, &t);
        let after_old = State::load(&paths).apps;
        let notice = rolled_back_app(&paths);
        clear_rolled_back(&paths);
        mark(&paths, &Inflight { lists: None, app: "vaultwarden".into(), had_old: true, old: Some(old.clone()), phase: "commit".into(), record: None }).unwrap();
        recover(&paths, &t);
        let commit_marker_left = inflight_file(&paths).exists();
        let failing = FakeTarget { fail_rollback: true, ..Default::default() };
        mark(&paths, &Inflight { lists: None, app: "vaultwarden".into(), had_old: true, old: Some(old.clone()), phase: "restore".into(), record: None }).unwrap();
        recover(&paths, &failing);
        let failed_marker_left = inflight_file(&paths).exists();
        let no_notice = rolled_back_app(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        // Ledger 04 Tier 1 #5: a rollback is told in the panel; a commit or a failed rollback is not.
        assert_eq!(new_app_notice.as_deref(), Some("nextcloud"));
        assert_eq!(notice.as_deref(), Some("vaultwarden"));
        assert_eq!(no_notice, None);
        assert_eq!(*t.calls.borrow(), ["rollback nextcloud false", "rollback vaultwarden true", "commit vaultwarden"]);
        assert_eq!(after_new, ["vaultwarden"]);
        assert_eq!(after_old, [old]);
        assert!(!commit_marker_left);
        assert!(failed_marker_left, "a failed rollback is tried again at the next start");
    }

    #[test]
    fn a_leftover_turn_is_recovered_before_a_new_restore_and_blocks_it_while_it_stays() {
        let (paths, file) = setup("leftover", &[]);
        write_backup(&file, &[app("nextcloud", "git-l", false, &[])], None, &[]);
        let leftover = Inflight { lists: None, app: "vaultwarden".into(), had_old: false, old: None, phase: "restore".into(), record: None };
        mark(&paths, &leftover).unwrap();
        let failing = FakeTarget { fail_rollback: true, ..Default::default() };
        let blocked = restore(&paths, &FakeHost::default(), &failing, &request(&file, &["nextcloud"], false, false));
        let kept = inflight_file(&paths).exists();
        let target = FakeTarget::default();
        let ok = restore(&paths, &FakeHost::default(), &target, &request(&file, &["nextcloud"], false, false));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(blocked.unwrap_err(), fail(CHECK, "restore_aside_exists"));
        assert_eq!(*failing.calls.borrow(), ["rollback vaultwarden false"], "nothing else touched");
        assert!(kept);
        assert_eq!(ok.unwrap().restored.len(), 1);
        assert_eq!(target.calls.borrow()[0], "rollback vaultwarden false");
    }

    #[test]
    fn a_failed_rollback_stops_the_later_apps_and_keeps_its_marker() {
        let (paths, file) = setup("rollback-stops", &[("nextcloud", "git-s", false)]);
        write_backup(&file, &[app("nextcloud", "git-s", false, &[]), app("vaultwarden", "vault-s", false, &[])], None, &[]);
        let target = FakeTarget { fail_up: vec!["nextcloud".into()], fail_rollback: true, ..Default::default() };
        let summary = restore(&paths, &FakeHost::default(), &target, &request(&file, &["nextcloud", "vaultwarden"], true, false)).unwrap();
        let marker = std::fs::read(inflight_file(&paths)).ok().and_then(|b| serde_json::from_slice::<Inflight>(&b).ok());
        let _ = std::fs::remove_dir_all(&paths.home);
        // Nextcloud's marker is what the next start's rollback needs: vaultwarden's turn would replace it.
        assert_eq!(marker.map(|m| m.app), Some("nextcloud".to_string()));
        assert!(summary.restored.is_empty(), "{summary:?}");
        let errors: Vec<(&str, &str)> = summary.failed.iter().map(|f| (f.id.as_str(), f.error.as_str())).collect();
        assert_eq!(errors, [("nextcloud", "restore_put_back_failed"), ("vaultwarden", "restore_rollback_pending")]);
        assert!(!target.calls.borrow().iter().any(|c| c.contains("vaultwarden")), "{:?}", target.calls.borrow());
    }

    #[test]
    fn a_turn_is_recorded_before_anything_changes_and_cleared_after() {
        let (paths, file) = setup("marker", &[("vaultwarden", "vault-m", false)]);
        write_backup(&file, &[app("vaultwarden", "vault-m", false, &[]), app("nextcloud", "git-m", false, &[])], None, &[]);
        let target = FakeTarget { fail_up: vec!["nextcloud".into()], ..Default::default() };
        let summary = restore(&paths, &FakeHost::default(), &target, &request(&file, &["vaultwarden", "nextcloud"], true, false)).unwrap();
        let marker_left = inflight_file(&paths).exists();
        // The record cannot be written: the app fails before its data is touched.
        std::fs::create_dir_all(inflight_file(&paths)).unwrap();
        let blocked = FakeTarget::default();
        let summary2 = restore(&paths, &FakeHost::default(), &blocked, &request(&file, &["vaultwarden"], true, false)).unwrap();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(summary.restored.len(), 1);
        assert_eq!(summary.failed.len(), 1);
        assert!(!marker_left, "cleared after a commit and after a rollback");
        let f = &summary2.failed[0];
        assert!(f.error == "restore_app_failed" && f.detail.as_deref().is_some_and(|d| d.contains("cannot record the restore in progress")), "{f:?}");
        assert_eq!(*blocked.calls.borrow(), ["probe vaultwarden"], "nothing set aside");
    }

    #[test]
    fn a_busy_app_is_skipped() {
        let (paths, file) = setup("busy", &[]);
        write_backup(&file, &[app("nextcloud", "git-b", false, &[])], None, &[]);
        let host = FakeHost { busy_refused: vec!["nextcloud".into()], ..Default::default() };
        let target = FakeTarget::default();
        let summary = restore(&paths, &host, &target, &request(&file, &["nextcloud"], false, false)).unwrap();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(summary.failed, [AppFailure { id: "nextcloud".into(), error: "busy".into(), detail: None, log: None }]);
        assert_eq!(*target.calls.borrow(), ["probe nextcloud"]);
    }

    /// An app the catalog lacks (its record is in the file) that mounts a library also gets that
    /// library's pass first when the library comes after it in the file.
    #[test]
    fn folders_late_reads_the_library_from_the_record_in_the_file() {
        let mut ghost = app("ghost", "ghost", false, &[]);
        let mut rec = records::from_catalog(&catalog::get("immich").unwrap().with_port(17160));
        rec.definition.definition_mut().id = "ghost".into();
        ghost.record = Some(serde_json::to_value(&rec).unwrap());
        assert!(rec.definition.uses_library("photos"), "the test needs an app that mounts Photos");
        let plain = app("plain", "plain", false, &[]);
        let order = Order { apps: vec![("ghost".into(), 0), ("plain".into(), 1)], libraries: [("photos".to_string(), 5)].into(), content: BTreeMap::new() };
        let req = |apps: &[&str]| Request { apps: apps.iter().map(|a| a.to_string()).collect(), libraries: vec!["photos".into()], ..Request::default() };
        let files = [ghost.clone(), plain.clone()];
        assert!(order.folders_late(&req(&["ghost"]), &files));
        assert!(!order.folders_late(&req(&["plain"]), &files), "an app the catalog lacks, without a record, mounts nothing known");
    }

    #[test]
    fn photos_are_in_place_before_an_app_that_mounts_them_starts() {
        // Immich mounts Photos (and checks its folders at start); Nextcloud mounts nothing.
        let apps = [app("nextcloud", "git-p", false, &[]), app("immich", "immich-p", false, &[])];
        let photo: &[(&str, &[u8])] = &[(".immich", b"marker"), ("library/a.jpg", b"jpeg")];
        let mut results = vec![];
        for photos_first in [false, true] {
            let (paths, file) = setup(&format!("order-{photos_first}"), &[]);
            write_backup_ordered(&file, &apps, None, photo, photos_first);
            let host = FakeHost::default();
            let target = FakeTarget { watch: Some(paths.photos.join(".immich")), ..Default::default() };
            let summary = restore(&paths, &host, &target, &request(&file, &["nextcloud", "immich"], false, true)).unwrap();
            let marker = std::fs::read(paths.photos.join(".immich")).unwrap();
            let last = host.events.borrow().last().cloned().unwrap();
            let steps: Vec<&str> = host.events.borrow().iter().map(|e| e.step).collect();
            let _ = std::fs::remove_dir_all(&paths.home);
            assert_eq!(marker, b"marker");
            assert!(summary.failed.is_empty(), "{:?}", summary.failed);
            assert_eq!(summary.libraries.get("photos").map(|p| p.written), Some(2));
            let ups: Vec<String> = target.calls.borrow().iter().filter(|c| c.starts_with("up ") || c.starts_with("seen ")).cloned().collect();
            assert_eq!(ups, ["up nextcloud git-p claimed=true up=true", "seen .immich true", "up immich immich-p claimed=true up=true", "seen .immich true"], "photos_first {photos_first}");
            assert!(steps.contains(&library_step("photos")) && steps.contains(&APP) && *steps.last().unwrap() == DONE, "{steps:?}");
            results.push(last.total_bytes.unwrap());
        }
        // Apps first: read twice after the verify (the folders' pass, then the apps'); Photos first: once.
        assert_eq!(results[0], 2 * results[1]);
    }

    #[test]
    fn every_restore_log_line_is_redacted() {
        let (paths, file) = setup("redact", &[("vaultwarden", "vault-z", false)]);
        write_backup(&file, &[app("vaultwarden", "vault-z", false, &[])], None, &[]);
        let leak = format!("install of vaultwarden failed: DB_PASSWORD=hunter22; key {FAKE_SECRET} rejected");
        let target = FakeTarget { up_error: Some(leak), fail_rollback: true, ..Default::default() };
        let summary = restore(&paths, &FakeHost::default(), &target, &request(&file, &["vaultwarden"], true, false)).unwrap();
        // The next start, whose rollback fails again.
        recover(&paths, &target);
        let log = std::fs::read_to_string(paths.install_log()).unwrap();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(summary.failed.len(), 1);
        assert!(log.contains("restore vaultwarden failed") && log.contains("DB_PASSWORD=[redacted]"), "{log}");
        assert!(!log.contains("hunter22") && !log.contains(FAKE_SECRET), "{log}");
        let detail = summary.failed[0].detail.clone().unwrap_or_default();
        assert!(!detail.contains("hunter22") && !detail.contains(FAKE_SECRET), "{detail}");
    }

    /// An app's failure detail is masked with the secret values the restore knows, not only by the
    /// patterns: also when its error names a missing folder.
    #[test]
    fn a_failure_detail_is_masked_with_the_known_secrets() {
        load_redactor(&FakeTarget::default(), &[]);
        let folder = app_failure("vaultwarden", &format!("{}C:\\Data\\x; rolling back failed: key {FAKE_SECRET} rejected", apps::FOLDER_MISSING), None);
        let other = app_failure("vaultwarden", &format!("compose said {FAKE_SECRET}"), None);
        for f in [folder, other] {
            let detail = f.detail.clone().unwrap_or_default();
            assert!(detail.contains(crate::redact::MASK) && !detail.contains(FAKE_SECRET), "{f:?}");
        }
    }

    #[test]
    fn the_apps_need_room_on_the_windows_volume_that_holds_the_distro_disk() {
        let (paths, file) = setup("vhdx", &[]);
        write_backup(&file, &[app("nextcloud", "cloud-h", false, &["db", "nextcloud"])], None, &[("big.jpg", &[7u8; 100_000])]);
        // The ext4 inside the VHDX has plenty (`df` sees its virtual size); the Windows volume under it does not.
        let margins = DISTRO_MARGIN + crate::backup::SPACE_MARGIN;
        let tight = FakeTarget { windows_free: Some(margins + 12_999), ..Default::default() };
        let apps_only = restore(&paths, &FakeHost::default(), &tight, &request(&file, &["nextcloud"], false, false));
        let enough = FakeTarget { windows_free: Some(margins + 13_000), ..Default::default() };
        let ok = restore(&paths, &FakeHost::default(), &enough, &request(&file, &["nextcloud"], false, false));
        // Photos on the same volume count together with the apps.
        let shared = FakeTarget { windows_free: Some(margins + 13_000 + 99_999), ..Default::default() };
        let both = restore(&paths, &FakeHost::default(), &shared, &request(&file, &["nextcloud"], true, true));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(apps_only.unwrap_err(), fail(CHECK, "restore_no_space"));
        assert!(!tight.calls.borrow().iter().any(|c| c.starts_with("folder")), "{:?}", tight.calls.borrow());
        assert!(ok.unwrap().failed.is_empty());
        assert_eq!(both.unwrap_err(), fail(CHECK, "restore_no_space"));
    }

    #[test]
    fn data_kept_by_a_removal_needs_replace_and_is_then_restored_over() {
        // Immich was removed with "keep data": not installed, but its folder is in the distro.
        let (paths, file) = setup("kept", &[]);
        write_backup(&file, &[app("vaultwarden", "vault-k", false, &[])], None, &[]);
        let probes = HashMap::from([("vaultwarden".to_string(), Probe { folder: true, ..Default::default() })]);
        let refused_target = FakeTarget { probes: probes.clone(), ..Default::default() };
        let host = FakeHost::default();
        let refused = restore(&paths, &host, &refused_target, &request(&file, &["vaultwarden"], false, false));
        let target = FakeTarget { probes, ..Default::default() };
        let summary = restore(&paths, &FakeHost::default(), &target, &request(&file, &["vaultwarden"], true, false)).unwrap();
        let state = State::load(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(refused.unwrap_err(), fail(CHECK, "restore_app_data_left"));
        let failed = host.events.borrow().last().cloned().unwrap().summary.unwrap().failed;
        assert_eq!(failed[0].error, "restore_app_data_left", "not 'already installed'");
        assert_eq!(summary.restored.len(), 1);
        let calls = target.calls.borrow().clone();
        assert!(calls.contains(&"aside vaultwarden".to_string()) && calls.contains(&"commit vaultwarden".to_string()), "{calls:?}");
        assert_eq!(state.apps.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), ["vault-k"]);
    }

    #[test]
    fn a_leftover_turn_that_cannot_be_undone_says_which_app_and_why() {
        let (paths, file) = setup("leftover-why", &[]);
        write_backup(&file, &[app("nextcloud", "git-w", false, &[])], None, &[]);
        mark(&paths, &Inflight { lists: None, app: "vaultwarden".into(), had_old: true, old: None, phase: "restore".into(), record: None }).unwrap();
        let host = FakeHost::default();
        let failing = FakeTarget { fail_rollback: true, ..Default::default() };
        let blocked = restore(&paths, &host, &failing, &request(&file, &["nextcloud"], false, false));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(blocked.unwrap_err(), fail(CHECK, "restore_aside_exists"));
        let last = host.events.borrow().last().cloned().unwrap();
        assert_eq!(last.error.as_deref(), Some("restore_aside_exists"));
        assert_eq!(last.detail.as_deref(), Some("vaultwarden: rolling back failed: rollback failed"));
    }

    /// A restore that fails its checks after it finished an earlier app's turn (rolled back, or
    /// committed) says so: something did change.
    #[test]
    fn a_check_failure_after_an_earlier_turn_was_finished_says_so() {
        for (phase, note) in [("restore", "restore_earlier_rolled_back"), ("commit", "restore_earlier_completed")] {
            let (paths, file) = setup(&format!("earlier-{phase}"), &[("vaultwarden", "vault-e", false)]);
            write_backup(&file, &[app("nextcloud", "cloud-e", false, &[])], None, &[]);
            let old = State::load(&paths).apps.first().cloned();
            mark(&paths, &Inflight { lists: None, app: "vaultwarden".into(), had_old: true, old, phase: phase.into(), record: None }).unwrap();
            let host = FakeHost::default();
            let req = Request { password: "not the password".into(), ..request(&file, &["nextcloud"], false, false) };
            let r = restore(&paths, &host, &FakeTarget::default(), &req);
            let _ = std::fs::remove_dir_all(&paths.home);
            assert_eq!(r.unwrap_err(), fail(CHECK, "backup_wrong_password"));
            let last = host.events.borrow().last().cloned().unwrap();
            assert_eq!(last.summary.map(|s| s.notes), Some(vec![note]), "{phase}");
        }
    }

    /// An earlier turn's commit that this run finishes, whose record cannot be saved, is told in the
    /// run's summary (the log alone said it before).
    #[test]
    fn an_earlier_commit_whose_record_is_not_saved_is_noted() {
        let (paths, file) = setup("earlier-record", &[("vaultwarden", "vault-er", false)]);
        write_backup(&file, &[app("nextcloud", "cloud-er", false, &[])], None, &[]);
        let rec = frozen_record("vaultwarden");
        mark(&paths, &Inflight { lists: None, app: "vaultwarden".into(), had_old: true, old: None, phase: "commit".into(), record: Some(serde_json::to_value(&rec).unwrap()) }).unwrap();
        std::fs::create_dir_all(paths.records_dir().join("vaultwarden.json")).unwrap();
        let host = FakeHost::default();
        let req = Request { password: "not the password".into(), ..request(&file, &["nextcloud"], false, false) };
        let _ = restore(&paths, &host, &FakeTarget::default(), &req);
        let _ = std::fs::remove_dir_all(&paths.home);
        let last = host.events.borrow().last().cloned().unwrap();
        assert_eq!(last.summary.map(|s| s.notes), Some(vec!["restore_earlier_record_not_saved"]));
    }

    /// Item 41.5 (start-up half): the start's recovery completes an earlier turn but cannot save the
    /// app's install record: the panel gets a notice (no run summary says it then); one whose record
    /// is saved gets none. Dismissing clears it.
    #[test]
    fn a_recovered_commit_whose_record_is_not_saved_leaves_a_notice() {
        let (paths, _) = setup("recover-record-notice", &[("vaultwarden", "vault-rn", false)]);
        let rec = frozen_record("vaultwarden");
        let marked = |p: &Paths| mark(p, &Inflight { lists: None, app: "vaultwarden".into(), had_old: true, old: None, phase: "commit".into(), record: Some(serde_json::to_value(&rec).unwrap()) }).unwrap();
        marked(&paths);
        // A folder where the record file goes: the save fails.
        std::fs::create_dir_all(paths.records_dir().join("vaultwarden.json")).unwrap();
        let recovered = recover(&paths, &FakeTarget::default());
        let notice = restore_notice(&paths);
        clear_restore_notice(&paths);
        let dismissed = restore_notice(&paths);
        std::fs::remove_dir_all(paths.records_dir().join("vaultwarden.json")).unwrap();
        marked(&paths);
        recover(&paths, &FakeTarget::default());
        let saved = restore_notice(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(recovered.as_deref(), Some("vaultwarden"));
        assert_eq!(notice, Some(RestoreNotice { app: "vaultwarden".into(), kind: "record_not_saved" }));
        assert_eq!(dismissed, None);
        assert_eq!(saved, None, "a saved record needs no notice");
    }

    /// Audit X8 (R-F3 a, T-F2, T-F11): with both notices waiting, the rollback is shown first and
    /// Dismiss clears only it; the record-not-saved notice is shown next.
    #[test]
    fn dismiss_clears_only_the_notice_shown() {
        let (paths, _) = setup("notice-both", &[]);
        settings::write_atomic(&rolled_back_file(&paths), br#"{"app":"nextcloud"}"#).unwrap();
        settings::write_atomic(&record_not_saved_file(&paths), br#"{"app":"vaultwarden"}"#).unwrap();
        let first = restore_notice(&paths);
        clear_restore_notice(&paths);
        let second = restore_notice(&paths);
        clear_restore_notice(&paths);
        let last = restore_notice(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(first, Some(RestoreNotice { app: "nextcloud".into(), kind: "rolled_back" }));
        assert_eq!(second, Some(RestoreNotice { app: "vaultwarden".into(), kind: "record_not_saved" }));
        assert_eq!(last, None);
    }

    /// Audit X8 (R-F3 b): after a restore run panicked, its cut-off turn is recovered without a
    /// panel notice (the failed run's own message says it): no "Konak closed" record-not-saved
    /// notice, and a notice an earlier start left for another app stays.
    #[test]
    fn a_recovery_after_a_panic_leaves_no_notice_of_its_own() {
        let (paths, _) = setup("panic-notice", &[("vaultwarden", "vault-pn", false)]);
        let rec = frozen_record("vaultwarden");
        mark(&paths, &Inflight { lists: None, app: "vaultwarden".into(), had_old: true, old: None, phase: "commit".into(), record: Some(serde_json::to_value(&rec).unwrap()) }).unwrap();
        std::fs::create_dir_all(paths.records_dir().join("vaultwarden.json")).unwrap();
        recover_after_panic(&paths, &FakeTarget::default());
        let after_commit = restore_notice(&paths);
        settings::write_atomic(&rolled_back_file(&paths), br#"{"app":"nextcloud"}"#).unwrap();
        let old = State::load(&paths).apps.first().cloned();
        mark(&paths, &Inflight { lists: None, app: "vaultwarden".into(), had_old: true, old, phase: "restore".into(), record: None }).unwrap();
        recover_after_panic(&paths, &FakeTarget::default());
        let after_rollback = restore_notice(&paths);
        let marked = inflight_file(&paths).exists();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(after_commit, None);
        assert_eq!(after_rollback, Some(RestoreNotice { app: "nextcloud".into(), kind: "rolled_back" }), "the earlier notice stays");
        assert!(!marked);
    }

    /// The rollback line in install.log is plain words, not Rust's `Ok(())` / `Some(..)`.
    #[test]
    fn the_rollback_log_line_is_plain_words() {
        let (paths, _) = setup("rollback-line", &[("vaultwarden", "vault-rl", false)]);
        let old = State::load(&paths).apps.first().cloned();
        mark(&paths, &Inflight { lists: None, app: "vaultwarden".into(), had_old: true, old, phase: "restore".into(), record: None }).unwrap();
        recover(&paths, &FakeTarget::default());
        let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&paths.home);
        let line = log.lines().find(|l| l.contains("was rolled back")).unwrap_or_default().to_string();
        assert!(line.ends_with("rolled back to the previous data; its state.json entry put back; started again"), "{line}");
    }

    /// A run's failure detail is masked with the secret values the restore knows, not only by the
    /// patterns.
    #[test]
    fn a_run_failure_detail_is_masked_with_the_known_secrets() {
        let (paths, file) = setup("leftover-secret", &[]);
        write_backup(&file, &[app("nextcloud", "git-s", false, &[])], None, &[]);
        mark(&paths, &Inflight { lists: None, app: "vaultwarden".into(), had_old: true, old: None, phase: "restore".into(), record: None }).unwrap();
        let host = FakeHost::default();
        let failing = FakeTarget { fail_rollback: true, rollback_error: Some(format!("mv said {FAKE_SECRET}")), ..Default::default() };
        let _ = restore(&paths, &host, &failing, &request(&file, &["nextcloud"], false, false));
        let _ = std::fs::remove_dir_all(&paths.home);
        let detail = host.events.borrow().last().cloned().unwrap().detail.unwrap_or_default();
        assert!(detail.contains(crate::redact::MASK) && !detail.contains(FAKE_SECRET), "{detail}");
    }

    #[test]
    fn backups_from_newer_images_are_refused_and_older_databases_noted() {
        let (paths, file) = setup("images", &[]);
        let with = |images: &[&str]| {
            let mut a = app("nextcloud", "cloud-i", false, &["db", "nextcloud"]);
            a.images = images.iter().map(|i| i.to_string()).collect();
            a
        };
        let run_with = |tag: &str, images: &[&str]| {
            write_backup(&file, &[with(images)], None, &[]);
            let (host, target) = (FakeHost::default(), FakeTarget::default());
            let r = restore(&paths, &host, &target, &request(&file, &["nextcloud"], true, false));
            let calls = target.calls.borrow().clone();
            let _ = tag;
            let last = host.events.borrow().last().cloned().unwrap();
            (r, calls, last)
        };
        let (newer, newer_calls, newer_event) = run_with("newer", &["docker.io/library/postgres:19.1-alpine@sha256:aa", "docker.io/library/nextcloud:35.0.3-apache@sha256:bb"]);
        let (older_db, _, _) = run_with("older", &["docker.io/library/postgres:17.6-alpine@sha256:aa", "docker.io/library/nextcloud:35.0.1-apache@sha256:bb"]);
        let (one_major, _, _) = run_with("one", &["docker.io/library/postgres:18.1-alpine@sha256:aa", "docker.io/library/nextcloud:34.0.9-apache@sha256:bb"]);
        let (unrecorded, _, _) = run_with("none", &[]);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(newer.unwrap_err(), fail(CHECK, "restore_app_newer"));
        assert!(newer_calls.is_empty(), "nothing looked at or changed: {newer_calls:?}");
        let f = &newer_event.summary.unwrap().failed[0];
        assert_eq!((f.error.as_str(), f.detail.as_deref()), ("restore_app_newer", Some("docker.io/library/postgres 19 > 18")));
        assert!(older_db.unwrap().notes.contains(&"restore_app_older"));
        assert!(!one_major.unwrap().notes.contains(&"restore_app_older"), "Nextcloud steps one major itself");
        assert!(!unrecorded.unwrap().notes.contains(&"restore_app_older"));
        assert_eq!(image_major("ghcr.io/immich-app/immich-server:v3.4.2@sha256:fc"), ("ghcr.io/immich-app/immich-server", Some(3)));
        assert_eq!(image_major("ghcr.io/immich-app/postgres:14-vectorchord0.4.3@sha256:bc"), ("ghcr.io/immich-app/postgres", Some(14)));
        assert_eq!(image_major("docker.io/jellyfin/jellyfin@sha256:7d"), ("docker.io/jellyfin/jellyfin", None));
        assert_eq!(image_major("localhost:5000/x:2"), ("localhost:5000/x", Some(2)));
        let ours = fmt::compose_images(catalog::get("nextcloud").unwrap().compose());
        assert!(ours.iter().any(|i| i.starts_with("docker.io/library/postgres:18.")), "{ours:?}");
    }

    #[test]
    fn the_old_root_leaves_this_pcs_trusted_roots_before_a_restored_one_replaces_it() {
        let old = crate::ca::generate_root("Konak Test Backup").unwrap();
        let here = crate::ca::generate_root("Konak Test Here").unwrap();
        let mut results = vec![];
        for declined in [false, true] {
            let (paths, file) = setup(&format!("ca-untrust-{declined}"), &[]);
            std::fs::create_dir_all(paths.ca_dir()).unwrap();
            std::fs::write(paths.ca_cert(), &here.cert_pem).unwrap();
            std::fs::write(paths.ca_key(), &here.key_pem).unwrap();
            write_backup(&file, &[], Some((&old.cert_pem, &old.key_pem)), &[("p.jpg", b"p")]);
            let target = FakeTarget { keep_old_root: declined, ..Default::default() };
            let summary = restore(&paths, &FakeHost::default(), &target, &Request { ca: true, ..request(&file, &[], false, true) }).unwrap();
            let crt = std::fs::read_to_string(paths.ca_cert()).unwrap();
            let _ = std::fs::remove_dir_all(&paths.home);
            results.push((summary.notes, crt.trim() == old.cert_pem.trim(), target.calls.borrow().clone()));
        }
        assert_eq!(results[0], (vec!["restore_ca_restored", "restore_settings_kept"], true, vec!["untrust old root".to_string()]));
        assert_eq!(results[1], (vec!["restore_ca_failed", "restore_settings_kept"], false, vec!["untrust old root".to_string()]), "still trusted: not replaced");
        // Untrusted, then the install fails (its temp file cannot be written): trusted again, kept.
        let (paths, file) = setup("ca-install-fails", &[]);
        std::fs::create_dir_all(paths.ca_dir().join("root.crt.tmp")).unwrap();
        std::fs::write(paths.ca_cert(), &here.cert_pem).unwrap();
        std::fs::write(paths.ca_key(), &here.key_pem).unwrap();
        write_backup(&file, &[], Some((&old.cert_pem, &old.key_pem)), &[("p.jpg", b"p")]);
        let target = FakeTarget::default();
        let summary = restore(&paths, &FakeHost::default(), &target, &Request { ca: true, ..request(&file, &[], false, true) }).unwrap();
        let crt = std::fs::read_to_string(paths.ca_cert()).unwrap();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(summary.notes, ["restore_ca_failed", "restore_settings_kept"]);
        assert_eq!(*target.calls.borrow(), ["untrust old root", "trust old root"]);
        assert_eq!(crt.trim(), here.cert_pem.trim());
    }

    #[test]
    fn precheck_and_inspect_refuse_at_once() {
        let (paths, file) = setup("precheck", &[]);
        let req = |path: &str, apps: &[&str]| Request { path: path.into(), ..request(&file, apps, false, false) };
        // Other tests' runs hold the process-wide run guard for a moment, which precheck reports first.
        let precheck = |paths: &Paths, r: &Request| loop {
            match super::precheck(paths, r) {
                Err(e) if ["backup_running", "backup_housekeeping", "forget_running", "restore_running", "update_running"].contains(&e.as_str()) => std::thread::sleep(Duration::from_millis(20)),
                other => break other,
            }
        };
        let wsl = precheck(&paths, &req(r"\\wsl.localhost\konak\var\b.konakbackup", &["nextcloud"]));
        let wsl2 = precheck(&paths, &req("//wsl$/konak/b.konakbackup", &["nextcloud"]));
        let nothing = precheck(&paths, &req(&file.to_string_lossy(), &[]));
        let missing = precheck(&paths, &req(&file.to_string_lossy(), &["nextcloud"]));
        std::fs::write(&file, b"not a backup").unwrap();
        let not_konak = precheck(&paths, &req(&file.to_string_lossy(), &["nextcloud"]));
        let inspect_wsl = crate::backup::inspect(&paths, r"\\wsl$\konak\b.konakbackup", &SecretString::from("pw".to_string())).err();
        // A share on a host off the local network is refused before it is opened (an address of
        // the documentation range: nothing is asked).
        let remote = precheck(&paths, &req(r"\\203.0.113.9\b\b.konakbackup", &["nextcloud"]));
        let inspect_remote = crate::backup::inspect(&paths, "//203.0.113.9/b/b.konakbackup", &SecretString::from("pw".to_string())).err();
        let running = {
            let _guard = crate::backup::tests::test_guard();
            super::precheck(&paths, &req(&file.to_string_lossy(), &["nextcloud"]))
        };
        let mut st = State::load(&paths);
        st.done = false;
        st.save(&paths);
        let not_set_up = precheck(&paths, &req(&file.to_string_lossy(), &["nextcloud"]));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(wsl.unwrap_err(), "backup_path_refused");
        assert_eq!(wsl2.unwrap_err(), "backup_path_refused");
        assert_eq!(nothing.unwrap_err(), "restore_nothing_chosen");
        assert_eq!(missing.unwrap_err(), "backup_unreadable");
        assert_eq!(not_konak.unwrap_err(), "backup_not_konak");
        assert_eq!(inspect_wsl.as_deref(), Some("backup_path_refused"));
        assert_eq!(remote.unwrap_err(), "backup_path_not_lan");
        assert_eq!(inspect_remote.as_deref(), Some("backup_path_not_lan"));
        assert_eq!(running.unwrap_err(), "backup_running");
        assert_eq!(not_set_up.unwrap_err(), "backup_not_set_up");
    }

    /// The file read in the second pass is the one verified: while a restore runs nothing can
    /// write to it or put another file in its place, not even one of the same size and time.
    #[test]
    fn the_backup_file_cannot_change_during_a_restore() {
        let (paths, file) = setup("swapped", &[]);
        write_backup(&file, &[app("nextcloud", "git-s", false, &[])], None, &[]);
        // Same size and time, other bytes: the size and time check alone would take it.
        let other = file.with_extension("other");
        let mut bytes = std::fs::read(&file).unwrap();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0xff;
        std::fs::write(&other, &bytes).unwrap();
        let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
        std::fs::File::options().write(true).open(&other).unwrap().set_modified(modified).unwrap();
        let target = FakeTarget { tamper_on_space: Some((file.clone(), other.clone())), ..Default::default() };
        let r = restore(&paths, &FakeHost::default(), &target, &request(&file, &["nextcloud"], false, false));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(*target.tampered.borrow(), [false, false], "neither the write nor the swap worked");
        let s = r.unwrap();
        assert_eq!(s.restored.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(), ["nextcloud"], "{s:?}");
    }

    /// A file whose size or time differs at the second read from the verified one's is not read
    /// again (kept for a share whose server does not enforce the hold): nothing is restored.
    #[test]
    fn a_file_whose_time_changed_after_the_verify_is_not_restored() {
        let (paths, file) = setup("stamp", &[]);
        write_backup(&file, &[app("nextcloud", "git-t", false, &[])], None, &[]);
        let target = FakeTarget { touch_on_space: Some(file.clone()), ..Default::default() };
        let r = restore(&paths, &FakeHost::default(), &target, &request(&file, &["nextcloud"], false, false));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.unwrap_err(), fail(VERIFY, "restore_file_changed"));
        assert!(!target.calls.borrow().iter().any(|c| c.starts_with("up ")), "{:?}", target.calls.borrow());
    }

    /// A file another program still writes (a copy or a sync in progress) is not restored: the
    /// person is told to wait for it.
    #[test]
    fn a_backup_file_still_being_written_is_not_restored() {
        let (paths, file) = setup("in-use", &[]);
        write_backup(&file, &[app("nextcloud", "git-u", false, &[])], None, &[]);
        let writer = std::fs::OpenOptions::new().append(true).open(&file).unwrap();
        let r = restore(&paths, &FakeHost::default(), &FakeTarget::default(), &request(&file, &["nextcloud"], false, false));
        drop(writer);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.unwrap_err(), fail(CHECK, "backup_in_use"));
    }

    #[test]
    fn volumes_left_by_a_removal_count_as_old_data_and_are_put_back_on_failure() {
        let (paths, file) = setup("orphan", &[]);
        write_backup(&file, &[app("nextcloud", "cloud-o", false, &["db", "nextcloud"])], None, &[]);
        let probes = HashMap::from([("nextcloud".to_string(), Probe { volumes: true, ..Default::default() })]);
        let target = FakeTarget { probes, fail_up: vec!["nextcloud".into()], ..Default::default() };
        let summary = restore(&paths, &FakeHost::default(), &target, &request(&file, &["nextcloud"], true, false)).unwrap();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(summary.failed[0].error, "restore_app_unhealthy");
        let calls = target.calls.borrow().clone();
        assert!(calls.contains(&"aside nextcloud".to_string()) && calls.contains(&"rollback nextcloud true".to_string()), "{calls:?}");
    }

    #[test]
    fn data_set_aside_by_an_earlier_restore_blocks_the_app() {
        let (paths, file) = setup("aside-left", &[]);
        write_backup(&file, &[app("nextcloud", "git-a", false, &[]), app("vaultwarden", "vault-a2", false, &[])], None, &[]);
        let probes = HashMap::from([("nextcloud".to_string(), Probe { aside: true, ..Default::default() })]);
        let target = FakeTarget { probes, ..Default::default() };
        let summary = restore(&paths, &FakeHost::default(), &target, &request(&file, &["nextcloud", "vaultwarden"], true, false)).unwrap();
        let _ = std::fs::remove_dir_all(&paths.home);
        let f = &summary.failed[0];
        assert_eq!((f.id.as_str(), f.error.as_str()), ("nextcloud", "restore_aside_exists"));
        assert!(f.detail.as_deref().is_some_and(|d| d.contains("set aside")), "{f:?}");
        let calls = target.calls.borrow().clone();
        assert!(!calls.iter().any(|c| c.contains("nextcloud") && !c.starts_with("probe")), "{calls:?}");
        assert_eq!(summary.restored.len(), 1, "the other app goes on");
    }

    #[test]
    fn a_missing_chunk_fails_the_app() {
        let (paths, file) = setup("chunk", &[]);
        let m = Manifest { format: fmt::FORMAT, konak_version: "0.1.0".into(), install_id: None, own_proof: None, created_unix: 1, apps: vec![app("nextcloud", "git-c", false, &[])], libraries: BTreeMap::new(), content: BTreeMap::new(), konak_files: vec![] };
        let f = io::BufWriter::new(std::fs::File::create(&file).unwrap());
        let mut w = fmt::Writer::new(f, &pw("the backup password"), &m, TEST_LOG_N).unwrap();
        w.add_bytes("apps/nextcloud/folder/000000", b"first", 0o600, 1).unwrap();
        w.add_bytes("apps/nextcloud/folder/000002", b"third", 0o600, 1).unwrap();
        let (mut f, _) = w.finish(1).unwrap();
        f.flush().unwrap();
        // Closed first: a restore cannot hold a file another program still writes.
        drop(f);
        let target = FakeTarget::default();
        let summary = restore(&paths, &FakeHost::default(), &target, &request(&file, &["nextcloud"], false, false)).unwrap();
        let _ = std::fs::remove_dir_all(&paths.home);
        let f = &summary.failed[0];
        assert_eq!((f.error.as_str(), f.detail.as_deref()), ("backup_damaged", Some("a missing chunk")));
        assert!(target.calls.borrow().contains(&"rollback nextcloud false".to_string()));
        assert!(!target.calls.borrow().iter().any(|c| c.starts_with("up ")));
    }

    #[test]
    fn a_commit_that_fails_is_recorded_as_a_commit() {
        let (paths, file) = setup("commit-phase", &[("nextcloud", "git-p", false)]);
        write_backup(&file, &[app("nextcloud", "git-p", false, &[])], None, &[]);
        let target = FakeTarget { fail_commit: true, ..Default::default() };
        let summary = restore(&paths, &FakeHost::default(), &target, &request(&file, &["nextcloud"], true, false)).unwrap();
        let marker = std::fs::read(inflight_file(&paths)).ok().and_then(|b| serde_json::from_slice::<Inflight>(&b).ok());
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(summary.restored.len(), 1);
        let m = marker.expect("the marker stays for the next start");
        assert_eq!((m.app.as_str(), m.phase.as_str()), ("nextcloud", "commit"), "a crash now redoes the commit, never a rollback");
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("konak-restore-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
        v.sort();
        v
    }

    /// I3: a restore root made without the private permissions (here a disk without them) keeps its
    /// reason through the folders made below it, until the restore takes it for its log.
    #[test]
    fn a_restore_roots_plain_create_waits_for_the_log() {
        let base = temp_dir("private-restore");
        let root = base.join("cloud");
        let _ = crate::paths::take_private_failure();
        crate::paths::set_volume_hook(Some(crate::paths::Volume::NoAcls));
        let r = merge_file(&root, "user/files/Report.pdf", &mut &b"x"[..], 0);
        crate::paths::set_volume_hook(None);
        let failure = crate::paths::take_private_failure();
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(r, Ok(Merged::Written));
        let failure = failure.unwrap_or_default();
        assert!(failure.starts_with(&format!("{}: made without the private permissions", root.display())), "{failure}");
    }

    /// The folders a restore of user files makes are case-sensitive (drvfs case=dir marks only the
    /// ones Linux makes), so `Report.pdf` and `report.pdf` stay two files. Where the disk cannot
    /// hold the flag, the files still come back (as a merge) and the reason is waiting to be logged.
    #[test]
    fn folders_a_restore_makes_are_case_sensitive() {
        let base = temp_dir("case-restore");
        let root = base.join("cloud");
        let _ = crate::paths::take_case_flag_failure();
        let upper = merge_file(&root, "user/files/Report.pdf", &mut &b"upper"[..], 0);
        let failure = crate::paths::take_case_flag_failure();
        let lower = merge_file(&root, "user/files/report.pdf", &mut &b"lower"[..], 0);
        let names = names_in(&root.join("user").join("files"));
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(upper, Ok(Merged::Written));
        if failure.is_none() {
            assert_eq!(lower, Ok(Merged::Written));
            assert_eq!(names, ["Report.pdf", "report.pdf"]);
        } else {
            eprintln!("case flag not settable here: {failure:?}");
            assert_eq!(lower, Ok(Merged::KeptBoth));
        }
    }

    #[test]
    fn photos_are_merged_without_deleting_or_overwriting() {
        let root = temp_dir("merge");
        std::fs::create_dir_all(root.join("2026")).unwrap();
        std::fs::write(root.join("2026").join("same.jpg"), b"same bytes").unwrap();
        std::fs::write(root.join("edited.jpg"), b"edited here").unwrap();
        std::fs::write(root.join("longer.jpg"), b"backup bytes plus more").unwrap();
        std::fs::write(root.join("shorter.jpg"), b"backup").unwrap();
        std::fs::write(root.join("only-here.jpg"), b"x").unwrap();
        std::fs::create_dir(root.join("a-folder.jpg")).unwrap();
        let big: Vec<u8> = (0..300_000u32).map(|i| i as u8).collect();
        let mut big_changed = big.clone();
        big_changed[200_000] ^= 1;
        std::fs::write(root.join("big.raw"), &big_changed).unwrap();
        let m = |rel: &str, data: &[u8]| merge_file(&root, rel, &mut &data[..], 0).unwrap();
        assert_eq!(m("2026/same.jpg", b"same bytes"), Merged::Identical);
        assert_eq!(m("2026/new.jpg", b"new"), Merged::Written);
        assert_eq!(m("deep/er/new.png", b"png"), Merged::Written);
        assert_eq!(m("edited.jpg", b"original"), Merged::KeptBoth);
        // A second restore of the same file finds its restored copy.
        assert_eq!(m("edited.jpg", b"original"), Merged::Identical);
        assert_eq!(m("edited.jpg", b"another version"), Merged::KeptBoth);
        assert_eq!(m("longer.jpg", b"backup bytes"), Merged::KeptBoth);
        assert_eq!(m("shorter.jpg", b"backup bytes"), Merged::KeptBoth);
        assert_eq!(m("a-folder.jpg", b"file"), Merged::KeptBoth);
        assert_eq!(m("big.raw", &big), Merged::KeptBoth);
        let read = |p: &str| std::fs::read(root.join(p)).unwrap();
        let top = names_in(&root);
        let (edited, edited2, longer, shorter, big_restored) = (read("edited (restored).jpg"), read("edited (restored 2).jpg"), read("longer (restored).jpg"), read("shorter (restored).jpg"), read("big (restored).raw"));
        let (kept, short_kept, big_kept) = (read("edited.jpg"), read("shorter.jpg"), read("big.raw"));
        let new_png = read("deep/er/new.png");
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!((edited.as_slice(), edited2.as_slice()), (&b"original"[..], &b"another version"[..]));
        assert_eq!((longer.as_slice(), shorter.as_slice()), (&b"backup bytes"[..], &b"backup bytes"[..]));
        assert_eq!((kept.as_slice(), short_kept.as_slice()), (&b"edited here"[..], &b"backup"[..]), "existing files are never overwritten");
        assert_eq!((big_restored, big_kept), (big, big_changed), "a difference after the first chunk keeps the matched prefix");
        assert_eq!(new_png, b"png");
        assert!(top.contains(&"only-here.jpg".to_string()), "nothing is deleted");
        assert!(!top.iter().any(|n| n.ends_with(".partial")), "{top:?}");
        assert_eq!(restored_name(Path::new("a/.hidden"), 1), Path::new("a/.hidden (restored)"));
        assert_eq!(restored_name(Path::new("a/x.tar.gz"), 3), Path::new("a/x.tar (restored 3).gz"));
    }

    #[test]
    fn paths_cannot_escape_the_target_folder() {
        let base = temp_dir("escape");
        let (root, outside) = (base.join("Photos"), base.join("outside"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        // A junction inside the target pointing out of it (no admin needed).
        let out = shell::run("cmd.exe", &["/c", "mklink", "/J", &root.join("link").to_string_lossy(), &outside.to_string_lossy()]);
        assert!(out.ok, "{}", out.text);
        let refused = |rel: &str| merge_file(&root, rel, &mut &b"x"[..], 0).err().unwrap_or_default();
        let results: Vec<String> = ["link/evil.jpg", "link/sub/evil.jpg", "NUL", "con.txt", "dir/COM1.jpg", "trailing.", "space ", "a:b", "a|b", "../x", "a/../../x"].iter().map(|r| refused(r)).collect();
        let ok = merge_file(&root, "fine/ok.jpg", &mut &b"x"[..], 0);
        let leaked = names_in(&outside);
        let _ = std::fs::remove_dir(root.join("link"));
        let _ = std::fs::remove_dir_all(&base);
        for r in &results {
            assert!(r.starts_with("restore_path_refused"), "{results:?}");
        }
        assert_eq!(ok, Ok(Merged::Written));
        assert!(leaked.is_empty(), "{leaked:?}");
        assert!(component_ok("IMG_0001.JPG") && component_ok("Çiçek ağacı.jpg") && component_ok("COM10.txt") && component_ok(".hidden"));
    }

    /// While a file is put in place, no folder on its way (the root included) can be renamed or
    /// replaced: another account with rights in the folder could otherwise swap one for a junction
    /// after the checks and aim the write anywhere. Once the file is in place they can.
    #[test]
    fn the_folders_on_the_way_are_held_until_the_file_is_in_place() {
        let base = temp_dir("held");
        let root = base.join("Photos");
        let placed = safe_target(&root, "a/b/x.txt").unwrap();
        let moved = ["a", r"a\b"].map(|f| std::fs::rename(root.join(f), root.join(format!("{f}-moved"))).is_ok());
        let root_moved = std::fs::rename(&root, base.join("Photos-moved")).is_ok();
        drop(placed);
        let after = std::fs::rename(root.join("a"), root.join("a-moved")).is_ok();
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!((moved, root_moved), ([false, false], false), "held while the file is put in place");
        assert!(after, "let go after");
    }

    /// A folder on the way swapped for a junction after it was looked at by path is refused on the
    /// handle, so nothing is written through it.
    #[test]
    fn a_junction_swapped_in_after_the_check_is_refused() {
        let base = temp_dir("swap-in");
        let (root, outside) = (base.join("Photos"), base.join("outside"));
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        fn swap(cur: &Path) {
            if cur.file_name().is_some_and(|n| n == "a") {
                let outside = cur.parent().unwrap().parent().unwrap().join("outside");
                std::fs::rename(cur, cur.with_file_name("a-real")).unwrap();
                let out = shell::run("cmd.exe", &["/c", "mklink", "/J", &cur.to_string_lossy(), &outside.to_string_lossy()]);
                assert!(out.ok, "{}", out.text);
            }
        }
        BEFORE_HOLD.with(|h| h.set(Some(swap)));
        let r = merge_file(&root, "a/evil.jpg", &mut &b"x"[..], 0);
        BEFORE_HOLD.with(|h| h.set(None));
        let leaked = names_in(&outside);
        let _ = std::fs::remove_dir(root.join("a"));
        let _ = std::fs::remove_dir_all(&base);
        assert!(r.as_ref().is_err_and(|e| e.starts_with("restore_path_refused")), "{r:?}");
        assert!(leaked.is_empty(), "{leaked:?}");
    }

    /// Windows also reserves the superscript forms of COM and LPT and the console names: a file
    /// with one of them (one made on Linux) is refused cleanly instead of opening a device.
    #[test]
    fn every_reserved_device_name_is_refused() {
        for name in ["COM¹", "com².txt", "Lpt³.jpg", "LPT¹", "CONIN$", "conout$.txt", "CONIN$ ", "COM9", "lpt0.x"] {
            assert!(!component_ok(name), "{name}");
        }
        for name in ["COM¹x", "COM¹¹", "CONIN", "CONOUT$x.txt", "COM", "LPT⁴"] {
            assert!(component_ok(name), "{name}");
        }
    }

    /// Windows limits a name to 255 UTF-16 units, not 255 bytes: a Turkish or accented name of 200
    /// letters (400 bytes in UTF-8) is a valid name; one of 256 units is not.
    #[test]
    fn a_name_is_measured_in_utf16_units() {
        assert!(component_ok(&"ç".repeat(200)));
        assert!(component_ok(&"a".repeat(255)));
        assert!(!component_ok(&"a".repeat(256)));
        // Outside the basic plane each character is two units.
        assert!(component_ok(&"😀".repeat(127)) && !component_ok(&"😀".repeat(128)));
    }

    /// Audit X7: a file is written under a temporary name (`.<name>.<pid>.konak-restore.partial`)
    /// and may be kept as `name (before restore 1000).ext`, so its name must leave room for them:
    /// a longer one is refused with the path reason instead of failing with a raw system error.
    #[test]
    fn a_file_name_leaves_room_for_the_temporary_name() {
        let root = temp_dir("name-room");
        let max = file_name_max();
        let longest = format!("{}.txt", "ç".repeat(max - 4));
        let written = merge_file(&root, &longest, &mut &b"a"[..], 0);
        let replaced = replace_file(&root, &longest, &mut &b"b"[..], 0);
        let too_long = format!("{}.txt", "ç".repeat(max - 3));
        let refused = merge_file(&root, &too_long, &mut &b"a"[..], 0);
        // A folder name is not written under a temporary name: up to Windows' own limit.
        let folder = format!("{}/a.txt", "ç".repeat(255));
        let in_folder = merge_file(&root, &folder, &mut &b"a"[..], 0);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!((written, replaced), (Ok(Merged::Written), Ok(Merged::Replaced)));
        assert_eq!(refused, Err(format!("restore_path_refused: {too_long}")));
        assert_eq!(in_folder, Ok(Merged::Written));
        // Nothing that fits is refused: the longest name's temporary name takes all of Windows' 255 units.
        let temp = temp_for(Path::new(&longest)).to_string_lossy().encode_utf16().count();
        assert_eq!(temp, 255);
    }

    /// A deep file whose Windows path is longer than 260 characters is restored like any other:
    /// the rename into place takes the long form too.
    #[test]
    fn a_file_deeper_than_the_old_path_limit_is_restored() {
        let root = temp_dir("long");
        let deep: Vec<String> = (0..12).map(|i| format!("folder-{i:02}-{}", "x".repeat(20))).collect();
        let rel = format!("{}/report.txt", deep.join("/"));
        assert!(root.join(&rel).as_os_str().len() > 300);
        let merged = merge_file(&root, &rel, &mut &b"deep"[..], 0);
        let again = replace_file(&root, &rel, &mut &b"other"[..], 0);
        let body = std::fs::read(root.join(&rel));
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(merged, Ok(Merged::Written));
        assert_eq!(again, Ok(Merged::Replaced));
        assert_eq!(body.unwrap(), b"other");
    }

    #[test]
    fn photos_are_restored_only_when_asked_into_the_configured_folder() {
        let (paths, file) = setup("photos", &[]);
        write_backup(&file, &[app("nextcloud", "git-ph", false, &[])], None, &[("2026/a.jpg", b"aaa"), ("b.jpg", b"bbb")]);
        std::fs::create_dir_all(&paths.photos).unwrap();
        std::fs::write(paths.photos.join("b.jpg"), b"changed").unwrap();
        let (host, target) = (FakeHost::default(), FakeTarget::default());
        let skipped = restore(&paths, &host, &target, &request(&file, &["nextcloud"], false, false)).unwrap();
        let before = names_in(&paths.photos);
        let done = restore(&paths, &host, &target, &request(&file, &[], false, true)).unwrap();
        let a = std::fs::read(paths.photos.join("2026").join("a.jpg")).unwrap();
        let after = names_in(&paths.photos);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!((skipped.libraries.get("photos"), before), (None, vec!["b.jpg".to_string()]));
        assert_eq!(done.libraries.get("photos"), Some(&FolderResult { written: 1, identical: 0, kept_both: 1, replaced: 0, failed: 0, error: None, incomplete: 0, unfinished: false }));
        assert_eq!(a, b"aaa");
        assert_eq!(after, ["2026", "b (restored).jpg", "b.jpg"]);
    }

    /// A restored file keeps the time it had when it was backed up (the archive's), not the time
    /// of the restore: the photo library sorts by it. Kept-both and replaced copies too; a file
    /// left alone keeps its own.
    #[test]
    fn restored_files_keep_their_backed_up_time() {
        let (paths, file) = setup("photos-time", &[]);
        // `write_backup` stamps every file with second 1 of 1970.
        write_backup(&file, &[], None, &[("a.jpg", b"aaa"), ("b.jpg", b"bbb"), ("c.jpg", b"ccc")]);
        std::fs::create_dir_all(&paths.photos).unwrap();
        std::fs::write(paths.photos.join("b.jpg"), b"other").unwrap();
        std::fs::write(paths.photos.join("c.jpg"), b"ccc").unwrap();
        let today = std::fs::metadata(paths.photos.join("c.jpg")).unwrap().modified().unwrap();
        restore(&paths, &FakeHost::default(), &FakeTarget::default(), &request(&file, &[], false, true)).unwrap();
        let time = |n: &str| std::fs::metadata(paths.photos.join(n)).unwrap().modified().unwrap();
        let (a, b2, b, c) = (time("a.jpg"), time("b (restored).jpg"), time("b.jpg"), time("c.jpg"));
        let _ = std::fs::remove_dir_all(&paths.home);
        let backed_up = std::time::UNIX_EPOCH + Duration::from_secs(1);
        assert_eq!((a, b2), (backed_up, backed_up));
        assert_ne!(b, backed_up, "the file that was here keeps its time");
        assert_eq!(c, today, "an identical file is left alone");
    }

    /// Audit X6: a backed-up time that cannot be set (a FAT drive refuses one before 1980, a share
    /// refuses the attribute) leaves the file with the time of writing; the file is still restored,
    /// on each path that sets a time (new, kept both, replaced).
    #[test]
    fn a_time_that_cannot_be_set_does_not_cost_the_file() {
        let root = std::env::temp_dir().join(format!("konak-mtime-fault-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("kept.txt"), b"other").unwrap();
        std::fs::write(root.join("replaced.txt"), b"other").unwrap();
        MTIME_FAULT.set(true);
        let new = merge_file(&root, "new.txt", &mut &b"new"[..], 5);
        let kept = merge_file(&root, "kept.txt", &mut &b"kept"[..], 5);
        let replaced = replace_file(&root, "replaced.txt", &mut &b"replaced"[..], 5);
        MTIME_FAULT.set(false);
        let read = |n: &str| std::fs::read(root.join(n)).ok();
        let got = (read("new.txt"), read("kept (restored).txt"), read("replaced.txt"));
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!((new, kept, replaced), (Ok(Merged::Written), Ok(Merged::KeptBoth), Ok(Merged::Replaced)));
        assert_eq!(got, (Some(b"new".to_vec()), Some(b"kept".to_vec()), Some(b"replaced".to_vec())));
    }

    /// Audit X11 (39.7 pin): the replace path gives the backed-up file its time too; the file it
    /// set aside keeps its own.
    #[test]
    fn a_replaced_file_keeps_its_backed_up_time() {
        let root = std::env::temp_dir().join(format!("konak-mtime-replace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.txt"), b"other").unwrap();
        let before = std::fs::metadata(root.join("a.txt")).unwrap().modified().unwrap();
        let r = replace_file(&root, "a.txt", &mut &b"backed up"[..], 1);
        let time = |n: &str| std::fs::metadata(root.join(n)).unwrap().modified().unwrap();
        let (a, aside) = (time("a.txt"), time("a (before restore).txt"));
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(r, Ok(Merged::Replaced));
        assert_eq!(a, std::time::UNIX_EPOCH + Duration::from_secs(1));
        assert_eq!(aside, before, "the file set aside keeps its own time");
    }

    /// A file the backup flagged as changed while it was read (`checksums.json`'s `skipped`: it
    /// shrank and was padded, or grew and only its start is in the file) is restored, but counted
    /// and noted as possibly incomplete instead of passing for a whole file.
    #[test]
    fn a_file_the_backup_flagged_as_changing_is_reported_incomplete() {
        let (paths, file) = setup("photos-changed", &[]);
        let m = Manifest {
            format: fmt::FORMAT,
            konak_version: "0.1.0".into(),
            install_id: None,
            own_proof: None,
            created_unix: 1,
            apps: vec![],
            libraries: BTreeMap::from([("photos".to_string(), 7)]),
            content: BTreeMap::new(),
            konak_files: vec!["state.json".into(), "settings.json".into()],
        };
        let out = io::BufWriter::new(std::fs::File::create(&file).unwrap());
        let mut w = fmt::Writer::new(out, &pw("the backup password"), &m, TEST_LOG_N).unwrap();
        w.add_bytes("konak/state.json", b"{}", 0o600, 1).unwrap();
        w.add_bytes("konak/settings.json", b"{}", 0o600, 1).unwrap();
        assert!(w.add_reader("photos/whole.jpg", 3, &b"abc"[..], 0o644, 1).unwrap());
        // It shrank from 4 bytes to 2 while it was read: padded, and listed as skipped.
        assert!(!w.add_reader("photos/2026/shrank.jpg", 4, &b"ab"[..], 0o644, 1).unwrap());
        let (mut f, _) = w.finish(1).unwrap();
        f.flush().unwrap();
        drop(f);
        let summary = restore(&paths, &FakeHost::default(), &FakeTarget::default(), &request(&file, &[], false, true)).unwrap();
        let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
        let written = paths.photos.join("2026").join("shrank.jpg").is_file();
        let _ = std::fs::remove_dir_all(&paths.home);
        let r = summary.libraries.get("photos").cloned().unwrap_or_default();
        assert_eq!((r.written, r.incomplete), (2, 1), "{r:?}");
        assert!(written);
        assert!(summary.notes.contains(&"restore_files_incomplete"), "{:?}", summary.notes);
        assert!(log.contains("2026/shrank.jpg"), "{log}");
    }

    /// The temporary files a restore that ended in the middle left in a folder it writes to are
    /// removed by the next restore of that folder; other files are not touched.
    #[test]
    fn a_restore_sweeps_the_temporary_files_an_earlier_one_left() {
        let (paths, file) = setup("photos-sweep", &[]);
        write_backup(&file, &[], None, &[("a.jpg", b"aaa")]);
        let sub = paths.photos.join("2026");
        std::fs::create_dir_all(&sub).unwrap();
        let stale = [paths.photos.join(".a.jpg.4242.konak-restore.partial"), sub.join(".b c.jpg.7.konak-restore.partial")];
        let kept = [sub.join("b.jpg"), sub.join(".b.jpg.x7.konak-restore.partial"), sub.join("a.konak-restore.partial")];
        for f in stale.iter().chain(&kept) {
            std::fs::write(f, b"x").unwrap();
        }
        restore(&paths, &FakeHost::default(), &FakeTarget::default(), &request(&file, &[], false, true)).unwrap();
        let (gone, left) = (stale.iter().all(|f| !f.exists()), kept.iter().all(|f| f.exists()));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(gone && left, "gone {gone}, left {left}");
    }

    /// A restore request never shows its password, in a log line or a panic message.
    #[test]
    fn a_request_does_not_show_its_password() {
        let req = Request { password: "hunter22-the-password".to_string().into(), ..Request::default() };
        let shown = format!("{req:?}");
        assert!(!shown.contains("hunter22"), "{shown}");
    }

    /// install.log says where a library's files go and how its step ended.
    #[test]
    fn a_library_step_has_its_log_lines() {
        let (paths, file) = setup("photos-log", &[]);
        write_backup(&file, &[], None, &[("2026/a.jpg", b"aaa"), ("b.jpg", b"bbb")]);
        restore(&paths, &FakeHost::default(), &FakeTarget::default(), &request(&file, &[], false, true)).unwrap();
        let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(log.contains(&format!("restore photos: restoring files into {}", paths.photos.display())), "{log}");
        assert!(log.contains("restore photos: 2 written, 0 identical, 0 kept both, 0 replaced, 0 failed"), "{log}");
    }

    /// Files Explorer acts on by itself when it shows a folder (folder settings, shortcuts and
    /// search links, which can name a network host and leak the user's sign-in to it) come back
    /// with `.disabled` added, and the summary says so; other files keep their names.
    #[test]
    fn explorer_active_files_are_restored_disabled() {
        let (paths, file) = setup("photos-shell", &[]);
        let files: [(&str, &[u8]); 7] = [
            ("desktop.ini", b"[.ShellClassInfo]"),
            ("2026/Desktop.INI", b"i"),
            ("2026/Trip.LNK", b"l"),
            ("x.url", b"u"),
            ("y.scf", b"s"),
            ("z.library-ms", b"m"),
            ("ok.jpg", b"j"),
        ];
        write_backup(&file, &[app("nextcloud", "git-ph", false, &[])], None, &files);
        let (host, target) = (FakeHost::default(), FakeTarget::default());
        let done = restore(&paths, &host, &target, &request(&file, &[], false, true)).unwrap();
        let (top, sub) = (names_in(&paths.photos), names_in(&paths.photos.join("2026")));
        let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(top, ["2026", "desktop.ini.disabled", "ok.jpg", "x.url.disabled", "y.scf.disabled", "z.library-ms.disabled"]);
        assert_eq!(sub, ["Desktop.INI.disabled", "Trip.LNK.disabled"]);
        assert_eq!(done.libraries.get("photos").map(|f| f.written), Some(7));
        assert_eq!(done.notes.iter().filter(|n| **n == "restore_shell_files_disabled").count(), 1, "{:?}", done.notes);
        // One line for the restore, with the count, not one per file.
        let lines: Vec<&str> = log.lines().filter(|l| l.contains(".disabled")).collect();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains(" 6 "), "{lines:?}");
        // Every format Explorer reads by itself, whatever the case; look-alikes keep their names.
        for name in ["a.searchConnector-ms", "b.theme", "c.themepack", "d.deskthemepack", "e.website", "f.search-ms", "G.THEME", "h.pif", "i.appref-ms"] {
            assert_eq!(disarmed(&format!("x/{name}")), Some(format!("x/{name}.disabled")), "{name}");
        }
        for name in ["theme.jpg", "a.lnk.txt", "desktop.ini.bak", "website.html", "notes.url.md"] {
            assert_eq!(disarmed(name), None, "{name}");
        }
    }

    /// A library file Explorer acts on that is already here under its own name with the same
    /// content is left as it is (identical), not written again beside it as `.disabled`; one with
    /// other content still comes back disabled.
    #[test]
    fn an_explorer_file_already_here_unchanged_is_not_written_again() {
        let (paths, file) = setup("photos-shell-twin", &[]);
        write_backup(&file, &[app("nextcloud", "git-ph", false, &[])], None, &[("same.lnk", b"same"), ("other.lnk", b"backup")]);
        std::fs::create_dir_all(&paths.photos).unwrap();
        std::fs::write(paths.photos.join("same.lnk"), b"same").unwrap();
        std::fs::write(paths.photos.join("other.lnk"), b"edited here").unwrap();
        let (host, target) = (FakeHost::default(), FakeTarget::default());
        let first = restore(&paths, &host, &target, &request(&file, &[], false, true)).unwrap();
        let names = names_in(&paths.photos);
        let disabled = std::fs::read(paths.photos.join("other.lnk.disabled")).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(names, ["other.lnk", "other.lnk.disabled", "same.lnk"]);
        assert_eq!(disabled, b"backup");
        assert_eq!(first.libraries.get("photos"), Some(&FolderResult { written: 1, identical: 1, kept_both: 0, replaced: 0, failed: 0, error: None, incomplete: 0, unfinished: false }));
    }

    /// The note and the log speak of the files that came back disabled, not of ones that failed.
    #[test]
    fn a_disabled_file_that_failed_is_not_noted() {
        let (paths, file) = setup("photos-shell-failed", &[]);
        write_backup(&file, &[app("nextcloud", "git-ph", false, &[])], None, &[("2026/Trip.lnk", b"l")]);
        std::fs::create_dir_all(&paths.photos).unwrap();
        // A file where the folder should be: the entry cannot be written.
        std::fs::write(paths.photos.join("2026"), b"not a folder").unwrap();
        let (host, target) = (FakeHost::default(), FakeTarget::default());
        let r = restore(&paths, &host, &target, &request(&file, &[], false, true));
        let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&paths.home);
        let summary = match r {
            Ok(s) => s,
            Err(_) => host.events.borrow().last().and_then(|e| e.summary.clone()).unwrap(),
        };
        assert_eq!(summary.libraries.get("photos").map(|f| f.failed), Some(1));
        assert!(!summary.notes.contains(&"restore_shell_files_disabled"), "{:?}", summary.notes);
        assert!(!log.contains("is restored as"), "{log}");
    }

    /// An app's own files keep their names: the app's database tracks them by name (a rename would
    /// drop them, and their shares, on every synced device). The one exception is `desktop.ini`,
    /// which Explorer reads as soon as the folder is opened and which sync clients leave out anyway.
    #[test]
    fn an_apps_content_keeps_the_names_of_explorer_files() {
        crate::records::tests::no_sensitive_folders();
        let (paths, file) = setup("content-shell", &[]);
        let files: &[(&str, &[u8])] = &[("content/vaultwarden/FILES/desktop.ini", b"i"), ("content/vaultwarden/FILES/Desktop/Trip.lnk", b"l"), ("content/vaultwarden/FILES/a.txt", b"a")];
        write_backup_with_files(&paths, &file, &[app_with_content("vault-sh", false)], files);
        let req = Request { content: vec!["vaultwarden".into()], ..request(&file, &[], false, false) };
        let summary = restore(&paths, &FakeHost::default(), &FakeTarget::default(), &req).unwrap();
        let rec: InstallRecord = serde_json::from_value(app_with_content("vault-sh", false).record.unwrap()).unwrap();
        let here = PathBuf::from(&records::local_storage_paths(&paths, &rec.definition)["FILES"]);
        let (top, sub) = (names_in(&here), names_in(&here.join("Desktop")));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(top, ["Desktop", "a.txt", "desktop.ini.disabled"]);
        assert_eq!(sub, ["Trip.lnk"]);
        assert!(summary.notes.contains(&"restore_shell_files_disabled"), "{:?}", summary.notes);
    }

    /// The bytes estimate of a manifest that names absurd sizes does not overflow (only progress
    /// uses it; the checked sizes come from the verified checksums).
    #[test]
    fn absurd_manifest_sizes_do_not_overflow() {
        let (paths, file) = setup("absurd-sizes", &[]);
        let mut a = app("nextcloud", "git-big", false, &[]);
        a.size_bytes = u64::MAX;
        write_backup(&file, &[a], None, &[("a.jpg", b"a")]);
        let r = restore(&paths, &FakeHost::default(), &FakeTarget::default(), &request(&file, &[], false, true));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.map(|s| s.libraries.get("photos").map(|f| f.written)), Ok(Some(1)));
    }

    /// An app with user files of its own runs its `after_state_rewind` whenever its state comes
    /// back (with or without its files: a rescan is idempotent), once it is up and before it is
    /// reachable. A failure or a timeout is a note, not a failed restore. An app restored stopped
    /// is listed in `rewind` for its next start.
    #[test]
    fn restore_state_without_content_runs_after_state_rewind() {
        let case = |tag: &str, files: &[(&str, &[u8])], content: bool, stopped: bool, rewind_error: Option<&str>| {
            let (paths, file) = setup(&format!("rewind-{tag}"), &[]);
            write_backup_with_files(&paths, &file, &[app_with_content("vault-rw", stopped)], files);
            let host = FakeHost::default();
            let target = FakeTarget { rewind_error: rewind_error.map(String::from), ..Default::default() };
            let req = Request { content: if content { vec!["vaultwarden".into()] } else { vec![] }, ..request(&file, &["vaultwarden"], false, false) };
            let summary = restore(&paths, &host, &target, &req).unwrap();
            let state = State::load(&paths);
            let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
            let _ = std::fs::remove_dir_all(&paths.home);
            assert_eq!((summary.restored.len(), summary.failed.len(), state.apps.len()), (1, 0, 1), "{tag}: {summary:?}");
            let calls: Vec<String> = target.calls.borrow().iter().filter(|c| c.starts_with("up ") || c.starts_with("rewind ")).cloned().collect();
            (calls, summary.notes, state.rewind, log)
        };
        let up = "up vaultwarden vault-rw claimed=true up=true".to_string();
        let rewind = "rewind vaultwarden occ files:scan --all".to_string();
        let doc: &[(&str, &[u8])] = &[("content/vaultwarden/FILES/doc.txt", b"doc")];
        let (calls, notes, pending, log) = case("none-in-backup", &[], false, false, None);
        assert_eq!((calls, notes, pending), (vec![up.clone(), rewind.clone()], vec![], vec![]), "after the app is up");
        assert!(log.contains("after_state_rewind done"), "the result is logged: {log}");
        for (tag, content) in [("not-chosen", false), ("with-content", true)] {
            let (calls, notes, _, _) = case(tag, doc, content, false, None);
            assert_eq!((calls, notes), (vec![up.clone(), rewind.clone()], vec![]), "{tag}");
        }
        let (calls, notes, _, _) = case("hook-fails", &[], false, false, Some("occ: database locked"));
        assert_eq!((calls, notes), (vec![up.clone(), rewind.clone()], vec!["restore_after_state_rewind_failed"]), "a note, not a failed restore");
        let (_, notes, _, log) = case("hook-times-out", &[], false, false, Some("hook_timeout: the hook of vaultwarden: hook timed out after 1800 seconds"));
        assert_eq!(notes, ["restore_after_state_rewind_timed_out"]);
        assert!(log.contains("timed out"), "{log}");
        let (calls, notes, pending, _) = case("stopped", &[], false, true, None);
        assert_eq!(calls, ["up vaultwarden vault-rw claimed=true up=false"]);
        assert_eq!((notes, pending), (vec!["restore_after_state_rewind_pending"], vec!["vaultwarden".to_string()]), "run at its next start");
    }

    /// An app without user files of its own runs no hook, even with one declared.
    #[test]
    fn an_app_without_user_files_runs_no_rewind_hook() {
        let (paths, file) = setup("rewind-none", &[]);
        let mut rec = foreign_record();
        rec.definition.definition_mut().after_state_rewind = Some("true".into());
        let mut a = app("vaultwarden", "vault-n", false, &[]);
        a.record = Some(serde_json::to_value(&rec).unwrap());
        write_own_backup(&paths, &file, &[a]);
        let target = FakeTarget::default();
        let summary = restore(&paths, &FakeHost::default(), &target, &request(&file, &["vaultwarden"], false, false)).unwrap();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(summary.restored.len(), 1);
        assert!(!target.calls.borrow().iter().any(|c| c.starts_with("rewind")), "{:?}", target.calls.borrow());
    }

    /// An app's content goes into this PC's content folder of that app (its record here, else the
    /// default), never the backup's: merged by default; with Replace the backed-up file takes the
    /// path and the one here is kept beside it. Nothing is deleted either way.
    #[test]
    fn content_is_merged_or_replaced_in_this_pcs_folder() {
        // Its kept folder lies in the temp folder (the local app data): not the rule tested here.
        crate::records::tests::no_sensitive_folders();
        let files: &[(&str, &[u8])] = &[("content/vaultwarden/FILES/a.txt", b"backup"), ("content/vaultwarden/FILES/b.txt", b"same"), ("content/vaultwarden/FILES/sub/c.txt", b"new")];
        let run = |tag: &str, replace: bool| {
            let (paths, file) = setup(&format!("content-{tag}"), &[]);
            let here = paths.home.join("Here");
            std::fs::create_dir_all(&here).unwrap();
            std::fs::write(here.join("a.txt"), b"mine").unwrap();
            std::fs::write(here.join("b.txt"), b"same").unwrap();
            std::fs::write(here.join("only-here.txt"), b"x").unwrap();
            let mut rec: InstallRecord = serde_json::from_value(app_with_content("vault-c", false).record.unwrap()).unwrap();
            rec.storage_paths.insert("FILES".into(), here.to_string_lossy().into_owned());
            crate::records::save(&paths, &rec).unwrap();
            write_backup_with_files(&paths, &file, &[app_with_content("vault-c", false)], files);
            let req = Request { content: vec!["vaultwarden".into()], replace_content: if replace { vec!["vaultwarden".into()] } else { vec![] }, ..request(&file, &[], false, false) };
            let (host, target) = (FakeHost::default(), FakeTarget::default());
            let summary = restore(&paths, &host, &target, &req).unwrap();
            let read = |n: &str| std::fs::read_to_string(here.join(n)).unwrap_or_default();
            let got = (names_in(&here), read("a.txt"), read("a (restored).txt"), read("a (before restore).txt"), read("sub/c.txt"));
            let default_made = paths.data.exists();
            let steps: Vec<&str> = host.events.borrow().iter().map(|e| e.step).collect();
            let _ = std::fs::remove_dir_all(&paths.home);
            assert!(!default_made, "{tag}: the default folder is not used when the record names one");
            assert!(steps.contains(&"restore_content"), "{tag}: {steps:?}");
            assert!(target.calls.borrow().is_empty(), "{tag}: no app touched: {:?}", target.calls.borrow());
            (summary.content.get("vaultwarden").cloned(), got)
        };
        let (merged, (names, a, restored, before, c)) = run("merge", false);
        assert_eq!(merged, Some(FolderResult { written: 1, identical: 1, kept_both: 1, replaced: 0, failed: 0, error: None, incomplete: 0, unfinished: false }));
        assert_eq!(names, ["a (restored).txt", "a.txt", "b.txt", "only-here.txt", "sub"]);
        assert_eq!((a.as_str(), restored.as_str(), before.as_str(), c.as_str()), ("mine", "backup", "", "new"));
        let (replaced, (names, a, restored, before, c)) = run("replace", true);
        assert_eq!(replaced, Some(FolderResult { written: 1, identical: 1, kept_both: 0, replaced: 1, failed: 0, error: None, incomplete: 0, unfinished: false }));
        assert_eq!(names, ["a (before restore).txt", "a.txt", "b.txt", "only-here.txt", "sub"]);
        assert_eq!((a.as_str(), restored.as_str(), before.as_str(), c.as_str()), ("backup", "", "mine", "new"));
    }

    /// A folder outside the Konak home of a test (a content folder may not share files with it).
    fn chosen_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("konak-restore-chosen-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn choice(id: &str, var: &str, folder: &Path) -> BTreeMap<String, BTreeMap<String, String>> {
        [(id.to_string(), [(var.to_string(), folder.to_string_lossy().into_owned())].into_iter().collect())].into_iter().collect()
    }

    /// An app new to this PC restored with a folder chosen for its content: its record saves that
    /// folder, and its user files go there; the default folder is not made.
    #[test]
    fn a_new_app_is_restored_into_its_chosen_folder() {
        crate::records::tests::no_sensitive_folders();
        let (paths, file) = setup("chosen-new", &[]);
        let chosen = chosen_dir("new").join("Restored");
        write_backup_with_files(&paths, &file, &[app_with_content("vault-ch", false)], &[("content/vaultwarden/FILES/a.txt", b"backup")]);
        let req = Request { content: vec!["vaultwarden".into()], content_folders: choice("vaultwarden", "FILES", &chosen), ..request(&file, &["vaultwarden"], false, false) };
        let (host, target) = (FakeHost::default(), FakeTarget::default());
        let summary = restore(&paths, &host, &target, &req).unwrap();
        let saved = crate::records::load(&paths, "vaultwarden");
        let restored = std::fs::read_to_string(chosen.join("a.txt")).unwrap_or_default();
        let default_made = paths.data.exists();
        let up_folders = target.up_folders.borrow().clone();
        let _ = std::fs::remove_dir_all(&paths.home);
        let _ = std::fs::remove_dir_all(chosen.parent().unwrap());
        assert_eq!(summary.restored.len(), 1, "{summary:?}");
        let Ok(crate::records::Loaded::Known(saved)) = saved else { panic!("{saved:?}") };
        assert_eq!(saved.storage_paths, [("FILES".to_string(), chosen.to_string_lossy().into_owned())].into_iter().collect());
        assert_eq!(restored, "backup");
        assert!(!default_made, "the default folder is not used");
        // The app's mounts are written from the chosen folder (`apps::render_restored`).
        assert_eq!(up_folders, [("vaultwarden".to_string(), choice("vaultwarden", "FILES", &chosen)["vaultwarden"].clone())]);
    }

    /// The files of an app new to this PC restored without the app go to its default folder (the
    /// one its install will suggest): a folder passed for it is not used.
    #[test]
    fn files_restored_without_their_app_go_to_the_default_folder() {
        crate::records::tests::no_sensitive_folders();
        let (paths, file) = setup("chosen-files-only", &[]);
        let chosen = chosen_dir("files-only").join("Restored");
        write_backup_with_files(&paths, &file, &[app_with_content("vault-fo", false)], &[("content/vaultwarden/FILES/a.txt", b"backup")]);
        let req = Request { content: vec!["vaultwarden".into()], content_folders: choice("vaultwarden", "FILES", &chosen), ..request(&file, &[], false, false) };
        let (host, target) = (FakeHost::default(), FakeTarget::default());
        let summary = restore(&paths, &host, &target, &req).unwrap();
        let rec: InstallRecord = serde_json::from_value(app_with_content("vault-fo", false).record.unwrap()).unwrap();
        let default = paths.data.join(rec.definition.default_name());
        let got = (std::fs::read_to_string(default.join("a.txt")).unwrap_or_default(), chosen.exists());
        let _ = std::fs::remove_dir_all(&paths.home);
        let _ = std::fs::remove_dir_all(chosen.parent().unwrap());
        assert_eq!(summary.content.get("vaultwarden").map(|f| f.written), Some(1), "{summary:?}");
        assert_eq!(got, ("backup".to_string(), false));
    }

    /// The restore's hold on a chosen folder never collides with an install of the same app: an
    /// install of that app choosing the folder before the app's turn is refused, and the restore's
    /// hold is still there afterwards.
    #[test]
    fn an_install_of_the_same_app_cannot_take_or_drop_the_restores_hold() {
        crate::records::tests::no_sensitive_folders();
        let (paths, file) = setup("chosen-same-app", &[]);
        let chosen = chosen_dir("same-app").join("Restored");
        write_backup_with_files(&paths, &file, &[app_with_content("vault-s", false)], &[("content/vaultwarden/FILES/a.txt", b"backup")]);
        let req = Request { content: vec!["vaultwarden".into()], content_folders: choice("vaultwarden", "FILES", &chosen), ..request(&file, &["vaultwarden"], false, false) };
        let def: AppDef = serde_json::from_value::<InstallRecord>(app_with_content("vault-s", false).record.unwrap()).unwrap().definition;
        let theirs: BTreeMap<String, String> = [("FILES".to_string(), chosen.to_string_lossy().into_owned())].into_iter().collect();
        let mut rec = crate::records::from_catalog(&def);
        rec.storage_paths = theirs.clone();
        let during = Rc::new(RefCell::new(vec![]));
        let (seen, p, d, t, r) = (during.clone(), paths.clone(), def.clone(), theirs.clone(), rec.clone());
        let host = FakeHost {
            on_progress: Some(Box::new(move |e: &Progress| {
                if e.step == CONTENT {
                    // An install of the same app, then a second one: the first's claim (and its drop)
                    // must not have replaced or removed the restore's hold.
                    let first = apps::claim_folders(&p, &d, &t, &r).map(|_| ());
                    let second = apps::claim_folders(&p, &d, &t, &r).map(|_| ());
                    seen.borrow_mut().push((first, second));
                }
            })),
            ..FakeHost::default()
        };
        let target = FakeTarget::default();
        let summary = restore(&paths, &host, &target, &req).unwrap();
        let _ = std::fs::remove_dir_all(&paths.home);
        let _ = std::fs::remove_dir_all(chosen.parent().unwrap());
        assert_eq!(summary.restored.len(), 1, "{summary:?}");
        let during = during.borrow().clone();
        assert!(!during.is_empty());
        let conflict = |r: &Result<(), String>| r.as_ref().is_err_and(|e| e.starts_with("install_folder_conflict: "));
        assert!(during.iter().all(|(a, b)| conflict(a) && conflict(b)), "{during:?}");
    }

    /// An app with data a removal kept whose folder now holds Windows or app secrets is refused at
    /// the check, restored with Replace or only its files, before anything changes: its files are
    /// never written there and it is never mounted there.
    #[test]
    fn a_kept_app_whose_folder_holds_secrets_is_refused() {
        let run = |tag: &str, with_app: bool| {
            let (paths, file) = setup(&format!("kept-sensitive-{tag}"), &[]);
            let base = chosen_dir(&format!("kept-sensitive-{tag}"));
            let ssh = base.join("Users").join("me").join(".ssh");
            let mut rec: InstallRecord = serde_json::from_value(app_with_content("vault-ks", false).record.unwrap()).unwrap();
            rec.storage_paths.insert("FILES".into(), ssh.to_string_lossy().into_owned());
            crate::records::save(&paths, &rec).unwrap();
            write_backup_with_files(&paths, &file, &[app_with_content("vault-ks", false)], &[("content/vaultwarden/FILES/a.txt", b"backup")]);
            let apps: &[&str] = if with_app { &["vaultwarden"] } else { &[] };
            let req = Request { content: vec!["vaultwarden".into()], replace: vec!["vaultwarden".into()], ..request(&file, apps, false, false) };
            crate::records::set_sensitive_places(crate::records::tests::fake_windows(&base));
            let (host, target) = (FakeHost::default(), FakeTarget::default());
            let result = restore(&paths, &host, &target, &req).map(|_| ()).map_err(|f| (f.step, f.error));
            let calls: Vec<String> = target.calls.borrow().iter().filter(|c| !c.starts_with("probe ")).cloned().collect();
            let written = ssh.exists();
            let summary = host.events.borrow().last().and_then(|e| e.summary.clone()).unwrap_or_default();
            let _ = std::fs::remove_dir_all(&paths.home);
            let _ = std::fs::remove_dir_all(&base);
            assert_eq!(result, Err((CHECK, "install_folder_sensitive".to_string())), "{tag}");
            let failed: Vec<(String, String)> = summary.failed.iter().map(|f| (f.id.clone(), f.error.clone())).collect();
            assert_eq!(failed, [("vaultwarden".to_string(), format!("install_folder_sensitive: {}", ssh.display()))], "{tag}");
            assert!(calls.is_empty() && !written, "{tag}: nothing touched: {calls:?}");
        };
        run("app", true);
        run("files", false);
    }

    /// While a restore runs, the apps it brings back (itself or their files) are named, so an
    /// install of one is refused (`apps::install`); afterwards none is.
    #[test]
    fn a_running_restore_names_its_apps() {
        crate::records::tests::no_sensitive_folders();
        let (paths, file) = setup("restoring-apps", &[]);
        write_backup_with_files(&paths, &file, &[app_with_content("vault-ra", false)], &[("content/vaultwarden/FILES/a.txt", b"backup")]);
        let req = Request { content: vec!["vaultwarden".into()], ..request(&file, &["vaultwarden"], false, false) };
        let during = Rc::new(RefCell::new(vec![]));
        let (seen, p) = (during.clone(), paths.clone());
        let host = FakeHost { on_progress: Some(Box::new(move |_: &Progress| seen.borrow_mut().push((restoring_app(&p, "vaultwarden"), restoring_app(&p, "nextcloud"))))), ..FakeHost::default() };
        let target = FakeTarget::default();
        restore(&paths, &host, &target, &req).unwrap();
        let after = restoring_app(&paths, "vaultwarden");
        let _ = std::fs::remove_dir_all(&paths.home);
        let during = during.borrow().clone();
        assert!(!during.is_empty() && during.iter().all(|d| *d == (true, false)), "{during:?}");
        assert!(!after);
    }

    /// A chosen folder is held from the restore's check to its end, as a running install's folders
    /// are: an install started meanwhile (here while the user files are written) cannot take it.
    /// Afterwards the app's record holds it.
    #[test]
    fn a_chosen_folder_is_held_for_the_whole_restore() {
        crate::records::tests::no_sensitive_folders();
        let (paths, file) = setup("chosen-held", &[]);
        let chosen = chosen_dir("held").join("Restored");
        write_backup_with_files(&paths, &file, &[app_with_content("vault-h", false)], &[("content/vaultwarden/FILES/a.txt", b"backup")]);
        let req = Request { content: vec!["vaultwarden".into()], content_folders: choice("vaultwarden", "FILES", &chosen), ..request(&file, &["vaultwarden"], false, false) };
        let other = catalog::get("nextcloud").unwrap().clone();
        let theirs: BTreeMap<String, String> = [("NC_FILES".to_string(), chosen.to_string_lossy().into_owned())].into_iter().collect();
        let mut rec = crate::records::from_catalog(&other);
        rec.storage_paths = theirs.clone();
        let during = Rc::new(RefCell::new(vec![]));
        let (seen, p, o, t, r) = (during.clone(), paths.clone(), other.clone(), theirs.clone(), rec.clone());
        let host = FakeHost {
            on_progress: Some(Box::new(move |e: &Progress| {
                if [CONTENT, APP].contains(&e.step) {
                    seen.borrow_mut().push((e.step, apps::claim_folders(&p, &o, &t, &r).map(|_| ())));
                }
            })),
            ..FakeHost::default()
        };
        let target = FakeTarget::default();
        let summary = restore(&paths, &host, &target, &req).unwrap();
        let after = apps::claim_folders(&paths, &other, &theirs, &rec).map(|_| ());
        let _ = std::fs::remove_dir_all(&paths.home);
        let _ = std::fs::remove_dir_all(chosen.parent().unwrap());
        assert_eq!(summary.restored.len(), 1, "{summary:?}");
        let during = during.borrow().clone();
        let steps: Vec<&str> = during.iter().map(|(s, _)| *s).collect();
        assert!(steps.contains(&CONTENT) && steps.contains(&APP), "{steps:?}");
        assert!(during.iter().all(|(_, r)| r.as_ref().is_err_and(|e| e.starts_with("install_folder_conflict: "))), "{during:?}");
        assert!(after.is_err_and(|e| e.starts_with("install_folder_conflict: ")), "the saved record holds it now");
    }

    /// A chosen folder that fails the install's checks refuses that app before anything changes:
    /// one that holds Windows or app secrets, one that shares files with a library, and two apps
    /// of one restore on one folder.
    #[test]
    fn a_chosen_folder_that_fails_the_checks_refuses_the_app_before_anything_changes() {
        let run = |tag: &str, apps: &[&str], content_folders: BTreeMap<String, BTreeMap<String, String>>, files: &[(&str, &[u8])]| {
            let (paths, file) = setup(&format!("chosen-{tag}"), &[]);
            let backed_up: Vec<AppManifest> = apps.iter().map(|a| if *a == "vaultwarden" { app_with_content("vault-bad", false) } else { app(a, a, false, &[]) }).collect();
            write_backup_with_files(&paths, &file, &backed_up, files);
            let req = Request { content: apps.iter().map(|a| a.to_string()).collect(), content_folders, ..request(&file, apps, false, false) };
            let (host, target) = (FakeHost::default(), FakeTarget::default());
            let result = restore(&paths, &host, &target, &req);
            let saved = apps.iter().any(|a| matches!(crate::records::load(&paths, a), Ok(crate::records::Loaded::Known(_))));
            let photos = paths.photos.clone();
            let _ = std::fs::remove_dir_all(&paths.home);
            // A probe only reads.
            let calls: Vec<String> = target.calls.borrow().iter().filter(|c| !c.starts_with("probe ")).cloned().collect();
            assert!(calls.is_empty(), "{tag}: nothing touched: {calls:?}");
            assert!(!saved, "{tag}: no record saved");
            let summary = host.events.borrow().last().and_then(|e| e.summary.clone()).unwrap_or_default();
            let failed: Vec<(String, String)> = summary.failed.iter().map(|f| (f.id.clone(), f.error.clone())).collect();
            (result.map(|_| ()).map_err(|f| (f.step, f.error)), failed, photos)
        };
        let vw: &[(&str, &[u8])] = &[("content/vaultwarden/FILES/a.txt", b"a")];

        let base = chosen_dir("sensitive");
        crate::records::set_sensitive_places(crate::records::tests::fake_windows(&base));
        let ssh = base.join("Users").join("me").join(".ssh");
        let (result, failed, _) = run("sensitive", &["vaultwarden"], choice("vaultwarden", "FILES", &ssh), vw);
        let want = format!("install_folder_sensitive: {}", ssh.display());
        // The run's error is the code; the summary names the folder.
        assert_eq!(result, Err((CHECK, "install_folder_sensitive".to_string())));
        assert_eq!(failed, [("vaultwarden".to_string(), want)]);

        crate::records::tests::no_sensitive_folders();
        // The Photos folder of the test's Konak home (`setup` makes the same one again).
        let in_photos = crate::settings::tests::temp_paths("restore-chosen-library").photos.join("vault");
        let (result, failed, photos) = run("library", &["vaultwarden"], choice("vaultwarden", "FILES", &in_photos), vw);
        assert_eq!(photos.join("vault"), in_photos);
        assert_eq!(result, Err((CHECK, "install_folder_conflict".to_string())));
        assert_eq!(failed, [("vaultwarden".to_string(), format!("install_folder_conflict: {}", in_photos.display()))]);

        let shared = chosen_dir("shared").join("Files");
        let mut both = choice("vaultwarden", "FILES", &shared);
        both.extend(choice("nextcloud", "NC_FILES", &shared.join("inner")));
        let files: &[(&str, &[u8])] = &[("content/nextcloud/NC_FILES/n.txt", b"n"), ("content/vaultwarden/FILES/a.txt", b"a")];
        let (result, failed, _) = run("shared", &["nextcloud", "vaultwarden"], both, files);
        assert_eq!(result, Err((CHECK, "install_folder_conflict".to_string())));
        assert_eq!(failed, [("vaultwarden".to_string(), format!("install_folder_conflict: {}", shared.display()))], "the second app on the folder is refused");
        assert!(!shared.exists(), "no folder made");
    }

    /// An app with a record here (installed, restored with Replace; or removed with its data kept)
    /// keeps its own folders: a folder passed for it is not used.
    #[test]
    fn an_app_with_a_record_here_keeps_its_folder_whatever_is_passed() {
        crate::records::tests::no_sensitive_folders();
        let run = |tag: &str, installed: bool| {
            let (paths, file) = setup(&format!("chosen-{tag}"), if installed { &[("vaultwarden", "vault-k", false)] } else { &[] });
            let here = paths.home.join("Here");
            let mut rec: InstallRecord = serde_json::from_value(app_with_content("vault-k", false).record.unwrap()).unwrap();
            rec.storage_paths.insert("FILES".into(), here.to_string_lossy().into_owned());
            crate::records::save(&paths, &rec).unwrap();
            let elsewhere = chosen_dir(tag).join("Elsewhere");
            write_backup_with_files(&paths, &file, &[app_with_content("vault-k", false)], &[("content/vaultwarden/FILES/a.txt", b"backup")]);
            let req = Request { content: vec!["vaultwarden".into()], content_folders: choice("vaultwarden", "FILES", &elsewhere), ..request(&file, &["vaultwarden"], true, false) };
            let (host, target) = (FakeHost::default(), FakeTarget::default());
            let summary = restore(&paths, &host, &target, &req).unwrap();
            let saved = crate::records::load(&paths, "vaultwarden");
            let got = (std::fs::read_to_string(here.join("a.txt")).unwrap_or_default(), elsewhere.exists());
            let _ = std::fs::remove_dir_all(&paths.home);
            assert_eq!(summary.restored.len(), 1, "{tag}: {summary:?}");
            let Ok(crate::records::Loaded::Known(saved)) = saved else { panic!("{tag}: {saved:?}") };
            assert_eq!(saved.storage_paths["FILES"], here.to_string_lossy(), "{tag}");
            assert_eq!(got, ("backup".to_string(), false), "{tag}");
        };
        run("installed", true);
        run("kept", false);
    }

    /// What the restore dialog suggests for an app new to this PC: the backup's recorded folder when
    /// it is a folder here, else the default; an app with a record here is not offered a choice.
    #[test]
    fn suggested_folders_are_the_recorded_one_when_it_exists_here_else_the_default() {
        let (paths, _) = setup("suggested", &[]);
        let there = chosen_dir("suggested").join("Files");
        std::fs::create_dir_all(&there).unwrap();
        let with_folder = |name: &str, folder: &str| {
            let mut a = app_with_content(name, false);
            let mut rec: InstallRecord = serde_json::from_value(a.record.clone().unwrap()).unwrap();
            rec.storage_paths.insert("FILES".into(), folder.into());
            a.record = Some(serde_json::to_value(rec).unwrap());
            a
        };
        // This PC's own backup, so its record is used as it is.
        let m = |a: AppManifest| {
            let mut m = Manifest { format: fmt::FORMAT, konak_version: "0.1.0".into(), install_id: Some(crate::backup::install_id(&paths)), own_proof: None, created_unix: 1, apps: vec![a], libraries: BTreeMap::new(), content: BTreeMap::new(), konak_files: vec![] };
            m.own_proof = crate::backup::own_proof(&paths, &m);
            m
        };
        let exists = suggested_folders(&paths, &m(with_folder("v", &there.to_string_lossy())));
        let gone = suggested_folders(&paths, &m(with_folder("v", r"Q:\Not\Here")));
        let mut rec: InstallRecord = serde_json::from_value(app_with_content("v", false).record.unwrap()).unwrap();
        rec.storage_paths.insert("FILES".into(), there.to_string_lossy().into_owned());
        crate::records::save(&paths, &rec).unwrap();
        let has_record = suggested_folders(&paths, &m(with_folder("v", &there.to_string_lossy())));
        let default = paths.data.join(rec.definition.default_name()).to_string_lossy().into_owned();
        let _ = std::fs::remove_dir_all(&paths.home);
        let _ = std::fs::remove_dir_all(there.parent().unwrap());
        assert_eq!(exists, choice("vaultwarden", "FILES", &there));
        assert_eq!(gone, choice("vaultwarden", "FILES", Path::new(&default)));
        assert!(has_record.is_empty(), "{has_record:?}");
    }

    /// A backup made elsewhere does not choose where its app's files go on this PC: the dialog
    /// suggests the default, not the folder its record names (which could be any folder here, such
    /// as Documents, that the app would then run on with that backup's data).
    #[test]
    fn a_backup_made_elsewhere_suggests_the_default_folder() {
        let (paths, _) = setup("suggested-foreign", &[]);
        let there = chosen_dir("suggested-foreign").join("Files");
        std::fs::create_dir_all(&there).unwrap();
        let mut rec = crate::records::from_catalog(catalog::get("nextcloud").unwrap());
        let var = rec.definition.storage().iter().find(|(_, s)| matches!(s, catalog::Storage::Content { .. })).map(|(v, _)| v.clone()).unwrap();
        rec.storage_paths.insert(var.clone(), there.to_string_lossy().into_owned());
        let mut a = app("nextcloud", "cloud", false, &[]);
        a.record = Some(serde_json::to_value(&rec).unwrap());
        let m = Manifest { format: fmt::FORMAT, konak_version: "0.1.0".into(), install_id: None, own_proof: None, created_unix: 1, apps: vec![a], libraries: BTreeMap::new(), content: BTreeMap::new(), konak_files: vec![] };
        let got = suggested_folders(&paths, &m);
        let default = records::content_folders(&paths, &rec.definition, &BTreeMap::new());
        let _ = std::fs::remove_dir_all(&paths.home);
        let _ = std::fs::remove_dir_all(there.parent().unwrap());
        assert!(!default.is_empty());
        assert_eq!(got.get("nextcloud"), Some(&default), "not {}", there.display());
    }

    /// A file of format 1 (Photos and Media named in the manifest as `photos_bytes` / `media_bytes`)
    /// still brings Photos back.
    #[test]
    fn a_format_1_file_brings_photos_back() {
        let (paths, file) = setup("format-1", &[]);
        let v1 = br#"{"format":1,"konak_version":"0.1.0","install_id":null,"created_unix":1,"apps":[],"photos_bytes":3,"media_bytes":null,"konak_files":["state.json"]}"#;
        let out = io::BufWriter::new(std::fs::File::create(&file).unwrap());
        let mut w = fmt::Writer::with_manifest_json(out, &pw("the backup password"), v1, 1, TEST_LOG_N).unwrap();
        w.add_bytes("konak/state.json", b"{}", 0o600, 1).unwrap();
        w.add_reader("photos/2025/a.jpg", 3, &b"jpg"[..], 0o644, 1).unwrap();
        let (mut f, _) = w.finish(1).unwrap();
        f.flush().unwrap();
        // Closed first: a restore cannot hold a file another program still writes.
        drop(f);
        let summary = restore(&paths, &FakeHost::default(), &FakeTarget::default(), &request(&file, &[], false, true)).unwrap();
        let photo = std::fs::read(paths.photos.join("2025").join("a.jpg"));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(summary.libraries.get("photos").map(|r| r.written), Some(1), "{summary:?}");
        assert_eq!(photo.unwrap(), b"jpg");
    }

    #[test]
    fn the_ca_rule() {
        // (chosen, same, fresh)
        assert_eq!(ca_action(true, false, true), CaAction::Install);
        assert_eq!(ca_action(true, false, false), CaAction::Keep);
        assert_eq!(ca_action(true, true, true), CaAction::Nothing);
        assert_eq!(ca_action(false, false, true), CaAction::Nothing, "never without the user's choice");
        assert_eq!(ca_action(false, false, false), CaAction::Nothing);
    }

    #[test]
    fn the_ca_is_restored_only_when_chosen_on_an_empty_konak_and_only_a_konak_root() {
        let old = crate::ca::generate_root("Konak Test Old").unwrap();
        let here = crate::ca::generate_root("Konak Test Here").unwrap();
        // An unconstrained CA for its own key: what a hostile backup would carry.
        let hostile_key = rcgen::KeyPair::generate().unwrap();
        let mut p = rcgen::CertificateParams::default();
        p.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let hostile = (p.self_signed(&hostile_key).unwrap().pem(), hostile_key.serialize_pem());
        // (tag, apps installed, chosen, the backup's CA, notes, swapped)
        type Case<'a> = (&'a str, bool, bool, (&'a str, &'a str), &'a [&'a str], bool);
        let cases: [Case; 5] = [
            ("ca-keep", true, true, (&old.cert_pem, &old.key_pem), &["restore_ca_kept"], false),
            ("ca-fresh", false, true, (&old.cert_pem, &old.key_pem), &["restore_ca_restored"], true),
            ("ca-not-chosen", false, false, (&old.cert_pem, &old.key_pem), &[], false),
            ("ca-hostile", false, true, (&hostile.0, &hostile.1), &["restore_ca_invalid"], false),
            ("ca-two-blocks", false, true, (&format!("{}{}", old.cert_pem, hostile.0), &old.key_pem), &["restore_ca_invalid"], false),
        ];
        for (tag, installed, chosen, ca, want_notes, swapped) in cases {
            let apps: &[(&str, &str, bool)] = if installed { &[("nextcloud", "git-c", false)] } else { &[] };
            let (paths, file) = setup(tag, apps);
            std::fs::create_dir_all(paths.ca_dir()).unwrap();
            std::fs::write(paths.ca_cert(), &here.cert_pem).unwrap();
            std::fs::write(paths.ca_key(), &here.key_pem).unwrap();
            std::fs::create_dir_all(paths.caddy_storage().join("pki").join("authorities").join("local")).unwrap();
            write_backup(&file, &[], Some(ca), &[("p.jpg", b"p")]);
            let host = FakeHost::default();
            let req = Request { ca: chosen, ..request(&file, &[], false, true) };
            let summary = restore(&paths, &host, &FakeTarget::default(), &req).unwrap();
            let (crt, key) = (std::fs::read_to_string(paths.ca_cert()).unwrap(), std::fs::read_to_string(paths.ca_key()).unwrap());
            let intermediate_left = paths.caddy_storage().join("pki").join("authorities").join("local").exists();
            let _ = std::fs::remove_dir_all(&paths.home);
            let mut want = want_notes.to_vec();
            want.push("restore_settings_kept");
            assert_eq!(summary.notes, want, "{tag}");
            let expect = if swapped { &old } else { &here };
            assert_eq!((crt.trim(), key.trim()), (expect.cert_pem.trim(), expect.key_pem.trim()), "{tag}");
            assert_eq!(intermediate_left, !swapped, "{tag}: Caddy's intermediate under the old root is cleared on a swap");
            assert_eq!(host.ca_changes.get(), u32::from(swapped), "{tag}");
        }
    }

    #[test]
    fn inspect_shows_the_backups_ca_and_whether_it_passes() {
        let root = crate::ca::generate_root("Konak Test Inspect").unwrap();
        let other = crate::ca::generate_root("Konak Test Other").unwrap();
        let (paths, file) = setup("inspect-ca", &[]);
        let pw = "the backup password";
        write_backup(&file, &[app("nextcloud", "git-i", false, &[])], Some((&root.cert_pem, &root.key_pem)), &[("p.jpg", b"p")]);
        let good = crate::backup::inspect(&paths, &file.to_string_lossy(), &SecretString::from(pw.to_string())).unwrap();
        write_backup(&file, &[], Some((&root.cert_pem, &other.key_pem)), &[]);
        let mismatched = crate::backup::inspect(&paths, &file.to_string_lossy(), &SecretString::from(pw.to_string())).unwrap();
        write_backup(&file, &[], None, &[]);
        let none = crate::backup::inspect(&paths, &file.to_string_lossy(), &SecretString::from(pw.to_string())).unwrap();
        let _ = std::fs::remove_dir_all(&paths.home);
        let fp = crate::ca::check_restored_root(&root.cert_pem, &root.key_pem).unwrap().fingerprint;
        assert_eq!((good.ca_fingerprint.as_deref(), good.ca_valid), (Some(fp.as_str()), true));
        assert_eq!(good.manifest.apps.len(), 1);
        assert_eq!((mismatched.ca_fingerprint.as_deref(), mismatched.ca_valid), (Some(fp.as_str()), false));
        assert_eq!((none.ca_fingerprint, none.ca_valid), (None, false));
        // The contract's field names, next to the manifest's.
        let json = serde_json::to_value(&good).unwrap();
        assert!(json["ca_fingerprint"].is_string() && json["ca_valid"] == true && json["format"] == fmt::FORMAT);
    }

    #[test]
    fn inspect_marks_older_revision_than_installed() {
        let (paths, file) = setup("inspect-older", &[("vaultwarden", "vault-io", false), ("nextcloud", "git-io", false)]);
        let with_record = |id: &str, revision: Option<u32>| {
            let mut a = app(id, id, false, &[]);
            let mut rec = crate::records::from_catalog(catalog::get(id).unwrap());
            rec.revision = revision;
            a.record = Some(serde_json::to_value(rec).unwrap());
            a
        };
        // Installed here: vaultwarden at revision 2, nextcloud at 1, jellyfin at 3 (its backup has no revision).
        for (id, revision) in [("vaultwarden", 2), ("nextcloud", 1), ("jellyfin", 3)] {
            let mut rec = crate::records::from_catalog(catalog::get(id).unwrap());
            rec.revision = Some(revision);
            crate::records::save(&paths, &rec).unwrap();
        }
        let apps = [with_record("vaultwarden", Some(1)), with_record("nextcloud", Some(1)), with_record("jellyfin", None), app("immich", "photos-io", false, &[])];
        write_backup(&file, &apps, None, &[]);
        let inspected = crate::backup::inspect(&paths, &file.to_string_lossy(), &SecretString::from("the backup password".to_string())).unwrap();
        let _ = std::fs::remove_dir_all(&paths.home);
        let older: Vec<(&str, bool)> = inspected.manifest.apps.iter().map(|a| (a.id.as_str(), a.older_than_installed)).collect();
        assert_eq!(older, [("vaultwarden", true), ("nextcloud", false), ("jellyfin", false), ("immich", false)]);
        let json = serde_json::to_value(&inspected).unwrap();
        assert_eq!(json["apps"][0]["older_than_installed"], true, "the dialog reads it: {json}");
    }

    #[test]
    fn own_proof_verifies_only_with_this_pcs_key() {
        let paths = crate::settings::tests::temp_paths("own-proof");
        let id = crate::backup::install_id(&paths);
        let with_record = |id: &str| {
            let mut a = app(id, id, false, &[]);
            a.record = Some(serde_json::to_value(crate::records::from_catalog(catalog::get(id).unwrap())).unwrap());
            a
        };
        let base = Manifest {
            format: fmt::FORMAT,
            konak_version: "0.1.0".into(),
            install_id: Some(id.clone()),
            own_proof: None,
            created_unix: 42,
            apps: vec![with_record("vaultwarden"), app("nextcloud", "git", false, &[])],
            libraries: BTreeMap::new(),
            content: BTreeMap::new(),
            konak_files: vec![],
        };
        let proof = crate::backup::own_proof(&paths, &base);
        let key_file = paths.home.join("install-key.dpapi");
        let blob = std::fs::read(&key_file).ok();
        let again = crate::backup::own_proof(&paths, &base);
        let mine = Manifest { own_proof: proof.clone(), ..base.clone() };
        // The genuine proof replayed onto altered manifests.
        let mut altered_record = mine.clone();
        altered_record.apps[0].record.as_mut().unwrap()["definition"]["post_rename"] = "touch /root/x".into();
        let mut record_added = mine.clone();
        record_added.apps[1] = with_record("nextcloud");
        let mut record_removed = mine.clone();
        record_removed.apps[0].record = None;
        let mut app_added = mine.clone();
        app_added.apps.push(app("jellyfin", "media", false, &[]));
        let mut app_removed = mine.clone();
        app_removed.apps.pop();
        let mut reordered = mine.clone();
        reordered.apps.reverse();
        let cases = [
            ("this PC's proof", own_backup(&paths, &mine)),
            // A backup made before proofs: the install id alone no longer counts.
            ("same install id, no proof", own_backup(&paths, &base)),
            // Another PC that copied this install id, with a key of its own.
            ("same install id, another key", own_backup(&paths, &Manifest { own_proof: Some(crate::backup::proof_with(&[7u8; 32], &id, 42, &base.apps)), ..base.clone() })),
            ("another time", own_backup(&paths, &Manifest { created_unix: 43, ..mine.clone() })),
            ("another install id", own_backup(&paths, &Manifest { install_id: Some("0".repeat(32)), ..mine.clone() })),
            ("no install id", own_backup(&paths, &Manifest { install_id: None, ..mine.clone() })),
            ("not hex", own_backup(&paths, &Manifest { own_proof: Some("zz".into()), ..base.clone() })),
            ("a record altered", own_backup(&paths, &altered_record)),
            ("a record added", own_backup(&paths, &record_added)),
            ("a record removed", own_backup(&paths, &record_removed)),
            ("an app added", own_backup(&paths, &app_added)),
            ("an app removed", own_backup(&paths, &app_removed)),
            ("apps reordered", own_backup(&paths, &reordered)),
        ];
        // Through the file: a proven backup read back is still own.
        let file = paths.home.join("proven.konakbackup");
        write_own_backup(&paths, &file, &[with_record("vaultwarden")]);
        let read_back = fmt::open(&file, &pw("the backup password")).unwrap().manifest;
        let read_back_own = own_backup(&paths, &read_back);
        // The key's blob is not the backup password's: it does not unprotect with that entropy.
        let password_entropy = blob.as_deref().map(crate::settings::dpapi::unprotect);
        // A key file that cannot be unprotected is kept as it is; nothing is own, no proof is made.
        std::fs::write(&key_file, b"not a DPAPI blob").unwrap();
        let (broken_proof, broken_own) = (crate::backup::own_proof(&paths, &base), own_backup(&paths, &mine));
        let kept = std::fs::read(&key_file).unwrap();
        // No key file at all: verifying does not create one.
        std::fs::remove_file(&key_file).unwrap();
        let without_key = own_backup(&paths, &mine);
        let created = key_file.exists();
        let _ = std::fs::remove_dir_all(&paths.home);
        let proof = proof.expect("a proof with this PC's key");
        assert!(proof.len() == 64 && proof.bytes().all(|b| b.is_ascii_hexdigit()), "{proof}");
        assert_eq!(again.as_deref(), Some(proof.as_str()), "the key is made once and kept");
        let blob = blob.expect("the key file");
        assert!(blob.len() > 32, "DPAPI-protected, not the raw key");
        assert!(password_entropy.is_some_and(|r| r.is_err()), "its own entropy");
        assert_eq!(cases.iter().filter(|(_, own)| *own).map(|(t, _)| *t).collect::<Vec<_>>(), ["this PC's proof"]);
        assert!(read_back_own, "own after the file round trip");
        assert_eq!((broken_proof, broken_own, kept.as_slice()), (None, false, &b"not a DPAPI blob"[..]));
        assert!(!without_key && !created);
    }

    #[test]
    fn inspect_leaves_the_proof_out() {
        let (paths, file) = setup("inspect-no-proof", &[]);
        write_own_backup(&paths, &file, &[app("nextcloud", "git-np", false, &[])]);
        let proven = fmt::open(&file, &pw("the backup password")).unwrap().manifest.own_proof.is_some();
        let inspected = crate::backup::inspect(&paths, &file.to_string_lossy(), &SecretString::from("the backup password".to_string())).unwrap();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(proven, "the file has a proof");
        assert_eq!(inspected.manifest.own_proof, None);
        assert!(serde_json::to_value(&inspected).unwrap().get("own_proof").is_none());
    }

    /// The dialog is told whether the backup is this PC's own, so it can say that apps from a
    /// backup made elsewhere run that backup's data.
    #[test]
    fn inspect_tells_this_pcs_own_backup_from_one_made_elsewhere() {
        let (paths, file) = setup("inspect-own", &[]);
        write_own_backup(&paths, &file, &[app("nextcloud", "git-own", false, &[])]);
        let own = crate::backup::inspect(&paths, &file.to_string_lossy(), &SecretString::from("the backup password".to_string())).map(|i| i.own);
        write_backup(&file, &[app("nextcloud", "git-own", false, &[])], None, &[]);
        let elsewhere = crate::backup::inspect(&paths, &file.to_string_lossy(), &SecretString::from("the backup password".to_string())).map(|i| serde_json::to_value(&i).unwrap()["own"].clone());
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(own, Ok(true));
        assert_eq!(elsewhere, Ok(serde_json::Value::Bool(false)));
    }

    fn demo_catalog() -> catalog::Catalog {
        catalog::parse_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src/testdata/catalog")).unwrap()
    }

    fn demo_app(rec: &InstallRecord) -> AppManifest {
        let mut am = app("demo", "demo", false, &[]);
        am.record = Some(serde_json::to_value(rec).unwrap());
        am
    }

    #[test]
    fn old_revision_record_equal_to_embedded_definition_is_trusted_and_saved_from_catalog() {
        let cat = demo_catalog();
        let defs = cat.definitions("demo");
        let (old, newest) = (cat.definition("demo", 1).unwrap(), cat.get("demo").unwrap());
        // A foreign backup's record of revision 1, equal to that definition: rendered from it, and
        // the record saved is the catalog's.
        let trusted_as = |rec: &InstallRecord, d: &AppDef| assert_eq!(restore_definition_with(&demo_app(rec), false, &defs), Ok((d.clone(), records::from_catalog(d))), "{:?}", rec.revision);
        trusted_as(&records::from_catalog(old), old);
        // Equal to the newest definition: the same.
        trusted_as(&records::from_catalog(newest), newest);
        // Without a revision (backfilled before records had one), or labelled with another revision:
        // matched by what it runs, so revision 1's definition, never the newest.
        for label in [None, Some(2)] {
            trusted_as(&InstallRecord { revision: label, ..records::from_catalog(old) }, old);
        }
        // Revision 1, but changed: not trusted, and no other definition is rendered in its place.
        let mut changed = records::from_catalog(old);
        changed.definition.definition_mut().post_rename = Some("touch /root/x".into());
        for label in [Some(1), None] {
            let rec = InstallRecord { revision: label, ..changed.clone() };
            assert_eq!(restore_definition_with(&demo_app(&rec), false, &defs).unwrap_err(), "restore_record_not_trusted", "{label:?}");
        }
        // Own: the record as it is.
        assert_eq!(restore_definition_with(&demo_app(&changed), true, &defs), Ok((changed.definition.clone(), changed)));
    }

    #[test]
    fn record_with_a_newer_definition_format_asks_to_update_konak() {
        let cat = demo_catalog();
        let defs = cat.definitions("demo");
        let mut am = demo_app(&records::from_catalog(cat.get("demo").unwrap()));
        let def = am.record.as_mut().unwrap().get_mut("definition").unwrap();
        def["format"] = serde_json::json!(2);
        def["future"] = serde_json::json!(1);
        for own in [false, true] {
            assert_eq!(restore_definition_with(&am, own, &defs).unwrap_err(), "restore_update_konak_first", "own {own}");
        }
    }

    #[test]
    fn record_above_newest_revision_is_refused() {
        let cat = demo_catalog();
        let defs = cat.definitions("demo");
        let mut rec = records::from_catalog(cat.get("demo").unwrap());
        rec.revision = Some(3);
        // A definition this Konak's checks refuse (unpinned image, unknown port): still "update Konak first".
        let mut odd = rec.clone();
        odd.definition.definition_mut().port = 80;
        odd.definition.definition_mut().compose = odd.definition.compose().replace("@sha256:", "@sha000:");
        for own in [false, true] {
            assert_eq!(restore_definition_with(&demo_app(&rec), own, &defs).unwrap_err(), "restore_update_konak_first", "own {own}");
            assert_eq!(restore_definition_with(&demo_app(&odd), own, &defs).unwrap_err(), "restore_update_konak_first", "own {own}, not valid");
        }
        // Through a restore: that app fails before anything of it is touched; the others are restored.
        let (paths, file) = setup("record-above-newest", &[]);
        let mut above = crate::records::from_catalog(catalog::get("vaultwarden").unwrap());
        above.revision = Some(catalog::get("vaultwarden").unwrap().revision() + 1);
        let mut a = app("vaultwarden", "vault-above", false, &[]);
        a.record = Some(serde_json::to_value(&above).unwrap());
        write_backup(&file, &[a, app("nextcloud", "git-above", false, &[])], None, &[]);
        let (host, target) = (FakeHost::default(), FakeTarget::default());
        let summary = restore(&paths, &host, &target, &request(&file, &["vaultwarden", "nextcloud"], false, false)).unwrap();
        let record = crate::records::load(&paths, "vaultwarden");
        let _ = std::fs::remove_dir_all(&paths.home);
        let failed: Vec<(&str, &str)> = summary.failed.iter().map(|f| (f.id.as_str(), f.error.as_str())).collect();
        assert_eq!(failed, [("vaultwarden", "restore_update_konak_first")]);
        assert_eq!(summary.restored.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["nextcloud"]);
        assert!(target.calls.borrow().iter().all(|c| !c.contains("vaultwarden") || c.starts_with("probe")), "{:?}", target.calls.borrow());
        assert_eq!(record, Ok(crate::records::Loaded::Missing));
    }

    #[test]
    fn every_library_has_its_restore_step() {
        for l in catalog::LIBRARIES {
            assert_eq!(library_step(l), format!("restore_{l}"));
        }
    }

    #[test]
    fn a_ca_only_restore_is_a_choice() {
        let req = |ca| Request { ca, ..Request::default() };
        assert!(!chosen_something(&req(false)));
        assert!(chosen_something(&req(true)));
        assert!(chosen_something(&Request { content: vec!["nextcloud".into()], ..Request::default() }));
        assert!(chosen_something(&Request { libraries: vec!["media".into()], ..Request::default() }));
    }

    #[test]
    fn probe_output_is_parsed() {
        assert_eq!(parse_probe("folder 1\naside 0\nvolumes 0\nend\n").unwrap(), Probe { folder: true, aside: false, volumes: false });
        assert_eq!(parse_probe("folder 0\naside 1\nvolumes 2\nend\n").unwrap(), Probe { folder: false, aside: true, volumes: true });
        assert!(parse_probe("folder 0\naside 0\nvolumes 0\nnamed nextcloud_db\nend\n").unwrap().volumes);
        assert!(parse_probe("folder 0\n").is_err());
    }
}

#[cfg(test)]
#[path = "restore_script_tests.rs"]
pub(crate) mod script_tests;
