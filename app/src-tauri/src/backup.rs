//! The backup engine: one encrypted file per run in the user's backup folder (format in
//! `backup_format`), the schedule, retention and the history the Settings page lists.
//!
//! What a run holds follows the storage roles: an app's state (its subvolume, read as one folder)
//! always; its cache never; user files only when ticked in the settings, none by default: the
//! content folders of the chosen apps, and the chosen libraries, each library once.
//!
//! Consistency, "the safe way" of the plan: apps are archived one at a time, each stopped
//! (`docker-compose stop`) only while a read-only snapshot of its state is taken, then started
//! again if it was running; its folder streams out of the distro from the snapshot, which is then
//! deleted. An app with named volumes (only an older install record has them; they are not in the
//! snapshot) is archived whole while it is stopped. Every database is thus copied at rest. User files are plain Windows
//! files, copied after the apps' parts while the apps run, so an app's database never refers to a
//! file the archive misses. An app that cannot be stopped or is busy for too long is left out with
//! a note, and the run goes on (status `partial`).
//!
//! A run writes `<location>\konak-<YYYYMMDD-HHMMSS>.konakbackup.partial`, re-reads all of it
//! (decrypt and checksums), and only then renames it to `.konakbackup`. A failure removes the
//! partial file. Errors the panel explains are short codes (`backup_no_location`, ...).

use crate::catalog::AppDefinition;
use crate::backup_format::{self as fmt, AppManifest, Manifest, VolumeManifest, Writer};
use crate::installer::{now, InstalledApp, State};
use crate::paths::Paths;
use crate::settings::{self, Schedule};
use crate::shell;
use age::secrecy::zeroize::Zeroize;
use age::secrecy::{ExposeSecret, SecretBox, SecretString};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use serde::{Deserialize, Serialize};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use time::{Date, Month, PrimitiveDateTime, Time};

const EXT: &str = ".konakbackup";
const PARTIAL: &str = ".partial";
/// Room kept free beyond the estimate.
pub(crate) const SPACE_MARGIN: u64 = 64 << 20;
/// How long an app's turn waits for another operation on it to end.
const BUSY_WAIT: Duration = Duration::from_secs(10 * 60);
const HISTORY_MAX: usize = settings::MAX_KEEP as usize + 30;

// ---- One run at a time ---------------------------------------------------------------------------

static RUNNING: AtomicBool = AtomicBool::new(false);

/// The op of Konak's own upkeep: the start-up recovery of an unfinished run, the records' backfill
/// and the snapshot prune.
pub const RECOVER_OP: &str = "recover";

/// Held for a backup's (and later a restore's) whole run; never two at once.
pub struct Guard(());

impl Guard {
    /// `op` is what `running_op` reports while the guard is held: `backup`, `restore` or `recover`.
    pub fn acquire(op: &str) -> Result<Guard, String> {
        RUNNING.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).map_err(|_| "backup_running".to_string())?;
        // A cancel counts from here: one sent before the run's first step is not lost. Under the op's
        // lock, as `cancel` is: one meant for the run before never reaches this one.
        let mut current = CURRENT_OP.lock().unwrap_or_else(|e| e.into_inner());
        CANCEL.store(false, Ordering::SeqCst);
        *current = Some(op.to_string());
        Ok(Guard(()))
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        *CURRENT_OP.lock().unwrap_or_else(|e| e.into_inner()) = None;
        RUNNING.store(false, Ordering::SeqCst);
    }
}

pub fn running() -> bool {
    RUNNING.load(Ordering::SeqCst)
}

/// The op of the run in progress (set with the guard), for the panel and the tray's Quit.
static CURRENT_OP: Mutex<Option<String>> = Mutex::new(None);

/// Why "Back up now" or a restore cannot start while the run guard is held: what holds it (a restore,
/// an app update, Konak's own update), `backup_housekeeping` while Konak's own upkeep holds it
/// (start-up recovery, the daily snapshot prune), `forget_running` while Start afresh deletes a kept
/// app's data, else `backup_running`.
pub fn busy_code() -> String {
    busy_code_for(running_op().as_deref()).into()
}

/// `busy_code` for the op `op` that holds the run guard (a pure mapping, for tests).
pub fn busy_code_for(op: Option<&str>) -> &'static str {
    match op {
        Some("restore") => "restore_running",
        Some("update") => "update_running",
        Some(RECOVER_OP) => "backup_housekeeping",
        Some("forget") => "forget_running",
        Some("konak-update") => "konak_update_running",
        _ => "backup_running",
    }
}

/// What holds the run guard: `backup`, `restore`, or `recover` (the startup recovery of an
/// unfinished run); `None` when nothing runs.
pub fn running_op() -> Option<String> {
    if !running() {
        return None;
    }
    Some(CURRENT_OP.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_else(|| RECOVER_OP.into()))
}

/// Whether Konak's own upkeep (`RECOVER_OP`) holds the run guard.
pub fn recovering() -> bool {
    running_op().as_deref() == Some(RECOVER_OP)
}

/// While a backup or restore runs, `op-running.json` in the Konak home names this process, so an
/// uninstall (another process) waits for it instead of stopping Konak in the middle of it. Markers
/// nest: one made while another is held (an update's rollback is a restore) puts the outer one's
/// content back when it is dropped.
pub struct RunMarker(PathBuf, Option<Vec<u8>>);

fn run_marker_file(paths: &Paths) -> PathBuf {
    paths.home.join("op-running.json")
}

/// A marker's content: this process's pid, its start time (a later process can get the same pid), and the op.
fn marker_body(op: &str) -> String {
    let pid = std::process::id();
    serde_json::json!({ "pid": pid, "started": crate::diag::process_started(pid), "op": op }).to_string()
}

impl RunMarker {
    pub fn new(paths: &Paths, op: &str) -> RunMarker {
        let file = run_marker_file(paths);
        // Only a marker of this process nests; one a gone process left is stale.
        let outer = std::fs::read(&file).ok().filter(|b| serde_json::from_slice::<serde_json::Value>(b).ok().and_then(|v| v["pid"].as_u64()) == Some(u64::from(std::process::id())));
        if let Err(e) = settings::write_atomic(&file, marker_body(op).as_bytes()) {
            crate::log(paths, &format!("{op}: cannot write {}: {e}", file.display()));
        }
        RunMarker(file, outer)
    }
}

impl Drop for RunMarker {
    fn drop(&mut self) {
        match &self.1 {
            Some(outer) => {
                let _ = settings::write_atomic(&self.0, outer);
            }
            None => {
                let _ = std::fs::remove_file(&self.0);
            }
        }
    }
}

/// While an app install runs in this process, `install-running.json` in the Konak home names it,
/// so `--stop` and an uninstall wait for it as for a backup. Installs run beside each other and
/// beside the run guard's operations, so they do not share `op-running.json`, whose markers nest
/// last in, first out: the file stays while any install of this process runs.
pub struct InstallMarker(PathBuf);

static INSTALLS: Mutex<Vec<(PathBuf, usize)>> = Mutex::new(Vec::new());

fn install_marker_file(paths: &Paths) -> PathBuf {
    paths.home.join("install-running.json")
}

impl InstallMarker {
    pub fn new(paths: &Paths) -> InstallMarker {
        let file = install_marker_file(paths);
        let mut running = INSTALLS.lock().unwrap_or_else(|e| e.into_inner());
        match running.iter_mut().find(|(f, _)| *f == file) {
            Some((_, n)) => *n += 1,
            None => {
                running.push((file.clone(), 1));
                if let Err(e) = settings::write_atomic(&file, marker_body("install").as_bytes()) {
                    crate::log(paths, &format!("install: cannot write {}: {e}", file.display()));
                }
            }
        }
        InstallMarker(file)
    }
}

impl Drop for InstallMarker {
    fn drop(&mut self) {
        let mut running = INSTALLS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = running.iter().position(|(f, _)| *f == self.0) {
            running[i].1 -= 1;
            if running[i].1 == 0 {
                running.remove(i);
                let _ = std::fs::remove_file(&self.0);
            }
        }
    }
}

// ---- Cancel and keep-awake ---------------------------------------------------------------------

static CANCEL: AtomicBool = AtomicBool::new(false);
/// The error (and history/event code) of a backup the user cancelled.
pub const CANCELLED: &str = "backup_cancelled";
/// The history's error code of a run that never ended (Konak was closed or the PC went off).
pub const INTERRUPTED: &str = "backup_interrupted";

/// Asks the running `op` (`backup` or `restore`) to stop; `<op>_not_running` when it does not run.
/// A backup ends at the next file or chunk, the app being archived is started again, and the partial
/// file is deleted. A restore ends there too: the app being restored goes back to how it was, those
/// restored before it stay (`restore::Ctx::cancelled`).
pub fn cancel(op: &str) -> Result<(), String> {
    let current = CURRENT_OP.lock().unwrap_or_else(|e| e.into_inner());
    if current.as_deref() != Some(op) {
        return Err(format!("{op}_not_running"));
    }
    CANCEL.store(true, Ordering::SeqCst);
    Ok(())
}

pub fn cancelled() -> bool {
    CANCEL.load(Ordering::SeqCst)
}

/// The apps this process stopped (`DistroApps::stop`), and whether each answered on its port just
/// before.
static ANSWERED_BEFORE_STOP: std::sync::Mutex<BTreeMap<String, bool>> = std::sync::Mutex::new(BTreeMap::new());

fn note_answered(id: &str, answered: bool) {
    ANSWERED_BEFORE_STOP.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(id.to_string(), answered);
}

/// Whether a start of app `id` waits until it answers on its port: only when this process saw it
/// answer just before it stopped it (the note is used once). One that did not answer then comes
/// back as it was, and an app Konak's start brings back (`recover`) is not waited for.
fn wait_after_start(id: &str) -> bool {
    ANSWERED_BEFORE_STOP.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(id) == Some(true)
}

/// A reader that fails with `CANCELLED` once its run's cancel flag is set.
struct Cancellable<'a, R>(R, &'a AtomicBool);

impl<R: std::io::Read> std::io::Read for Cancellable<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.1.load(Ordering::SeqCst) {
            return Err(std::io::Error::other(CANCELLED));
        }
        self.0.read(buf)
    }
}

/// Keeps the PC from going to sleep while a backup or restore runs on this thread
/// (`SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED)`), and lets it sleep again when
/// dropped. The display may still turn off; no power setting is changed.
pub struct KeepAwake(());

impl KeepAwake {
    pub fn new() -> KeepAwake {
        use windows_sys::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED};
        // SAFETY: plain call; it only changes this thread's execution state.
        unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) };
        KeepAwake(())
    }
}

impl Default for KeepAwake {
    fn default() -> Self {
        KeepAwake::new()
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS};
        // SAFETY: as in `new`.
        unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
    }
}

/// At the window's start: the run markers (`RunMarker`, `InstallMarker`) that name another process
/// are removed. Only the window process writes them, and only one window runs (single instance),
/// so another pid is a Konak that ended mid-run, whose pid may now belong to another konak.exe
/// (`--mcp`) that `running_elsewhere` would take for a running operation and wait for.
pub fn clear_stale_markers(paths: &Paths) {
    for file in [run_marker_file(paths), install_marker_file(paths)] {
        let Ok(body) = std::fs::read(&file) else { continue };
        let pid = serde_json::from_slice::<serde_json::Value>(&body).ok().and_then(|v| v["pid"].as_u64());
        if pid != Some(u64::from(std::process::id())) {
            match std::fs::remove_file(&file) {
                Ok(()) => crate::log(paths, &format!("removed a stale run marker {} (pid {pid:?})", file.display())),
                Err(e) => crate::log(paths, &format!("cannot remove the stale run marker {}: {e}", file.display())),
            }
        }
    }
}

/// The backup, restore, update or app install another live process of `exe` runs: its pid and op
/// (`backup`, `restore`, `install`, ...).
pub fn running_elsewhere(paths: &Paths, exe: &Path) -> Option<(u32, String)> {
    let marked = |file: PathBuf| -> Option<(u32, String)> {
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(file).ok()?).ok()?;
        let pid = u32::try_from(v["pid"].as_u64()?).ok()?;
        let image = crate::diag::process_image(pid)?;
        // A marker from before the start time was recorded names its process by pid alone.
        if let Some(started) = v["started"].as_u64() {
            if crate::diag::process_started(pid) != Some(started) {
                return None;
            }
        }
        let same = |a: &Path, b: &Path| a.to_string_lossy().replace('/', "\\").eq_ignore_ascii_case(&b.to_string_lossy().replace('/', "\\"));
        (pid != std::process::id() && same(Path::new(&image), exe)).then(|| (pid, v["op"].as_str().unwrap_or("backup").to_string()))
    };
    marked(run_marker_file(paths)).or_else(|| marked(install_marker_file(paths)))
}

// ---- What the engine needs from its caller ---------------------------------------------------------

/// `backup-progress` event payload (contract).
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Progress {
    /// running | done | failed | cancelled
    pub state: &'static str,
    /// prepare | konak | app | content (with `app`) | a library's name (`photos`, `media`) | verify
    /// | finish | done
    pub step: &'static str,
    pub app: Option<String>,
    pub done_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    /// A locale code (`errors.<code>`): `backup_app_failed` and `backup_failed` stand for any
    /// error without a code of its own; `backup_cancelled` with state `cancelled`.
    pub error: Option<String>,
    /// The technical text behind `error`, redacted; for details on demand.
    pub detail: Option<String>,
    /// With state `done`: how many files or apps were left out, or changed while they were read
    /// (0 for a complete backup; the history lists it as `partial` then).
    pub skipped: Option<u64>,
    /// With state `done`: the first of those, e.g. `photos/2026/a.jpg (changed while it was read)`
    /// or `content/nextcloud/FILES/a.txt (unreadable: ...)`
    /// or `apps/jellyfin (left out: busy)`, redacted.
    pub notes: Option<Vec<String>>,
}

/// The running Konak: progress events and the busy set the panel's app operations use.
pub trait Host {
    fn progress(&self, p: &Progress);
    /// Marks the app busy (op `backup`); false when another operation holds it.
    fn try_busy(&self, id: &str) -> bool;
    fn release(&self, id: &str, result: &Result<(), String>);
}

/// The apps' side of a run: stopping and starting an app's containers, and reading its data.
pub trait Apps {
    /// Whether any of the app's containers runs.
    fn running(&self, id: &str) -> Result<bool, String>;
    fn stop(&self, id: &str) -> Result<(), String>;
    fn start(&self, id: &str) -> Result<(), String>;
    /// Folder and named-volume sizes of the given apps.
    fn sizes(&self, ids: &[&str]) -> Result<Vec<AppSize>, String>;
    /// Takes a read-only snapshot of the app's state for a backup; returns its name (`backup-<unix>`).
    fn snapshot(&self, id: &str) -> Result<String, String>;
    /// Deletes the app's backup snapshot `name`.
    fn drop_snapshot(&self, id: &str, name: &str) -> Result<(), String>;
    /// What `read_folder` leaves out of the app's snapshot `snapshot`: entries that are neither a
    /// file nor a folder (links, fifos, sockets, device nodes), as paths inside the folder.
    fn not_files(&self, id: &str, snapshot: &str) -> Result<Vec<String>, String>;
    /// Hands the tar stream of the app's snapshot `snapshot` to `read`, its members named `<id>/...`
    /// as the app's folder: its files and folders only.
    fn read_folder(&self, id: &str, snapshot: &str, read: &mut dyn FnMut(&mut dyn std::io::Read) -> Result<(), String>) -> Result<(), String>;
    /// Hands `podman volume export <podman_name>` to `read`.
    fn read_volume(&self, podman_name: &str, read: &mut dyn FnMut(&mut dyn std::io::Read) -> Result<(), String>) -> Result<(), String>;
    /// Masks the installed apps' secrets (and the generic patterns) in texts for the log and the
    /// history: stop and start errors carry docker-compose output.
    fn redactor(&self) -> crate::redact::Redactor;
}

/// `Apps` through docker-compose in Konak's distro.
pub struct DistroApps<'a>(pub &'a Paths);

const RUNNING_SH: &str = "set -euo pipefail\npodman ps -q --filter \"label=com.docker.compose.project=$1\" --filter status=running </dev/null\n";

impl Apps for DistroApps<'_> {
    fn running(&self, id: &str) -> Result<bool, String> {
        let out = shell::distro_script(&self.0.distro, RUNNING_SH, &[id]);
        if !out.ok {
            return Err(format!("podman ps for {id} failed: {}", shell::tail(&out.text, 3)));
        }
        Ok(out.text.lines().any(|l| !l.trim().is_empty() && l.trim().bytes().all(|b| b.is_ascii_hexdigit())))
    }
    fn stop(&self, id: &str) -> Result<(), String> {
        if let Some(d) = definition_of(self.0, id).filter(|d| d.port() != 0) {
            note_answered(id, crate::diag::port_answers(d.port(), Duration::from_secs(3)));
        }
        // Up to a minute per container for a clean database shutdown.
        let out = crate::apps::compose(self.0, id, "stop -t 60");
        out.ok.then_some(()).ok_or_else(|| format!("stop of {id} failed: {}", shell::tail(&out.text, 4)))
    }
    fn start(&self, id: &str) -> Result<(), String> {
        crate::apps::compose_start(self.0, id, "start", "start")?;
        // Back only once it answers on its port, as after an install (the same probe Caddy's path
        // takes), when it answered before its stop (`wait_after_start`).
        match definition_of(self.0, id).filter(|d| d.port() != 0 && wait_after_start(id)) {
            Some(d) => answering(id, d.port(), Duration::from_secs(u64::from(d.health_timeout_s())), Duration::from_secs(2), &|p| crate::diag::port_answers(p, Duration::from_secs(3)), &cancelled),
            None => Ok(()),
        }
    }
    fn sizes(&self, ids: &[&str]) -> Result<Vec<AppSize>, String> {
        let out = shell::distro_script(&self.0.distro, SIZES_SH, ids);
        parse_sizes(&out.text, ids)
    }
    fn snapshot(&self, id: &str) -> Result<String, String> {
        let name = crate::apps::snapshot_name("backup", now());
        crate::apps::snapshot(self.0, id, &name)?;
        Ok(name)
    }
    fn drop_snapshot(&self, id: &str, name: &str) -> Result<(), String> {
        crate::apps::snapshot_delete(self.0, id, name)
    }
    fn not_files(&self, id: &str, snapshot: &str) -> Result<Vec<String>, String> {
        not_files_in(&self.0.distro, NOT_FILES_SH, id, snapshot)
    }
    fn read_folder(&self, id: &str, snapshot: &str, read: &mut dyn FnMut(&mut dyn std::io::Read) -> Result<(), String>) -> Result<(), String> {
        shell::distro_read(&self.0.distro, FOLDER_SH, &[id, snapshot], |out| read(out))
    }
    fn read_volume(&self, podman_name: &str, read: &mut dyn FnMut(&mut dyn std::io::Read) -> Result<(), String>) -> Result<(), String> {
        shell::distro_read(&self.0.distro, VOLUME_SH, &[podman_name], |out| read(out))
    }
    fn redactor(&self) -> crate::redact::Redactor {
        crate::redact::Redactor::load(self.0)
    }
}

/// Waits until `answers(port)` holds, trying every `every` for up to `window` (at least once).
/// A Cancel of the run ends the wait (the app was started).
fn answering(id: &str, port: u16, window: Duration, every: Duration, answers: &dyn Fn(u16) -> bool, cancelled: &dyn Fn() -> bool) -> Result<(), String> {
    let deadline = Instant::now() + window;
    loop {
        if answers(port) || cancelled() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!("{id} did not answer on 127.0.0.1:{port} within {} s after it was started", window.as_secs()));
        }
        std::thread::sleep(every);
    }
}

/// Runs `f` with app `id` stopped, and starts it again afterwards only if it was running, whether
/// `f` succeeded or not. A stop that fails is undone with a start.
pub fn with_stopped<T>(apps: &dyn Apps, id: &str, f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    with_stopped_then(apps, id, || Ok(()), f)
}

/// `with_stopped`, with `before_stop` run first when the app runs (and only then); when it fails,
/// the app is not stopped and its error is the result.
fn with_stopped_then<T>(apps: &dyn Apps, id: &str, before_stop: impl FnOnce() -> Result<(), String>, f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    let was_running = apps.running(id)?;
    if was_running {
        before_stop()?;
        if let Err(e) = apps.stop(id) {
            let back = apps.start(id).err().map(|b| format!("; starting it again failed too: {b}")).unwrap_or_default();
            return Err(format!("{e}{back}"));
        }
    }
    let result = f();
    if was_running {
        if let Err(e) = apps.start(id) {
            return Err(match result {
                Ok(_) => format!("{id} did not start again: {e}"),
                Err(r) => format!("{r}; {id} did not start again: {e}"),
            });
        }
    }
    result
}

// ---- File names and local time ---------------------------------------------------------------------

pub fn file_name(t: PrimitiveDateTime) -> String {
    format!("konak-{:04}{:02}{:02}-{:02}{:02}{:02}{EXT}", t.year(), t.month() as u8, t.day(), t.hour(), t.minute(), t.second())
}

/// `konak-YYYYMMDD-HHMMSS.konakbackup`, exactly.
pub fn is_backup_name(name: &str) -> bool {
    let Some(stamp) = name.strip_prefix("konak-").and_then(|n| n.strip_suffix(EXT)) else { return false };
    let b = stamp.as_bytes();
    b.len() == 15 && b[8] == b'-' && b.iter().enumerate().all(|(i, c)| i == 8 || c.is_ascii_digit())
}

fn is_partial_name(name: &str) -> bool {
    name.strip_suffix(PARTIAL).is_some_and(is_backup_name)
}

/// Local civil time of a Unix time, with the time zone rules of that moment (DST included).
pub fn local_of(unix: u64) -> Option<PrimitiveDateTime> {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
    let t = (unix + 11_644_473_600) * 10_000_000;
    let ft = FILETIME { dwLowDateTime: t as u32, dwHighDateTime: (t >> 32) as u32 };
    // SAFETY: plain conversions between stack structs.
    let local = unsafe {
        let (mut utc, mut local): (SYSTEMTIME, SYSTEMTIME) = (std::mem::zeroed(), std::mem::zeroed());
        if FileTimeToSystemTime(&ft, &mut utc) == 0 || SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) == 0 {
            return None;
        }
        local
    };
    let date = Date::from_calendar_date(local.wYear as i32, Month::try_from(local.wMonth as u8).ok()?, local.wDay as u8).ok()?;
    let time = Time::from_hms(local.wHour as u8, local.wMinute as u8, local.wSecond as u8).ok()?;
    Some(PrimitiveDateTime::new(date, time))
}

// ---- Schedule ------------------------------------------------------------------------------------

/// The latest scheduled moment at or before `now`; `None` when the schedule is off or invalid.
pub fn latest_slot(s: &Schedule, now: PrimitiveDateTime) -> Option<PrimitiveDateTime> {
    let (h, m) = settings::parse_time(&s.time)?;
    let at = Time::from_hms(h, m, 0).ok()?;
    let mut day = now.date();
    let max_back = match s.kind.as_str() {
        "daily" => 1,
        "weekly" if s.weekday <= 6 => 7,
        _ => return None,
    };
    for _ in 0..=max_back {
        let slot = PrimitiveDateTime::new(day, at);
        let weekday_ok = s.kind == "daily" || day.weekday().number_days_from_sunday() == s.weekday;
        if weekday_ok && slot <= now {
            return Some(slot);
        }
        day = day.previous_day()?;
    }
    None
}

/// Whether a scheduled run is due: a slot has come since `last` (the last scheduled run, or when the
/// schedule was set). A run missed while the PC was off is due at the next check.
pub fn due(s: &Schedule, last: PrimitiveDateTime, now: PrimitiveDateTime) -> bool {
    latest_slot(s, now).is_some_and(|slot| slot > last)
}

#[derive(Serialize, Deserialize, Default)]
struct ScheduleState {
    /// The last scheduled run, or when the schedule was set or changed.
    baseline_unix: u64,
    /// When the slot's run is tried again: set while a scheduled run goes on (so a Konak that
    /// ended mid-run tries again) and after it failed; cleared when it ends well or is cancelled.
    #[serde(default)]
    retry_unix: Option<u64>,
    /// The runs the current slot has had, the first included.
    #[serde(default)]
    tries: u8,
}

/// A failed or interrupted scheduled run is tried again an hour later, up to three runs a slot.
const RETRY_AFTER: u64 = 3600;
const MAX_TRIES: u8 = 3;

fn schedule_file(paths: &Paths) -> PathBuf {
    paths.home.join("backup-schedule.json")
}

fn write_baseline(paths: &Paths, unix: u64) {
    write_schedule_state(paths, &ScheduleState { baseline_unix: unix, ..Default::default() });
}

fn read_schedule_state(paths: &Paths) -> Option<ScheduleState> {
    std::fs::read(schedule_file(paths)).ok().and_then(|b| serde_json::from_slice(&b).ok())
}

fn write_schedule_state(paths: &Paths, state: &ScheduleState) {
    let body = serde_json::to_vec(state).unwrap();
    if let Err(e) = settings::write_atomic(&schedule_file(paths), &body) {
        crate::log(paths, &format!("backup schedule: cannot save its state: {e}"));
    }
}

/// A new or changed schedule starts counting now.
pub fn reset_schedule(paths: &Paths) {
    write_baseline(paths, now());
}

/// The slot a skip was last logged for, so a slot kept due is logged once, not every tick.
static SKIP_LOGGED: Mutex<Option<PrimitiveDateTime>> = Mutex::new(None);

#[cfg(test)]
fn read_baseline(paths: &Paths) -> Option<u64> {
    read_schedule_state(paths).map(|b| b.baseline_unix)
}

/// Logs `msg` once for the current scheduled slot.
pub fn log_once_per_slot(paths: &Paths, msg: &str) {
    let sched = settings::load(paths).backup.schedule;
    let slot = local_of(now()).and_then(|local| latest_slot(&sched, local));
    let mut logged = SKIP_LOGGED.lock().unwrap_or_else(|e| e.into_inner());
    if *logged != slot {
        *logged = slot;
        crate::log(paths, msg);
    }
}

/// A drive letter that is not there at all (a USB disk that is unplugged). Instant, no disk or
/// network access; UNC paths and present drives are not checked here (the run checks them).
fn drive_missing(location: &str) -> bool {
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    let b = location.as_bytes();
    if !(b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':') {
        return false;
    }
    let root: Vec<u16> = format!("{}:\\", b[0] as char).encode_utf16().chain(Some(0)).collect();
    // SAFETY: NUL-terminated string. 1 is DRIVE_NO_ROOT_DIR.
    unsafe { GetDriveTypeW(root.as_ptr()) == 1 }
}

/// Called every supervisor tick: true when a scheduled backup should start now. The caller starts
/// it and only then marks the slot as done (`consume_slot`), so a run that cannot start keeps it
/// due. While no location or no password is set, the slot is passed over (the starting point moves
/// on), so the first scheduled run after setting them is the next slot, not one at once. While the
/// location's drive is missing, the slot stays due (logged once) and runs when the drive is back.
/// A run that failed or did not end (Konak was closed) is due again an hour later (`RETRY_AFTER`).
pub fn scheduled_due(paths: &Paths) -> bool {
    !running() && schedule_check(paths, &settings::load(paths), now())
}

fn schedule_check(paths: &Paths, s: &settings::Settings, t: u64) -> bool {
    let sched = &s.backup.schedule;
    if sched.kind == "off" {
        return false;
    }
    let Some(state) = read_schedule_state(paths) else {
        write_baseline(paths, t);
        return false;
    };
    let baseline = state.baseline_unix;
    // A run made while the clock was wrong in the future would hold every later slot back.
    if baseline > t + FUTURE_SLACK {
        crate::log(paths, &format!("backup schedule: its last run ({baseline}) is in the future; counting from now"));
        write_baseline(paths, t);
        return false;
    }
    let (Some(last), Some(local)) = (local_of(baseline), local_of(t)) else { return false };
    if !due(sched, last, local) && state.retry_unix.is_none_or(|r| t < r) {
        return false;
    }
    let reason = if s.backup.location.is_none() {
        Some("no backup location is set")
    } else if !s.backup.password_set {
        Some("no backup password is set")
    } else {
        None
    };
    if let Some(reason) = reason {
        crate::log(paths, &format!("scheduled backup skipped: {reason}"));
        write_baseline(paths, t);
        return false;
    }
    if s.backup.location.as_deref().is_some_and(drive_missing) {
        log_once_per_slot(paths, "scheduled backup waits: the backup folder's drive is not connected");
        return false;
    }
    true
}

/// Marks the current slot as done; called once a scheduled run has started. Until the run ends
/// well (`settle_slot`), it is tried again after `RETRY_AFTER`, up to `MAX_TRIES` runs a slot.
pub fn consume_slot(paths: &Paths) {
    consume_slot_at(paths, &settings::load(paths).backup.schedule, now());
}

fn consume_slot_at(paths: &Paths, sched: &Schedule, t: u64) {
    let old = read_schedule_state(paths).unwrap_or_default();
    let fresh = match (local_of(old.baseline_unix), local_of(t)) {
        (Some(last), Some(local)) => due(sched, last, local),
        _ => true,
    };
    let tries = if fresh { 1 } else { old.tries.saturating_add(1) };
    write_schedule_state(paths, &ScheduleState { baseline_unix: t, retry_unix: (tries < MAX_TRIES).then_some(t + RETRY_AFTER), tries });
}

/// A scheduled run has ended: done or cancelled, the slot is settled; failed, it is tried again
/// `RETRY_AFTER` from now while it has tries left.
fn settle_slot(paths: &Paths, failed: bool, t: u64) {
    let Some(mut state) = read_schedule_state(paths) else { return };
    state.retry_unix = (failed && state.tries < MAX_TRIES).then_some(t + RETRY_AFTER);
    write_schedule_state(paths, &state);
}

// ---- History and listing ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct HistoryEntry {
    file: String,
    created_unix: u64,
    size_bytes: u64,
    apps: Vec<String>,
    /// ok | partial (a file with left-out entries) | failed | cancelled
    status: String,
    /// A locale code, as in `Progress`.
    error: Option<String>,
    #[serde(default)]
    detail: Option<String>,
    step: Option<String>,
    /// As in `Progress`.
    #[serde(default)]
    skipped: u64,
    #[serde(default)]
    notes: Vec<String>,
    /// Started by the schedule, not by "Back up now".
    #[serde(default)]
    scheduled: bool,
    /// The stored password's stamp when the file was written (`password_stamp`); a file of an
    /// earlier password is listed as `other_password`. `None` in entries of older builds.
    #[serde(default)]
    password: Option<String>,
}

/// How many notes a history entry or a `done` event keeps.
const NOTES_MAX: usize = 10;

fn has_file(status: &str) -> bool {
    status == "ok" || status == "partial"
}

/// The stored backup password's stamp: its file's write time (only `set_password` writes it), so a
/// history entry tells whether the current password made its file. `None` without a password.
fn password_stamp(paths: &Paths) -> Option<String> {
    let t = std::fs::metadata(settings::password_file(paths)).and_then(|m| m.modified()).ok()?;
    t.duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_nanos().to_string())
}

/// Manifests of backup files already opened, by path, size, write time and password (its SHA-256,
/// in memory only): listing and retention open each file (one scrypt, about a second) once, not on
/// every refresh and run (L12). The result is a manifest or an error code.
type Opened = Result<Manifest, &'static str>;
/// Path, size, write time, SHA-256 of the password.
type OpenKey = (PathBuf, u64, std::time::SystemTime, [u8; 32]);
static OPENED: Mutex<Vec<(OpenKey, Opened)>> = Mutex::new(Vec::new());
/// Files actually opened by `open_cached` (for the tests).
static OPENS: AtomicUsize = AtomicUsize::new(0);

fn open_cached(path: &Path, password: &SecretString) -> Opened {
    use age::secrecy::ExposeSecret;
    use sha2::Digest;
    let Ok(meta) = std::fs::metadata(path) else { return Err("backup_unreadable") };
    let Ok(modified) = meta.modified() else { return fmt::open(path, password).map(|b| b.manifest).map_err(|e| e.code) };
    let key = (path.to_path_buf(), meta.len(), modified, <[u8; 32]>::from(sha2::Sha256::digest(password.expose_secret().as_bytes())));
    if let Some((_, r)) = OPENED.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(k, _)| *k == key) {
        return r.clone();
    }
    OPENS.fetch_add(1, Ordering::SeqCst);
    let r = fmt::open(path, password).map(|b| b.manifest).map_err(|e| e.code);
    let mut cache = OPENED.lock().unwrap_or_else(|e| e.into_inner());
    cache.retain(|(k, _)| k.0 != key.0);
    // Bounded: a folder holds at most `MAX_KEEP` of this install's files, plus some others.
    if cache.len() >= 4 * settings::MAX_KEEP as usize {
        let _ = cache.remove(0);
    }
    cache.push((key, r.clone()));
    r
}

fn history_file(paths: &Paths) -> PathBuf {
    paths.home.join("backup-history.json")
}

fn load_file(paths: &Paths) -> Vec<HistoryEntry> {
    std::fs::read(history_file(paths)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// The run going on in this process (its Konak home and `created_unix`): its `running` row is not
/// part of the history until it ends.
static LIVE_RUN: Mutex<Option<(PathBuf, u64)>> = Mutex::new(None);

/// The history as it is shown: a run's `running` row (written at its start) is left out while that
/// run goes on, and is a failed run (`INTERRUPTED`) once it is not, as when Konak ended in the middle.
fn load_history(paths: &Paths) -> Vec<HistoryEntry> {
    let live = LIVE_RUN.lock().unwrap_or_else(|e| e.into_inner()).clone();
    load_file(paths)
        .into_iter()
        .filter(|h| h.status != "running" || live.as_ref() != Some(&(paths.home.clone(), h.created_unix)))
        .map(|mut h| {
            if h.status == "running" {
                h.status = "failed".into();
                h.error = Some(INTERRUPTED.into());
            }
            h
        })
        .collect()
}

static HISTORY_LOCK: Mutex<()> = Mutex::new(());

/// Adds `e` as the newest row; the history's own `running` row of the run going on is replaced.
fn record(paths: &Paths, e: HistoryEntry) {
    let _guard = HISTORY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut h = load_history(paths);
    h.insert(0, e);
    save_history(paths, h);
}

fn save_history(paths: &Paths, mut h: Vec<HistoryEntry>) {
    h.truncate(HISTORY_MAX);
    if let Err(e) = settings::write_atomic(&history_file(paths), &serde_json::to_vec_pretty(&h).unwrap()) {
        crate::log(paths, &format!("backup history not saved: {e}"));
    }
}

/// While it lives, the run `e` (a `running` row, written now) goes on; its end's `record` replaces
/// the row. A Konak that ends first leaves the row, shown as interrupted (`load_history`).
struct LiveRun;

impl LiveRun {
    fn start(paths: &Paths, e: HistoryEntry) -> LiveRun {
        *LIVE_RUN.lock().unwrap_or_else(|e| e.into_inner()) = Some((paths.home.clone(), e.created_unix));
        let _guard = HISTORY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut h = load_file(paths);
        h.insert(0, e);
        save_history(paths, h);
        LiveRun
    }
}

impl Drop for LiveRun {
    fn drop(&mut self) {
        *LIVE_RUN.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// `list_backups` row (contract).
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct BackupEntry {
    pub file: String,
    pub created_unix: u64,
    pub size_bytes: u64,
    pub apps: Vec<String>,
    /// ok (verified when written) | partial (verified, but some files or apps were left out:
    /// `skipped`, `notes`) | failed or cancelled (no file, `file` empty) | unverified (a Konak file this PC has no record of,
    /// e.g. copied from another PC) | location_not_lan (the saved location is a share off the local
    /// network, so its files are not listed: `error` says why)
    pub status: &'static str,
    /// A failed run's locale code, and its technical text.
    pub error: Option<String>,
    pub detail: Option<String>,
    pub skipped: u64,
    pub notes: Vec<String>,
}

/// `last_scheduled_backup` (contract): the newest run the schedule started.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct ScheduledRun {
    pub created_unix: u64,
    /// ok | partial | failed | cancelled
    pub status: String,
    pub error: Option<String>,
    pub detail: Option<String>,
    pub skipped: u64,
}

/// `None` once it no longer needs a notice: the schedule is off, or a newer run (manual too) wrote a file.
pub fn last_scheduled(paths: &Paths) -> Option<ScheduledRun> {
    if settings::load(paths).backup.schedule.kind == "off" {
        return None;
    }
    let history = load_history(paths);
    let i = history.iter().position(|h| h.scheduled)?;
    if history[..i].iter().any(|h| has_file(&h.status)) {
        return None;
    }
    let h = history.into_iter().nth(i)?;
    Some(ScheduledRun { created_unix: h.created_unix, status: h.status, error: h.error, detail: h.detail, skipped: h.skipped })
}

fn same_file(a: &str, b: &str) -> bool {
    a.replace('/', "\\").eq_ignore_ascii_case(&b.replace('/', "\\"))
}

/// Konak's backup files in `dir`: the name pattern and the magic line.
fn konak_files(dir: &Path) -> Vec<(String, std::fs::Metadata)> {
    let Ok(rd) = std::fs::read_dir(dir) else { return vec![] };
    rd.flatten()
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            let meta = e.metadata().ok()?;
            (meta.is_file() && is_backup_name(&name) && fmt::has_magic(&e.path())).then_some((name, meta))
        })
        .collect()
}

/// The backup files in the location, plus the recent failed and cancelled runs (no file, so an
/// empty `file`), newest first. A file this PC has
/// no record of (another install's, copied here) shows its manifest's time and apps when the stored
/// password opens it (one scrypt and the manifest, not a full read: it stays `unverified`), and
/// otherwise its write time and no apps. A saved location on a share off the local network is not
/// opened (opening it signs in to its host): one `location_not_lan` row comes first instead.
pub fn list(paths: &Paths) -> Vec<BackupEntry> {
    let history = load_history(paths);
    let mut out = vec![];
    let location = settings::load(paths).backup.location;
    let refused = location.as_deref().is_some_and(settings::remote_unc);
    if let Some(loc) = location.filter(|_| !refused) {
        let mut pw: Option<Option<SecretString>> = None;
        let stamp = password_stamp(paths);
        for (name, meta) in konak_files(Path::new(&loc)) {
            let file = Path::new(&loc).join(&name).to_string_lossy().to_string();
            let known = history.iter().find(|h| has_file(&h.status) && same_file(&h.file, &file));
            let mut other_password = known.is_some_and(|h| h.password.is_some() && h.password != stamp);
            let (created_unix, apps) = match known {
                Some(h) => (h.created_unix, h.apps.clone()),
                None => {
                    let pw = pw.get_or_insert_with(|| settings::password(paths).ok().flatten());
                    match pw.as_ref().map(|pw| open_cached(Path::new(&file), pw)) {
                        Some(Ok(m)) => (m.created_unix, m.apps.iter().map(|a| a.id.clone()).collect()),
                        r => {
                            other_password = matches!(r, Some(Err("backup_wrong_password")));
                            (meta.modified().ok().and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs()), vec![])
                        }
                    }
                }
            };
            let status = match known {
                _ if other_password => "other_password",
                Some(h) if h.status == "partial" => "partial",
                Some(_) => "ok",
                None => "unverified",
            };
            let (skipped, notes) = known.map(|h| (h.skipped, h.notes.clone())).unwrap_or_default();
            out.push(BackupEntry { file, created_unix, size_bytes: meta.len(), apps, status, error: None, detail: None, skipped, notes });
        }
    }
    for h in history.iter() {
        let status = match h.status.as_str() {
            "failed" => "failed",
            "cancelled" => "cancelled",
            _ => continue,
        };
        out.push(BackupEntry { file: String::new(), created_unix: h.created_unix, size_bytes: 0, apps: h.apps.clone(), status, error: h.error.clone(), detail: h.detail.clone(), skipped: 0, notes: vec![] });
    }
    out.sort_by_key(|e| std::cmp::Reverse(e.created_unix));
    if refused {
        out.insert(0, BackupEntry { file: String::new(), created_unix: 0, size_bytes: 0, apps: vec![], status: "location_not_lan", error: Some("settings_location_not_lan".into()), detail: None, skipped: 0, notes: vec![] });
    }
    out
}

/// `inspect_backup`'s answer (contract `BackupManifest`): the manifest, plus the backup's root CA.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Inspected {
    #[serde(flatten)]
    pub manifest: Manifest,
    /// SHA-256 of the backup's root certificate (as `ca_info` shows it), when it has one.
    pub ca_fingerprint: Option<String>,
    /// The root passes the restore's check (`ca::check_restored_root`).
    pub ca_valid: bool,
    /// App -> content variable -> the folder the restore suggests, for each app new to this PC
    /// (`restore::suggested_folders`); the user may choose others.
    pub folders: BTreeMap<String, BTreeMap<String, String>>,
    /// Made by this Konak install (`restore::own_backup`); else the dialog says that apps restored
    /// from it run that backup's data.
    pub own: bool,
}

/// The manifest of a backup file and its root CA. An empty `password` uses the stored one. The CA
/// files come right after the manifest (after the apps in files written before Photos and Media
/// came first), so this reads (and decrypts) up to them; the rest of the file is not checked here,
/// a restore verifies all of it first.
pub fn inspect(paths: &Paths, path: &str, password: &SecretString) -> Result<Inspected, String> {
    // Before anything opens the path (`wsl_path` resolves it): opening a share signs in to its host.
    if settings::remote_unc(path) {
        return Err("backup_path_not_lan".into());
    }
    if settings::wsl_path(path) {
        return Err("backup_path_refused".into());
    }
    let pw = if password.expose_secret().is_empty() { settings::password(paths)?.ok_or("backup_no_password")? } else { password.clone() };
    let b = fmt::open(Path::new(path), &pw).map_err(|e| {
        crate::log(paths, &format!("inspect backup: {e}"));
        e.code.to_string()
    })?;
    let mut manifest = b.manifest.clone();
    // Before the proof is taken out: it tells this PC's own backup, whose records are used as they are.
    let mut folders = crate::restore::suggested_folders(paths, &b.manifest);
    let own = crate::restore::own_backup(paths, &b.manifest);
    // The proof stays in the file: nothing shown to the panel or an agent needs it.
    manifest.own_proof = None;
    // The manifest is written before the apps: one this PC left out of the file (busy, could not be
    // stopped) is in it too. The history knows which apps the file holds.
    let history = load_history(paths);
    if let Some(h) = history.iter().find(|h| has_file(&h.status) && same_file(&h.file, path)) {
        manifest.apps.retain(|a| h.apps.contains(&a.id));
        manifest.content.retain(|id, _| h.apps.contains(id));
    }
    // The restore dialog warns when an app's data would go back to an older revision than the one here.
    for a in &mut manifest.apps {
        let backed_up = a.record.as_ref().and_then(|r| r.get("revision")?.as_u64());
        let here = match crate::records::load(paths, &a.id) {
            Ok(crate::records::Loaded::Known(rec)) => rec.revision.map(u64::from),
            _ => None,
        };
        a.older_than_installed = matches!((backed_up, here), (Some(b), Some(h)) if b < h);
    }
    let (crt, key) = if manifest.konak_files.iter().any(|f| f == "ca/root.crt") { ca_files(b, INSPECT_SCAN_MAX) } else { (None, None) };
    let ca_fingerprint = crt.as_deref().and_then(crate::ca::restored_fingerprint);
    let ca_valid = matches!((&crt, &key), (Some(c), Some(k)) if crate::ca::check_restored_root(c, k).is_ok());
    folders.retain(|id, _| manifest.apps.iter().any(|a| &a.id == id));
    Ok(Inspected { manifest, ca_fingerprint, ca_valid, folders, own })
}

/// How much of a backup `inspect` decompresses while it looks for the CA files. They come right
/// after the manifest in this build's files; files of some earlier builds have them after the apps.
const INSPECT_SCAN_MAX: u64 = 1 << 30;

/// The root CA files of an opened backup (`ca/root.crt`, `ca/root.key`), read in archive order.
/// The walk stops once both are read, at the first user file, or once `scan_max` bytes of other
/// entries were read past: a file whose CA lies further in is shown without its CA.
fn ca_files(b: fmt::Backup, scan_max: u64) -> (Option<String>, Option<String>) {
    let (mut crt, mut key) = (None, None);
    let mut left = scan_max;
    let _ = b.for_each_entry(|e, _, r| {
        let slot = match e {
            fmt::Entry::Konak(p) if p == "ca/root.crt" => &mut crt,
            fmt::Entry::Konak(p) if p == "ca/root.key" => &mut key,
            fmt::Entry::Content { .. } | fmt::Entry::Library { .. } => return Err("past the CA".into()),
            // Read past here, within what is left to read.
            _ => {
                let read = std::io::copy(&mut std::io::Read::take(r, left + 1), &mut std::io::sink()).map_err(|e| e.to_string())?;
                return match left.checked_sub(read) {
                    Some(l) => {
                        left = l;
                        Ok(())
                    }
                    None => Err("past the scan limit".into()),
                };
            }
        };
        let mut body = String::new();
        std::io::Read::read_to_string(&mut std::io::Read::take(r, 1 << 20), &mut body).map_err(|e| e.to_string())?;
        *slot = Some(body);
        if crt.is_some() && key.is_some() {
            return Err("both read".into());
        }
        Ok(())
    });
    (crt, key)
}

// ---- Retention -------------------------------------------------------------------------------------

/// How far ahead of this PC's clock a backup's time may be and still count (clocks of two PCs).
const FUTURE_SLACK: u64 = 5 * 60;

/// Of `(name, created_unix)` pairs, those beyond the newest `keep`, newest by the authenticated
/// creation time (the name breaks ties).
pub fn prune_candidates(mut found: Vec<(String, u64)>, keep: usize) -> Vec<String> {
    found.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
    found.into_iter().skip(keep).map(|(n, _)| n).collect()
}

fn install_id_file(paths: &Paths) -> PathBuf {
    paths.home.join("install-id")
}

/// This Konak install's id (32 hex digits), made once and kept in the Konak home. Backups carry it
/// in their manifest, so retention deletes only this install's files (a shared NAS folder, or a
/// file copied in by hand, is left alone).
///
/// The file is rewritten only when it is missing or holds no valid id. When it cannot be read for
/// another reason, or no random id is available, the id returned is made for this call only and is
/// not saved: this call treats every backup as not its own, and the stored id survives.
pub fn install_id(paths: &Paths) -> String {
    let file = install_id_file(paths);
    match std::fs::read_to_string(&file) {
        Ok(s) => {
            let s = s.trim();
            if s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
                return s.to_string();
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            crate::log(paths, &format!("backup: cannot read the install id ({e}); using one for this call only"));
            return fresh_install_id(paths).0;
        }
    }
    let (id, saveable) = fresh_install_id(paths);
    if saveable {
        if let Err(e) = settings::write_atomic(&file, id.as_bytes()) {
            crate::log(paths, &format!("backup: cannot save the install id: {e}"));
        }
    }
    id
}

fn install_key_file(paths: &Paths) -> PathBuf {
    paths.home.join("install-key.dpapi")
}

/// This PC's install key: 32 random bytes, kept DPAPI-protected for the Windows user in the Konak
/// home. It never leaves the PC: not in a backup, not in a log, not in any answer.
type InstallKey = SecretBox<[u8; 32]>;

/// Logs a problem with the install key once per process and Konak home (every backup and restore asks for the key).
fn key_problem(paths: &Paths, why: &str) {
    static LOGGED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    let first = {
        let mut seen = LOGGED.lock().unwrap_or_else(|e| e.into_inner());
        let first = !seen.contains(&paths.home);
        if first {
            seen.push(paths.home.clone());
        }
        first
    };
    if first {
        crate::log(paths, &format!("install key: {why}; backups are not proven to be this PC's"));
    }
}

/// The stored key; `Ok(None)` when there is no key file, an error when it cannot be read or unprotected.
fn read_install_key(paths: &Paths) -> Result<Option<InstallKey>, String> {
    let blob = match std::fs::read(install_key_file(paths)) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read the key file: {e}")),
    };
    let mut plain = settings::dpapi::unprotect_bytes(&blob, settings::dpapi::KEY_ENTROPY).map_err(|e| format!("cannot unprotect the key file: {e}"))?;
    let key = <[u8; 32]>::try_from(plain.as_slice()).ok().map(|k| SecretBox::new(Box::new(k)));
    plain.zeroize();
    key.map(Some).ok_or_else(|| "the key file does not hold a key".into())
}

/// The install key; with `create`, made on first need. Created with create-new semantics (a temp file
/// hard-linked to the name), so two processes never make two keys: the one that loses uses the
/// winner's. A key file that exists but cannot be read or unprotected is never replaced: `None`
/// (no proof made, no backup own) until it can be read again.
pub(crate) fn install_key(paths: &Paths, create: bool) -> Option<InstallKey> {
    match read_install_key(paths) {
        Ok(Some(key)) => return Some(key),
        Ok(None) if !create => return None,
        Ok(None) => {}
        Err(e) => {
            key_problem(paths, &format!("{e} (kept as it is)"));
            return None;
        }
    }
    let mut bytes = Box::new([0u8; 32]);
    if let Err(e) = getrandom::fill(bytes.as_mut_slice()) {
        key_problem(paths, &format!("no random bytes for a key ({e})"));
        return None;
    }
    let key = SecretBox::new(bytes);
    let blob = match settings::dpapi::protect_with(key.expose_secret(), settings::dpapi::KEY_ENTROPY) {
        Ok(b) => b,
        Err(e) => {
            key_problem(paths, &format!("cannot protect a new key ({e})"));
            return None;
        }
    };
    let file = install_key_file(paths);
    // Unique per call: two threads of this process may make a key at once.
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = paths.home.join(format!("install-key.new{}-{n}", std::process::id()));
    let linked = settings::write_atomic(&tmp, &blob).and_then(|()| settings::link_new(&tmp, &file));
    let _ = std::fs::remove_file(&tmp);
    match linked {
        Ok(()) => Some(key),
        // Another process or thread made it first: its key is the one.
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => match read_install_key(paths) {
            Ok(k) => k,
            Err(e) => {
                key_problem(paths, &format!("{e} (kept as it is)"));
                None
            }
        },
        Err(e) => {
            key_problem(paths, &format!("cannot save a new key ({e})"));
            None
        }
    }
}

type HmacSha256 = Hmac<Sha256>;

/// Hex SHA-256 of the canonical JSON of the manifest's ordered `[app id, record]` pairs (a missing
/// record is `null`; the record as the file holds it), so the proof vouches for exactly the records
/// a restore may run.
fn apps_digest(apps: &[AppManifest]) -> String {
    let pairs: Vec<(&str, &Option<serde_json::Value>)> = apps.iter().map(|a| (a.id.as_str(), &a.record)).collect();
    let json = serde_json::to_vec(&pairs).expect("JSON values serialize");
    Sha256::digest(&json).iter().map(|b| format!("{b:02x}")).collect()
}

fn proof_mac(key: &[u8; 32], install_id: &str, created: u64, apps: &[AppManifest]) -> HmacSha256 {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key).expect("HMAC takes a key of any length");
    mac.update(format!("{install_id}:{created}:{}", apps_digest(apps)).as_bytes());
    mac
}

/// Hex HMAC-SHA256 with `key` over `install_id:created:<apps_digest>`.
pub(crate) fn proof_with(key: &[u8; 32], install_id: &str, created: u64, apps: &[AppManifest]) -> String {
    proof_mac(key, install_id, created, apps).finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

/// The `own_proof` of a manifest this install writes, over its install id, time and apps' records
/// (the key is made on first need); `None` when no key is available or the manifest has no install id.
pub fn own_proof(paths: &Paths, m: &Manifest) -> Option<String> {
    let id = m.install_id.as_deref()?;
    let key = install_key(paths, true)?;
    Some(proof_with(key.expose_secret(), id, m.created_unix, &m.apps))
}

/// Whether the manifest's `own_proof` was made with this PC's key over its install id, time and
/// apps' records (constant-time compare). Without a key file none is made: nothing can be proven
/// with a key made now.
pub fn proves_own(paths: &Paths, m: &Manifest) -> bool {
    let (Some(id), Some(proof)) = (m.install_id.as_deref(), m.own_proof.as_deref()) else { return false };
    let Some(bytes) = unhex32(proof) else { return false };
    let Some(key) = install_key(paths, false) else { return false };
    proof_mac(key.expose_secret(), id, m.created_unix, &m.apps).verify_slice(&bytes).is_ok()
}

fn unhex32(s: &str) -> Option<[u8; 32]> {
    let s = s.as_bytes();
    if s.len() != 64 || !s.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, pair) in s.chunks(2).enumerate() {
        out[i] = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(out)
}

/// A new id, and whether it is random (and so may be saved).
fn fresh_install_id(paths: &Paths) -> (String, bool) {
    let mut bytes = [0u8; 16];
    let mut random = true;
    if let Err(e) = getrandom::fill(&mut bytes) {
        crate::log(paths, &format!("backup: no random install id ({e}); using the time and pid, not saved"));
        bytes[..8].copy_from_slice(&std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos().to_le_bytes()[..8]);
        bytes[8..12].copy_from_slice(&std::process::id().to_le_bytes());
        random = false;
    }
    (bytes.iter().map(|b| format!("{b:02x}")).collect(), random)
}

/// Deletes Konak's backups beyond the newest `keep` in `dir`. `written` is the file this run just
/// wrote and verified: it takes one of the `keep` places and is never deleted. Of the other files
/// with Konak's name pattern and magic line, only those that open with `password` (age header,
/// manifest entry and its tar checksum: a quick check, not a full verify, which would read every
/// file end to end), were made by this install (its id in the manifest, or listed in this install's
/// history: a file of an earlier build without an id, or of a run that could not read the id file
/// and used one made for that run) and whose manifest time is not in the
/// future are counted, ranked by that time, and may be deleted. Any other file (another password,
/// another install, planted, damaged, a future time) is neither counted nor deleted, with a log
/// line.
///
/// A run that left something out (a content folder on an unplugged drive, a busy app) is partial:
/// for each installed app backups hold and each ticked folder, the newest file that holds it is kept even
/// beyond `keep`, unless the written file (holding `written_apps`) holds it itself. Returns the
/// deleted names.
pub fn prune(paths: &Paths, dir: &Path, keep: usize, password: &SecretString, written: &Path, written_apps: &[String]) -> Vec<String> {
    let written_name = written.file_name().map(|n| n.to_string_lossy().to_string());
    let limit = now() + FUTURE_SLACK;
    let ours = install_id(paths);
    let history = load_history(paths);
    // What a file holds: its apps (the history's list, which leaves out the apps the run left out;
    // the manifest's when the history has no entry), their content folders and the libraries.
    let holds = |m: &Manifest, apps: Vec<String>| -> Vec<String> {
        let content = m.content.keys().filter(|a| apps.contains(a)).map(|a| format!("content:{a}"));
        let libraries = m.libraries.keys().map(|l| format!("library:{l}"));
        apps.iter().map(|a| format!("app:{a}")).chain(content).chain(libraries).collect()
    };
    let s = settings::load(paths);
    let wanted: Vec<String> = State::load(paths)
        .apps
        .iter()
        // Only the apps backups hold: a selection (empty = all) leaves the others out on purpose.
        .filter(|a| s.backup.include.apps.is_empty() || s.backup.include.apps.contains(&a.id))
        .map(|a| format!("app:{}", a.id))
        .chain(s.backup.include.content.iter().map(|a| format!("content:{a}")))
        .chain(s.backup.include.libraries.iter().map(|l| format!("library:{l}")))
        .collect();
    let written_holds = fmt::open(written, password).map(|b| holds(&b.manifest, written_apps.to_vec())).unwrap_or_default();
    let mut counted = vec![];
    let mut held: Vec<(String, u64, Vec<String>)> = vec![];
    for (name, _) in konak_files(dir) {
        if Some(&name) == written_name.as_ref() {
            continue;
        }
        let path = dir.join(&name);
        let in_history = || history.iter().any(|h| has_file(&h.status) && same_file(&h.file, &path.to_string_lossy()));
        match open_cached(&path, password) {
            Ok(m) if m.created_unix > limit => crate::log(paths, &format!("backup retention: {name} not counted, its time is in the future")),
            Ok(m) if !(m.install_id.as_deref() == Some(ours.as_str()) || in_history()) => {
                crate::log(paths, &format!("backup retention: {name} not counted, another Konak install made it"))
            }
            Ok(m) => {
                let entry = history.iter().find(|h| has_file(&h.status) && same_file(&h.file, &path.to_string_lossy()));
                let apps = entry.map(|h| h.apps.clone()).unwrap_or_else(|| m.apps.iter().map(|a| a.id.clone()).collect());
                held.push((name.clone(), m.created_unix, holds(&m, apps)));
                counted.push((name, m.created_unix));
            }
            Err(code) => crate::log(paths, &format!("backup retention: {name} not counted, it does not open with the current password ({code})")),
        }
    }
    // The newest file of each item the written one lacks.
    held.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
    let kept: Vec<(String, &String)> = wanted.iter().filter(|w| !written_holds.contains(w)).filter_map(|w| held.iter().find(|(_, _, h)| h.contains(w)).map(|(n, _, _)| (n.clone(), w))).collect();
    let mut deleted = vec![];
    for name in prune_candidates(counted, keep.saturating_sub(1)) {
        if let Some((_, w)) = kept.iter().find(|(n, _)| *n == name) {
            crate::log(paths, &format!("backup retention: {name} is kept beyond the number to keep: it is the newest file that holds {w}"));
            continue;
        }
        match std::fs::remove_file(dir.join(&name)) {
            Ok(()) => deleted.push(name),
            Err(e) => crate::log(paths, &format!("backup retention: cannot delete {name}: {e}")),
        }
    }
    if !deleted.is_empty() {
        crate::log(paths, &format!("backup retention: deleted {}", deleted.join(", ")));
    }
    deleted
}

/// Partial files of an earlier run that did not finish (Konak was closed or crashed).
fn remove_stale_partials(paths: &Paths, dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let Some(name) = e.file_name().to_str().map(String::from) else { continue };
        let empty = e.metadata().is_ok_and(|m| m.is_file() && m.len() == 0);
        if is_partial_name(&name) && (empty || fmt::has_magic(&e.path())) {
            match std::fs::remove_file(e.path()) {
                Ok(()) => crate::log(paths, &format!("backup: removed {name}, left by a run that did not finish")),
                Err(err) => crate::log(paths, &format!("backup: cannot remove {name}: {err}")),
            }
        }
    }
}

// ---- Sizes ---------------------------------------------------------------------------------------

#[derive(Debug, PartialEq, Clone)]
pub struct AppSize {
    pub id: String,
    pub folder: u64,
    pub volumes: Vec<VolumeSize>,
}

#[derive(Debug, PartialEq, Clone)]
pub struct VolumeSize {
    pub podman_name: String,
    pub name: String,
    pub bytes: u64,
}

/// Folder and named-volume sizes of the given apps, and which volumes they have.
const SIZES_SH: &str = r#"set -uo pipefail
for id in "$@"; do
  [[ "$id" =~ ^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$ ]] || { echo "bad app id: $id" >&2; exit 2; }
  d=/var/lib/konak/apps/$id
  [ -d "$d" ] || { echo "no folder for $id" >&2; exit 3; }
  echo "F $id $(du -sb --one-file-system "$d" </dev/null | cut -f1)"
  vols=$(podman volume ls -q --filter "label=com.docker.compose.project=$id" </dev/null) || { echo "podman volume ls failed for $id" >&2; exit 4; }
  for v in $vols; do
    name=$(podman volume inspect "$v" --format '{{index .Labels "com.docker.compose.volume"}}' </dev/null) || exit 4
    mp=$(podman volume inspect "$v" --format '{{.Mountpoint}}' </dev/null) || exit 4
    echo "V $id $v ${name:-$v} $(du -sb "$mp" </dev/null | cut -f1)"
  done
done
echo end
"#;

pub fn parse_sizes(text: &str, ids: &[&str]) -> Result<Vec<AppSize>, String> {
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    if lines.last() != Some(&"end") {
        return Err(format!("size check failed: {}", shell::tail(text, 3)));
    }
    let mut out: Vec<AppSize> = ids.iter().map(|id| AppSize { id: id.to_string(), folder: 0, volumes: vec![] }).collect();
    for l in &lines[..lines.len() - 1] {
        let f: Vec<&str> = l.split(' ').collect();
        fn app<'a>(out: &'a mut [AppSize], id: &str) -> Result<&'a mut AppSize, String> {
            out.iter_mut().find(|a| a.id == id).ok_or_else(|| "size check: unknown app".to_string())
        }
        match f[..] {
            ["F", id, n] => app(&mut out, id)?.folder = n.parse().unwrap_or(0),
            ["V", id, podman, name, n] => {
                app(&mut out, id)?.volumes.push(VolumeSize { podman_name: podman.into(), name: name.into(), bytes: n.parse().unwrap_or(0) });
            }
            // Tool warnings (podman prints some on stderr, which follows stdout here).
            _ => {}
        }
    }
    for a in &out {
        if let Some(v) = a.volumes.iter().find(|v| fmt::parse_entry(&format!("apps/{}/volumes/{}/000000", a.id, v.name)).is_none()) {
            return Err(format!("volume name {} of {} cannot be backed up", v.name, a.id));
        }
    }
    Ok(out)
}

/// Bytes free for this user on the volume holding `dir` (a drive or a network share).
pub(crate) fn free_space(dir: &Path) -> Result<u64, String> {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = dir.as_os_str().to_string_lossy().encode_utf16().chain(Some(0)).collect();
    let mut avail = 0u64;
    // SAFETY: NUL-terminated path; the other outputs are optional.
    if unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, std::ptr::null_mut(), std::ptr::null_mut()) } == 0 {
        return Err(format!("cannot read the free space of {}: {}", dir.display(), std::io::Error::last_os_error()));
    }
    Ok(avail)
}

/// Every regular file under `root` in name order, with its `/`-separated relative path. Links and
/// junctions are not followed. Each folder is held open while its files are handed to `f` and
/// until its subfolders are opened (`paths::hold_folder`: no delete sharing, checked on the handle
/// to be a plain folder), so no folder on the way can be swapped for a junction meanwhile. The root
/// is followed (it may be a junction the user made) and walked by its real path. Entries that
/// cannot be read go to `skipped`.
fn walk(root: &Path, skipped: &mut Vec<String>, label: &str, f: &mut dyn FnMut(&str, &Path, &std::fs::Metadata) -> Result<(), String>) -> Result<(), String> {
    let (start, mut top) = match crate::paths::hold_folder(root, true) {
        Ok(Some(h)) => (crate::paths::final_path(&h).unwrap_or_else(|_| root.to_path_buf()), Some(h)),
        Ok(None) => (root.to_path_buf(), None),
        Err(e) => {
            skipped.push(format!("{label}/ (unreadable: {e})"));
            return Ok(());
        }
    };
    // Each entry keeps its parent folder held until it is opened itself.
    let mut stack: Vec<(std::path::PathBuf, String, Option<std::rc::Rc<std::fs::File>>)> = vec![(start, String::new(), None)];
    while let Some((dir, rel, _parent)) = stack.pop() {
        let held = match if rel.is_empty() { Ok(top.take()) } else { crate::paths::hold_folder(&dir, false) } {
            Ok(Some(h)) => std::rc::Rc::new(h),
            Ok(None) => {
                skipped.push(format!("{label}/{rel} (not a plain folder: left out)"));
                continue;
            }
            Err(e) => {
                skipped.push(format!("{label}/{rel} (unreadable: {e})"));
                continue;
            }
        };
        let mut entries: Vec<_> = match std::fs::read_dir(&dir) {
            Ok(rd) => rd.flatten().collect(),
            Err(e) => {
                skipped.push(format!("{label}/{rel} (unreadable: {e})"));
                continue;
            }
        };
        entries.sort_by_key(|e| std::cmp::Reverse(e.file_name()));
        for e in entries {
            let Some(name) = e.file_name().to_str().map(String::from) else {
                skipped.push(format!("{label}/{rel}/{} (name is not Unicode)", e.file_name().to_string_lossy()));
                continue;
            };
            let child = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
            let Ok(meta) = e.metadata() else {
                skipped.push(format!("{label}/{child} (unreadable)"));
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            } else if meta.is_dir() {
                stack.push((e.path(), child, Some(held.clone())));
            } else if meta.is_file() && !name.ends_with(PARTIAL) {
                f(&child, &e.path(), &meta)?;
            }
        }
    }
    Ok(())
}

pub(crate) fn folder_size(root: &Path) -> u64 {
    folder_size_while(root, &mut || true).unwrap_or(0)
}

/// `folder_size`, asking `go_on` before each file: `None` once it says no, and the walk ends there.
pub(crate) fn folder_size_while(root: &Path, go_on: &mut dyn FnMut() -> bool) -> Option<u64> {
    let mut total = 0;
    let stopped = walk(root, &mut vec![], "", &mut |_, _, m| {
        if !go_on() {
            // Ends the walk only; never shown (and no error code).
            return Err(String::new());
        }
        total += m.len();
        Ok(())
    })
    .is_err();
    (!stopped).then_some(total)
}

// ---- The run ---------------------------------------------------------------------------------------

/// Where a run failed.
#[derive(Debug, PartialEq)]
pub struct Failed {
    pub step: &'static str,
    pub app: Option<String>,
    pub error: String,
}

fn fail(step: &'static str, error: impl Into<String>) -> Failed {
    Failed { step, app: None, error: error.into() }
}

/// Progress events, at most twice a second for byte counts.
struct Ctx<'a> {
    host: &'a dyn Host,
    /// This run's cancel flag: `CANCEL` for a backup run (what `cancel` sets), its own for a copy.
    cancel: &'a AtomicBool,
    total: Cell<u64>,
    last: Cell<Option<Instant>>,
}

impl Ctx<'_> {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }
    fn step(&self, step: &'static str, app: Option<&str>, done: u64) {
        self.last.set(Some(Instant::now()));
        self.host.progress(&Progress { state: "running", step, app: app.map(String::from), done_bytes: Some(done.min(self.total.get())), total_bytes: Some(self.total.get()), error: None, detail: None, skipped: None, notes: None });
    }
    fn bytes(&self, step: &'static str, app: Option<&str>, done: u64) {
        if self.last.get().is_none_or(|t| t.elapsed() >= Duration::from_millis(500)) {
            self.step(step, app, done);
        }
    }
}

/// The app's state: its subvolume `/var/lib/konak/apps/<id>`, and nothing else (the cache folder
/// `/var/lib/konak/cache/<id>` and the content mounts under `/mnt/konak` are elsewhere, and
/// `-xdev` never crosses into another mount). What it may hold is entry-rule.sh's rule, the same
/// one a restore's extract applies: files, folders and links that stay inside the folder (kept as
/// links). Anything else (an escaping link, a fifo, socket or device node) would make the whole
/// backup of the app unrestorable, so it is left out here and named by `NOT_FILES_SH`. It is read
/// from the backup snapshot `$2` (`apps/<id>@<snapshot>`), its members named `<id>/...` as the
/// app's folder (the restore's extract takes only those); a link's target is left as it is.
/// KONAK_ROOT only exists for tests.
pub(crate) const FOLDER_SH: &str = concat!(
    include_str!("../scripts/entry-rule.sh"),
    r#"set -euo pipefail
id="$1" snap="$2"
[[ "$id" =~ ^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$ ]] || { echo "bad app id: $id" >&2; exit 2; }
[[ "$snap" =~ ^backup-[0-9]+$ ]] || { echo "bad snapshot name: $snap" >&2; exit 2; }
cd "${KONAK_ROOT:-/var/lib/konak}/apps"
[ -d "$id@$snap" ] || { echo "no snapshot $snap of $id" >&2; exit 3; }
app_entries "$id@$snap" | tar --numeric-owner --xattrs --xattrs-include='*' --acls --sparse --transform "s,^$id@$snap,$id,S" --null --no-recursion -T - -cpf -
"#
);

/// The entries of the app's snapshot `$2` that `FOLDER_SH` leaves out, each path inside the folder
/// ended by a NUL (a name may hold a newline: `split_not_files`). Then the subvolumes a container
/// made inside the app's live subvolume (subvol.sh), each marked with `NESTED_MARK`: the snapshot
/// holds an empty folder in their place. A listing that fails names none.
pub(crate) const NOT_FILES_SH: &str = concat!(
    include_str!("../scripts/entry-rule.sh"),
    include_str!("../scripts/subvol.sh"),
    r#"set -euo pipefail
id="$1" snap="$2"
[[ "$id" =~ ^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$ ]] || { echo "bad app id: $id" >&2; exit 2; }
[[ "$snap" =~ ^backup-[0-9]+$ ]] || { echo "bad snapshot name: $snap" >&2; exit 2; }
cd "${KONAK_ROOT:-/var/lib/konak}/apps"
[ -d "$id@$snap" ] || { echo "no snapshot $snap of $id" >&2; exit 3; }
not_app_entries "$id@$snap"
{ nested_subvols "${KONAK_ROOT:-/var/lib/konak}/apps" "$id" || true; } | while IFS= read -r -d '' p; do printf '\001%s\0' "${p#"$id"/}"; done
"#
);

/// Marks an entry of `NOT_FILES_SH` that is a subvolume inside the app's folder.
pub(crate) const NESTED_MARK: char = '\u{1}';

/// The end of the note for a subvolume inside an app's folder.
pub(crate) const NESTED_NOTE: &str = " (a separate btrfs volume made inside the app's folder: its files are left out)";

/// The end of the note for an entry of an app's state that entry-rule.sh leaves out.
pub(crate) const NOT_FILE_NOTE: &str = " (a link that leaves the folder, or not a file or folder: left out)";

/// Runs `script` (`NOT_FILES_SH`, or a test's variant of it) for app `id`'s snapshot `snapshot` and
/// reads its raw stdout: `distro_script` would drop the NUL separators (`shell::decode`) and mix
/// stderr (a wsl.exe notice) in with the entries.
pub(crate) fn not_files_in(distro: &str, script: &str, id: &str, snapshot: &str) -> Result<Vec<String>, String> {
    let bytes = shell::distro_read(distro, script, &[id, snapshot], |out| {
        let mut v = vec![];
        out.read_to_end(&mut v).map_err(|e| e.to_string())?;
        Ok(v)
    })
    .map_err(|e| format!("listing the folder of {id} failed: {e}"))?;
    Ok(split_not_files(&bytes))
}

/// `NOT_FILES_SH`'s output: one entry per NUL-ended path, a newline inside a name kept.
fn split_not_files(bytes: &[u8]) -> Vec<String> {
    bytes.split(|b| *b == 0).filter(|e| !e.is_empty()).map(|e| String::from_utf8_lossy(e).into_owned()).collect()
}

/// At most this many left-out entries of one app are named in a backup's notes.
const NOT_FILES_NAMED: usize = 20;

const VOLUME_SH: &str = r#"set -euo pipefail
[[ "$1" =~ ^[A-Za-z0-9][A-Za-z0-9_.-]*$ ]] || { echo "bad volume name: $1" >&2; exit 2; }
exec podman volume export "$1" </dev/null
"#;

fn write_error(e: std::io::Error) -> String {
    // ERROR_HANDLE_DISK_FULL, ERROR_DISK_FULL
    if matches!(e.raw_os_error(), Some(39 | 112)) {
        "backup_no_space".into()
    } else {
        format!("cannot write the backup file: {e}")
    }
}

/// The apps a run includes: installed, known to Konak (a record of this format or a newer one, or a
/// catalog entry; not a legacy record), and selected (none selected = all). An app whose record is
/// missing or unreadable is still backed up when the catalog has it: its data matters more than its
/// port, and a restore renders it from the catalog. One the catalog lacks as well is left out:
/// nothing describes its containers or its content folders, so no restore could bring it back.
fn included<'a>(paths: &Paths, state: &'a State, selected: &[String]) -> Vec<&'a InstalledApp> {
    state.apps.iter().filter(|a| known_app(paths, &a.id) && (selected.is_empty() || selected.contains(&a.id))).collect()
}

/// Whether a run backs up installed app `id` (`included`): a record of this format or a newer one,
/// or a catalog entry; not a legacy record. The settings' backup choice uses the same rule.
pub(crate) fn known_app(paths: &Paths, id: &str) -> bool {
    use crate::records::Loaded;
    match crate::records::load(paths, id) {
        Ok(Loaded::Known(_) | Loaded::Newer { .. }) => true,
        Ok(Loaded::Legacy { .. }) => false,
        Ok(Loaded::Missing) | Err(_) => crate::catalog::get(id).is_some(),
    }
}

fn catalog_images(id: &str) -> Vec<String> {
    crate::catalog::get(id).map(|m| fmt::compose_images(m.compose())).unwrap_or_default()
}

/// The app's record for the manifest, and the images it ran with. A record of this Konak's format
/// gives both. A record of a newer format is stored as it is (an older Konak refuses it at a
/// restore, a newer one restores it faithfully); its images come from the catalog's entry. Without
/// a readable record the file has none, and a restore uses the catalog's entry. The third value is
/// set when a record is there but cannot be read: the run notes it (`RECORD_NOTE`).
fn record_of(paths: &Paths, id: &str) -> (Option<serde_json::Value>, Vec<String>, bool) {
    use crate::records::Loaded;
    match crate::records::load(paths, id) {
        Ok(Loaded::Known(r)) => (serde_json::to_value(&r).ok(), fmt::compose_images(r.definition.compose()), false),
        Ok(Loaded::Newer { .. }) => {
            let raw: Option<serde_json::Value> = crate::records::path(paths, id).ok().and_then(|p| std::fs::read(p).ok()).and_then(|b| serde_json::from_slice(&b).ok());
            let unreadable = raw.is_none();
            (raw, catalog_images(id), unreadable)
        }
        Err(e) => {
            crate::log(paths, &format!("backup: the install record of {id} cannot be read ({e}); the backup holds its data without it"));
            (None, catalog_images(id), true)
        }
        _ => (None, catalog_images(id), false),
    }
}

/// The note of an app backed up without its unreadable install record.
const RECORD_NOTE: &str = " (install record unreadable: a restore uses the catalog's settings)";

/// Refuses a per-run choice that names something that is not there: an app that is neither in the
/// catalog nor installed (`backup_unknown_app`), a catalog app that is not installed
/// (`backup_app_not_installed`), an installed app a run leaves out because its install record is of
/// the old kind (`record_legacy`, see `known_app`), a library Konak does not have
/// (`backup_unknown_library`), a content folder of an app that is not installed
/// (`backup_content_not_installed`).
pub fn check_include(paths: &Paths, include: &settings::Include) -> Result<(), String> {
    let state = State::try_load(paths)?;
    let installed = |id: &str| state.apps.iter().any(|a| a.id == id);
    if include.apps.iter().any(|id| !installed(id) && crate::catalog::get(id).is_none()) {
        return Err("backup_unknown_app".into());
    }
    // Asking for an app that is not here must never become a run without it.
    if include.apps.iter().any(|id| !installed(id)) {
        return Err("backup_app_not_installed".into());
    }
    // Named, but a run would leave it out: refused rather than shown as a backup without it.
    if include.apps.iter().any(|id| !known_app(paths, id)) {
        return Err("record_legacy".into());
    }
    if include.libraries.iter().any(|l| !crate::catalog::LIBRARIES.contains(&l.as_str())) {
        return Err("backup_unknown_library".into());
    }
    if include.content.iter().any(|id| !installed(id)) {
        return Err("backup_content_not_installed".into());
    }
    Ok(())
}

/// What a backup an MCP agent asks for would hold, refused before any dialog when no location or
/// password is set (`precheck`'s codes) or when a field the agent gave names something that is not
/// there (`check_include`, on the agent's fields only). `own` holds the fields the agent gave; every
/// other field is the settings' list, which is not checked and means what it means for a run from
/// the settings (an app removed since is skipped, as in the panel's run). The apps are resolved as
/// the run resolves them (`included`); an app's files are listed only with the app, and only for an
/// app that has any. The estimate is left to the caller (`estimate_bytes`).
pub fn choice(paths: &Paths, own: Option<&crate::pipe::RunChoice>) -> Result<crate::confirm::BackupChoice, String> {
    let s = settings::load(paths);
    if s.backup.location.is_none() {
        return Err("backup_no_location".into());
    }
    if !s.backup.password_set {
        return Err("backup_no_password".into());
    }
    let given = |f: Option<&Vec<String>>| f.cloned().unwrap_or_default();
    let field = |f: Option<&Vec<String>>, saved: &Vec<String>| f.unwrap_or(saved).clone();
    if let Some(o) = own {
        check_include(paths, &settings::Include { apps: given(o.apps.as_ref()), libraries: given(o.libraries.as_ref()), content: given(o.content.as_ref()) })?;
    }
    let o = own.cloned().unwrap_or_default();
    let saved = &s.backup.include;
    let chosen = settings::Include { apps: field(o.apps.as_ref(), &saved.apps), libraries: field(o.libraries.as_ref(), &saved.libraries), content: field(o.content.as_ref(), &saved.content) };
    let state = State::try_load(paths)?;
    let resolved = resolve(paths, &state, &chosen, own.is_none());
    // The settings name apps, none of which a run can back up any more (removed with their data
    // kept, or an old install record), while other apps are installed: refused here, since an
    // approved choice of no app could not be told from "every app" (`approved_include`).
    let from_saved = o.apps.is_none() && !saved.apps.is_empty();
    if from_saved && resolved.apps.is_empty() && !included(paths, &state, &[]).is_empty() {
        return Err("backup_settings_apps_gone".into());
    }
    Ok(resolved)
}

/// The per-run `Include` that makes a run hold exactly what an approved dialog showed (`choice`'s
/// resolved apps, libraries and files), whatever the settings or the installed apps became while the
/// dialog was open. An app that was removed meanwhile is refused by `check_include`
/// (`backup_app_not_installed`). A choice that resolved to no app cannot be told apart from "every
/// installed app" in an `Include`, so it is refused (`backup_changed`) when an app is installed by now.
pub fn approved_include(paths: &Paths, approved: &crate::confirm::BackupChoice) -> Result<settings::Include, String> {
    if approved.apps.is_empty() {
        let state = State::try_load(paths)?;
        if !resolve(paths, &state, &settings::Include::default(), false).apps.is_empty() {
            return Err("backup_changed".into());
        }
    }
    Ok(settings::Include { apps: approved.apps.clone(), libraries: approved.libraries.clone(), content: approved.content.clone() })
}

/// `choice` without the checks, for `backup_info` (what the settings would back up).
pub fn resolve(paths: &Paths, state: &State, chosen: &settings::Include, from_settings: bool) -> crate::confirm::BackupChoice {
    let apps: Vec<String> = included(paths, state, &chosen.apps).iter().map(|a| a.id.clone()).collect();
    let libraries = crate::catalog::LIBRARIES.iter().filter(|l| chosen.libraries.iter().any(|c| c == *l)).map(|l| l.to_string()).collect();
    let content = apps.iter().filter(|id| chosen.content.contains(id) && !content_folders(paths, id).is_empty()).cloned().collect();
    crate::confirm::BackupChoice { apps, libraries, content, estimate_bytes: None, from_settings }
}

/// What the user files of `choice` (its libraries and its apps' files) add to a backup now, from
/// the folders that exist (the Settings page's sizes, `user_file_sizes`). The apps' own data comes
/// on top; measuring it needs the distro. Walks every folder, so it takes a while on a large library.
pub fn estimate_bytes(paths: &Paths, choice: &crate::confirm::BackupChoice) -> u64 {
    let size_of = |p: &Path| if p.is_dir() { folder_size(p) } else { 0 };
    let libraries: u64 = choice.libraries.iter().filter_map(|l| paths.library(l)).map(|p| size_of(p)).sum();
    let content: u64 = choice.content.iter().flat_map(|id| content_folders(paths, id).into_values()).map(|f| size_of(Path::new(&f))).sum();
    libraries + content
}

/// A left-out note's reason code (the notes `write_steps` and `walk` make), for MCP: the code
/// only, never the note, whose file names are the user's.
pub fn left_out_code(note: &str) -> &'static str {
    if note.starts_with("apps/") && note.ends_with(" (left out: busy)") {
        "app_busy"
    } else if note.starts_with("apps/") && note.contains(" (left out: ") {
        "app_not_copied"
    } else if note.ends_with(" (removed during the backup)") {
        "app_removed"
    } else if note.contains(" (backed up, but ") {
        "app_not_started_again"
    } else if note.ends_with(RECORD_NOTE) {
        "app_record_unreadable"
    } else if note.ends_with(NESTED_NOTE) {
        "nested_volume"
    } else if note.ends_with(NOT_FILE_NOTE) || note.ends_with(" that are not files or folders: left out)") {
        "not_a_file"
    } else if note.ends_with(" (folder missing: left out)") {
        "missing_folder"
    } else if note.ends_with(" (changed while it was read)") {
        "file_changed_while_read"
    } else if note.ends_with(" (name is not Unicode)") {
        "non_unicode_name"
    } else if note.contains(" (unreadable") {
        "unreadable"
    } else {
        "other"
    }
}

/// One run for MCP (`recent_runs`, `run_summary`): no file, no path.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RunSummary {
    pub created_unix: u64,
    pub size_bytes: u64,
    /// finished | finished_with_items_left_out | failed | cancelled
    pub result: String,
    /// The reason codes (`left_out_code`) of the notes the history kept.
    pub left_out: Vec<String>,
}

fn summary(h: &HistoryEntry) -> RunSummary {
    let result = match h.status.as_str() {
        "ok" => "finished",
        "partial" => "finished_with_items_left_out",
        "cancelled" => "cancelled",
        _ => "failed",
    };
    RunSummary { created_unix: h.created_unix, size_bytes: h.size_bytes, result: result.into(), left_out: h.notes.iter().map(|n| left_out_code(n).to_string()).collect() }
}

/// The newest `n` runs of the backup history, newest first. `running_elsewhere`: another Konak
/// process (the window, asked from `--mcp`) runs a backup now, so the newest `running` row is that
/// run, left out as the window leaves out its own; older `running` rows were cut off.
pub fn recent_runs(paths: &Paths, n: usize, running_elsewhere: bool) -> Vec<RunSummary> {
    let live = running_elsewhere.then(|| load_file(paths).into_iter().find(|h| h.status == "running").map(|h| h.created_unix)).flatten();
    load_history(paths).iter().filter(|h| live.is_none_or(|t| h.created_unix != t || h.error.as_deref() != Some(INTERRUPTED))).take(n).map(summary).collect()
}

/// The history entry of the run that wrote `file` (`run`'s result): one run's own entry, whatever
/// ran before or after it. File names carry the second they were made and a run never overwrites
/// one (`backup_exists`).
pub fn run_summary(paths: &Paths, file: &Path) -> Option<RunSummary> {
    let file = file.to_string_lossy();
    load_history(paths).iter().find(|h| has_file(&h.status) && same_file(&h.file, &file)).map(summary)
}

/// The result a backup run reports from its final progress `state` and `error` code: `done` is `Ok`,
/// `failed` and `cancelled` carry their code, and no final state at all is `backup_failed`.
pub fn outcome(state: Option<&str>, error: Option<&str>) -> Result<(), String> {
    match state {
        Some("done" | "partial") => Ok(()),
        Some("failed" | "cancelled") => Err(error.unwrap_or("backup_failed").to_string()),
        _ => Err("backup_failed".into()),
    }
}

/// The quick checks `backup_now` answers at once.
pub fn precheck(paths: &Paths) -> Result<(), String> {
    if running() {
        return Err(busy_code());
    }
    if !State::try_load(paths)?.done {
        return Err("backup_not_set_up".into());
    }
    let s = settings::load(paths);
    if s.backup.location.is_none() {
        return Err("backup_no_location".into());
    }
    if !s.backup.password_set {
        return Err("backup_no_password".into());
    }
    Ok(())
}

/// The app whose containers a run has stopped, so a Konak that ended mid-backup starts it again at
/// its next start (`recover`).
fn inflight_file(paths: &Paths) -> PathBuf {
    paths.home.join("backup-inflight.json")
}

/// The app an unfinished backup left stopped, if any (what `recover` will start again).
pub fn inflight_app(paths: &Paths) -> Option<String> {
    let body = std::fs::read(inflight_file(paths)).ok()?;
    serde_json::from_slice::<serde_json::Value>(&body).ok().and_then(|v| v["app"].as_str().map(String::from))
}

/// At start: an app left stopped by a backup that did not finish is started again (unless the user
/// had stopped it). Returns its id.
pub fn recover(paths: &Paths, apps: &dyn Apps) -> Option<String> {
    std::fs::metadata(inflight_file(paths)).ok()?;
    let id = inflight_app(paths);
    if let Some(id) = &id {
        let user_stopped = State::load(paths).apps.iter().find(|a| &a.id == id).is_none_or(|a| a.stopped);
        if !user_stopped {
            let r = apps.start(id);
            crate::log(paths, &format!("backup: {id} was left stopped by an unfinished backup; started again: {r:?}"));
        }
    }
    let _ = std::fs::remove_file(inflight_file(paths));
    id
}

/// One backup run, start to end. `_guard` proves no other run is going on; `scheduled` says who
/// started it (the history keeps it for `last_scheduled`). On failure or cancel the partial file is
/// gone and every app is back in its previous running state. The result is recorded in the history
/// and reported through `host` (`done`, `failed` or `cancelled`). `include` is this run's own choice
/// of what to hold (`None`: the settings' choice); it is never saved, and retention keeps reading the settings.
pub fn run(paths: &Paths, host: &dyn Host, apps: &dyn Apps, _guard: &Guard, log_n: u8, scheduled: bool, include: Option<&settings::Include>) -> Result<PathBuf, Failed> {
    let t0 = Instant::now();
    let _marker = RunMarker::new(paths, "backup");
    let created = now();
    // Before the run reads the password: a change during the run does not mark its file as new.
    let stamp = password_stamp(paths);
    let _live = LiveRun::start(paths, HistoryEntry { file: String::new(), created_unix: created, size_bytes: 0, apps: vec![], status: "running".into(), error: None, detail: None, step: None, skipped: 0, notes: vec![], scheduled, password: None });
    let ctx = Ctx { host, cancel: &CANCEL, total: Cell::new(0), last: Cell::new(None) };
    let mut partial = None;
    let (mut ids, mut done) = (vec![], vec![]);
    let result = run_steps(paths, &ctx, apps, created, log_n, include, &mut partial, &mut ids, &mut done);
    let was_cancelled = result.is_err() && cancelled();
    CANCEL.store(false, Ordering::SeqCst);
    let file_for_history = match (&result, &partial) {
        (Ok((p, _)), _) => p.to_string_lossy().to_string(),
        (Err(_), Some(p)) => p.to_string_lossy().trim_end_matches(PARTIAL).to_string(),
        (Err(_), None) => String::new(),
    };
    if let (Err(_), Some(p)) = (&result, &partial) {
        if let Err(e) = std::fs::remove_file(p) {
            if e.kind() != std::io::ErrorKind::NotFound {
                crate::log(paths, &format!("backup: cannot remove {}: {e}", p.display()));
            }
        }
    }
    let redactor = std::cell::OnceCell::new();
    let redact = |e: &str| redactor.get_or_init(|| apps.redactor()).apply(e);
    let entry = |status: &str, size_bytes: u64, error: Option<String>, detail: Option<String>, step: Option<String>, skipped: u64, notes: Vec<String>| HistoryEntry {
        file: file_for_history.clone(),
        created_unix: created,
        size_bytes,
        apps: ids.clone(),
        status: status.into(),
        error,
        detail,
        step,
        skipped,
        notes,
        scheduled,
        password: stamp.clone(),
    };
    // A manual backup that ends well also stands for a scheduled run still to be tried again.
    if scheduled || result.is_ok() {
        settle_slot(paths, result.is_err() && !was_cancelled, now());
    }
    match &result {
        Ok((p, left_out)) => {
            let size = std::fs::metadata(p).map_or(0, |m| m.len());
            let notes: Vec<String> = left_out.iter().take(NOTES_MAX).map(|n| redact(n)).collect();
            let skipped = left_out.len() as u64;
            crate::log(paths, &format!("backup done: {} ({size} bytes, {:.0} s, {skipped} left out)", p.display(), t0.elapsed().as_secs_f64()));
            record(paths, entry(if skipped > 0 { "partial" } else { "ok" }, size, None, None, None, skipped, notes.clone()));
            host.progress(&Progress { state: "done", step: "done", app: None, done_bytes: Some(ctx.total.get()), total_bytes: Some(ctx.total.get()), error: None, detail: None, skipped: Some(skipped), notes: Some(notes) });
        }
        Err(f) if was_cancelled => {
            crate::log(paths, &format!("backup cancelled at {}{}", f.step, f.app.as_deref().map(|a| format!(" ({a})")).unwrap_or_default()));
            // The apps archived before the cancel, not every app chosen.
            record(paths, HistoryEntry { apps: done.clone(), ..entry("cancelled", 0, Some(CANCELLED.into()), None, Some(f.step.into()), 0, vec![]) });
            host.progress(&Progress { state: "cancelled", step: f.step, app: f.app.clone(), done_bytes: None, total_bytes: None, error: Some(CANCELLED.into()), detail: None, skipped: None, notes: None });
        }
        Err(f) => {
            crate::log(paths, &format!("backup failed at {}{}: {}", f.step, f.app.as_deref().map(|a| format!(" ({a})")).unwrap_or_default(), redact(&f.error)));
            let (error, detail) = crate::redact::code_and_detail(&redact(&f.error), if f.step == "app" { "backup_app_failed" } else { "backup_failed" });
            record(paths, entry("failed", 0, Some(error.clone()), detail.clone(), Some(f.step.into()), 0, vec![]));
            host.progress(&Progress { state: "failed", step: f.step, app: f.app.clone(), done_bytes: None, total_bytes: None, error: Some(error), detail, skipped: None, notes: None });
        }
    }
    result.map(|(p, _)| p)
}

/// Whether an error came from writing the backup file itself (then the file is unusable and the
/// run fails), not from the app or the distro.
fn is_write_error(e: &str) -> bool {
    e.contains("backup_no_space") || e.contains("cannot write the backup file")
}

/// What one written file holds and where it goes: the scheduled and manual backups (`run`, with
/// the settings of the day) and the copy an update makes of one app (`write`).
pub struct CopySpec {
    pub dir: PathBuf,
    pub file_name: String,
    pub passphrase: SecretString,
    /// The installed apps to include, in `state.json` order.
    pub apps: Vec<String>,
    /// The libraries to include (`settings::Include::libraries`).
    pub libraries: Vec<String>,
    /// The apps of `apps` whose content folders are included.
    pub content: Vec<String>,
    /// The age scrypt work factor (`backup_format::SCRYPT_LOG_N`; lower in tests).
    pub log_n: u8,
}

/// The run; on success the backup file and what it left out (from `checksums.json`, plus apps that
/// were archived but did not start again).
#[allow(clippy::too_many_arguments)]
fn run_steps(paths: &Paths, ctx: &Ctx, apps: &dyn Apps, created: u64, log_n: u8, include: Option<&settings::Include>, partial_out: &mut Option<PathBuf>, ids_out: &mut Vec<String>, done_out: &mut Vec<String>) -> Result<(PathBuf, Vec<String>), Failed> {
    ctx.step("prepare", None, 0);
    let state = State::try_load(paths).map_err(|e| fail("prepare", e))?;
    if !state.done {
        return Err(fail("prepare", "backup_not_set_up"));
    }
    let s = settings::load(paths);
    let loc = s.backup.location.clone().ok_or_else(|| fail("prepare", "backup_no_location"))?;
    let pw = settings::password(paths).map_err(|e| fail("prepare", e))?.ok_or_else(|| fail("prepare", "backup_no_password"))?;
    settings::check_location(paths, &loc).map_err(|e| fail("prepare", e))?;
    let dir = PathBuf::from(&loc);
    let chosen = include.unwrap_or(&s.backup.include);
    remove_stale_partials(paths, &dir);
    let local = local_of(created).ok_or_else(|| fail("prepare", "cannot read the local time"))?;
    let spec = CopySpec {
        dir,
        file_name: file_name(local),
        passphrase: pw,
        apps: included(paths, &state, &chosen.apps).iter().map(|a| a.id.clone()).collect(),
        libraries: chosen.libraries.clone(),
        content: chosen.content.clone(),
        log_n,
    };
    let (final_path, left_out) = write_steps(paths, ctx, apps, &spec, &state, &s, created, partial_out, ids_out, done_out)?;
    prune(paths, &spec.dir, s.backup.keep as usize, &spec.passphrase, &final_path, ids_out);
    Ok((final_path, left_out))
}

/// Writes one file of the update's kind: the apps of `spec` (each at rest, as a backup does), never
/// listed in the backup history and never pruned. Fails unless every app is in it whole; a failure
/// leaves no file. The manifest carries this install's `own_proof`, so a restore of it trusts its records.
pub fn write(paths: &Paths, host: &dyn Host, apps: &dyn Apps, spec: &CopySpec) -> Result<PathBuf, Failed> {
    // Nothing cancels a copy: the user's cancel is a backup run's (`CANCEL`).
    let never = AtomicBool::new(false);
    let ctx = Ctx { host, cancel: &never, total: Cell::new(0), last: Cell::new(None) };
    let created = now();
    let state = State::try_load(paths).map_err(|e| fail("prepare", e))?;
    let s = settings::load(paths);
    let (mut partial, mut ids) = (None, vec![]);
    let result = write_steps(paths, &ctx, apps, spec, &state, &s, created, &mut partial, &mut ids, &mut vec![]);
    let remove = |p: &Path| {
        if let Err(e) = std::fs::remove_file(p) {
            if e.kind() != std::io::ErrorKind::NotFound {
                crate::log(paths, &format!("copy: cannot remove {}: {e}", p.display()));
            }
        }
    };
    if let Some(p) = &partial {
        remove(p);
    }
    let (file, left_out) = result?;
    if ids != spec.apps || !left_out.is_empty() {
        remove(&file);
        let why = if left_out.is_empty() { format!("not every app could be copied ({} of {})", ids.join(","), spec.apps.join(",")) } else { left_out.join("; ") };
        return Err(Failed { step: "app", app: spec.apps.first().cloned(), error: why });
    }
    Ok(file)
}

/// The file of `spec`, from the size check to its verified final name; with what it left out.
/// `done_out` gets each app once it is archived (a cancelled run's history names those).
#[allow(clippy::too_many_arguments)]
fn write_steps(paths: &Paths, ctx: &Ctx, apps: &dyn Apps, spec: &CopySpec, state: &State, s: &settings::Settings, created: u64, partial_out: &mut Option<PathBuf>, ids_out: &mut Vec<String>, done_out: &mut Vec<String>) -> Result<(PathBuf, Vec<String>), Failed> {
    let dir = &spec.dir;
    let pw = &spec.passphrase;
    let log_n = spec.log_n;
    let selected: Vec<&InstalledApp> = state.apps.iter().filter(|a| spec.apps.contains(&a.id)).collect();
    *ids_out = selected.iter().map(|a| a.id.clone()).collect();
    let id_refs: Vec<&str> = ids_out.iter().map(String::as_str).collect();
    let sizes = if id_refs.is_empty() { vec![] } else { apps.sizes(&id_refs).map_err(|e| fail("prepare", e))? };
    let (files, mut missing) = user_files(paths, spec, &id_refs);
    // A ticked library that no installed app uses may simply never have been made: not noted.
    missing.retain(|f| f.app.is_some() || state.apps.iter().any(|a| definition_of(paths, &a.id).is_some_and(|m| m.uses_library(f.step))));
    let (mut libraries, mut content) = (BTreeMap::new(), BTreeMap::new());
    for f in &files {
        let bytes = folder_size(&f.root);
        match &f.app {
            Some(id) => *content.entry(id.clone()).or_insert(0) += bytes,
            None => *libraries.entry(f.step.to_string()).or_insert(0) += bytes,
        }
    }
    let app_bytes = |a: &AppSize| a.folder + a.volumes.iter().map(|v| v.bytes).sum::<u64>();
    let total = sizes.iter().map(app_bytes).sum::<u64>() + libraries.values().sum::<u64>() + content.values().sum::<u64>();
    ctx.total.set(total);
    let free = free_space(dir).map_err(|e| fail("prepare", e))?;
    if free < total + SPACE_MARGIN {
        crate::log(paths, &format!("backup: {free} bytes free in {}, about {total} needed", dir.display()));
        return Err(fail("prepare", "backup_no_space"));
    }

    let name = &spec.file_name;
    let final_path = dir.join(name);
    let partial = dir.join(format!("{name}{PARTIAL}"));
    if final_path.exists() {
        return Err(fail("prepare", "backup_exists"));
    }
    let file = std::fs::OpenOptions::new().write(true).create_new(true).open(&partial).map_err(|_| fail("prepare", "settings_location_not_writable"))?;
    *partial_out = Some(partial.clone());

    let ca = [("ca/root.crt", paths.ca_cert()), ("ca/root.key", paths.ca_key())];
    let mut konak_files: Vec<String> = ca.iter().filter(|(_, p)| p.is_file()).map(|(n, _)| n.to_string()).collect();
    konak_files.extend(["state.json".to_string(), "settings.json".to_string()]);
    let mut no_record = vec![];
    let mut manifest = Manifest {
        format: fmt::FORMAT,
        konak_version: env!("CARGO_PKG_VERSION").into(),
        install_id: Some(install_id(paths)),
        own_proof: None,
        created_unix: created,
        apps: selected
            .iter()
            .zip(&sizes)
            .map(|(a, z)| {
                let (record, images, unreadable) = record_of(paths, &a.id);
                if unreadable {
                    no_record.push(format!("apps/{}{RECORD_NOTE}", a.id));
                }
                AppManifest {
                    id: a.id.clone(),
                    name: a.name.clone(),
                    claimed: a.claimed,
                    stopped: a.stopped,
                    size_bytes: app_bytes(z),
                    volumes: z.volumes.iter().map(|v| VolumeManifest { name: v.name.clone(), podman_name: v.podman_name.clone() }).collect(),
                    images,
                    record,
                    older_than_installed: false,
                }
            })
            .collect(),
        libraries,
        content,
        konak_files,
    };
    // Over the manifest as written: its install id, time and every app's record.
    manifest.own_proof = own_proof(paths, &manifest);
    crate::log(paths, &format!("backup started: {} ({} apps, about {total} bytes)", partial.display(), manifest.apps.len()));
    let mut w = Writer::new(BufWriter::with_capacity(1 << 20, file), pw, &manifest, log_n).map_err(|e| fail("prepare", write_error(e)))?;
    for note in no_record {
        w.skip(note);
    }

    ctx.step("konak", None, w.bytes());
    let konak = |e| fail("konak", write_error(e));
    for (rel, path) in &ca {
        if path.is_file() {
            let body = std::fs::read(path).map_err(|e| fail("konak", format!("cannot read {}: {e}", path.display())))?;
            w.add_bytes(&format!("konak/{rel}"), &body, 0o600, created).map_err(konak)?;
        }
    }
    let essentials = serde_json::json!({ "apps": state.apps, "rendered_ports": state.rendered_ports });
    w.add_bytes("konak/state.json", &serde_json::to_vec_pretty(&essentials).unwrap(), 0o600, created).map_err(konak)?;
    let mut stored = s.clone();
    stored.backup.password_set = false;
    w.add_bytes("konak/settings.json", &serde_json::to_vec_pretty(&stored).unwrap(), 0o600, created).map_err(konak)?;

    // The apps first, each at rest; user files after them (see the module comment).
    let mut not_started = vec![];
    // Apps with no data in the file: the history lists only the others, and `inspect` offers only those.
    let mut absent: Vec<String> = vec![];
    let redactor = std::cell::OnceCell::new();
    let redact = |t: &str| redactor.get_or_init(|| apps.redactor()).apply(t);
    // Snapshots whose drop failed: tried once more after the apps, then by the daily prune
    // (`update::prune_snapshots`) or at the next start (`storage.sh ensure`).
    let mut undropped: Vec<(String, String)> = vec![];
    'apps: for z in &sizes {
        let id = z.id.as_str();
        let app_fail = |e: String| Failed { step: "app", app: Some(id.to_string()), error: e };
        let mut left_out = |w: &mut Writer<_>, why: &str| {
            let why = redact(why);
            crate::log(paths, &format!("backup: {id} left out: {why}"));
            w.skip(format!("apps/{id} (left out: {why})"));
            absent.push(id.to_string());
        };
        if ctx.cancelled() {
            return Err(app_fail(CANCELLED.into()));
        }
        ctx.step("app", Some(id), w.bytes());
        let deadline = Instant::now() + BUSY_WAIT;
        while !ctx.host.try_busy(id) {
            if ctx.cancelled() {
                return Err(app_fail(CANCELLED.into()));
            }
            if Instant::now() >= deadline {
                left_out(&mut w, "busy");
                continue 'apps;
            }
            std::thread::sleep(Duration::from_secs(2));
        }
        // Removed since the sizes were taken (the panel or an MCP remove): left out with a note,
        // the other apps are still backed up.
        if !State::try_load(paths).map_err(|e| fail("app", e))?.apps.iter().any(|a| a.id == id) {
            ctx.host.release(id, &Ok(()));
            crate::log(paths, &format!("backup: {id} was removed during the backup; left out"));
            w.skip(format!("apps/{id} (removed during the backup)"));
            absent.push(id.to_string());
            continue;
        }
        let before = w.bytes();
        // Stopped only while its snapshot is taken; its state is then read from the snapshot while
        // it runs again, and the snapshot goes whatever the read did (a Konak that ends first leaves
        // it to `storage.sh ensure`, which removes it at the next start).
        // Named volumes (only an older install record has them) are not in the snapshot: an app
        // with any is archived whole while it is stopped, as before snapshots.
        let mut snapshot = None;
        let mut read_stopped = None;
        // Only an app the run stops gets the marker that has the next start start it again (a
        // Konak that ends while it is stopped would leave it so); without the marker it is not stopped.
        let mark = || settings::write_atomic(&inflight_file(paths), serde_json::json!({ "app": id }).to_string().as_bytes()).map_err(|e| format!("cannot record the backup in progress: {e}"));
        let stopped = with_stopped_then(apps, id, mark, || {
            let name = apps.snapshot(id)?;
            if !z.volumes.is_empty() {
                read_stopped = Some(archive_app(apps, ctx, &mut w, z, &name, created));
            }
            snapshot = Some(name);
            Ok(())
        });
        let _ = std::fs::remove_file(inflight_file(paths));
        let mut archived = false;
        let result = match snapshot {
            None => stopped,
            Some(name) => {
                let read = match read_stopped {
                    Some(r) => r,
                    None => archive_app(apps, ctx, &mut w, z, &name, created),
                };
                if let Err(e) = apps.drop_snapshot(id, &name) {
                    crate::log(paths, &format!("backup: snapshot {name} of {id} not deleted, tried again at the end of the run: {}", redact(&e)));
                    undropped.push((id.to_string(), name.clone()));
                }
                archived = read.is_ok();
                match (read, stopped) {
                    (Ok(()), s) => s,
                    (Err(r), Ok(())) => Err(r),
                    (Err(r), Err(s)) => Err(format!("{r}; {s}")),
                }
            }
        };
        // A cancel is not the app's failure; one whose restart failed too (text after the code) is.
        let user_cancel = matches!(&result, Err(e) if e.ends_with(CANCELLED));
        ctx.host.release(id, if user_cancel { &Ok(()) } else { &result });
        if result.is_ok() || archived {
            done_out.push(id.to_string());
        }
        match result {
            Ok(()) => {}
            Err(e) if ctx.cancelled() => return Err(app_fail(e)),
            // Its data is all in the file; the app is reported failed through `release`.
            Err(e) if archived => {
                let e = redact(&e);
                // `e` says it: "<id> did not start again: ..." (`with_stopped`).
                crate::log(paths, &format!("backup: {id} was backed up, but {e}"));
                not_started.push(format!("apps/{id} (backed up, but {e})"));
            }
            // Nothing of it was written (it could not be stopped or snapshotted, the distro could not list it):
            // the file stays whole without it.
            Err(e) if w.bytes() == before && !is_write_error(&e) => left_out(&mut w, &e),
            Err(e) => return Err(app_fail(e)),
        }
    }

    for (id, name) in &undropped {
        match apps.drop_snapshot(id, name) {
            Ok(()) => crate::log(paths, &format!("backup: snapshot {name} of {id} deleted on the second try")),
            Err(e) => crate::log(paths, &format!("backup: snapshot {name} of {id} still not deleted, removed by the daily prune or at the next start: {}", redact(&e))),
        }
    }

    // A chosen folder that is missing (renamed, its disk gone) is named, so the run is partial and
    // retention never quietly replaces the backups that still hold its files.
    for f in &missing {
        if !f.app.as_ref().is_some_and(|a| absent.contains(a)) {
            crate::log(paths, &format!("backup: {} left out: its folder is missing", f.prefix));
            w.skip(format!("{} (folder missing: left out)", f.prefix));
        }
    }
    for f in &files {
        // An app left out of the file is left out with its files: they would come back without it.
        if f.app.as_ref().is_some_and(|a| absent.contains(a)) {
            continue;
        }
        let (step, label, root, app) = (f.step, f.prefix.as_str(), &f.root, f.app.as_deref());
        ctx.step(step, app, w.bytes());
        let mut skipped = vec![];
        walk(root, &mut skipped, label, &mut |rel, abs, meta| {
            if ctx.cancelled() {
                return Err(CANCELLED.into());
            }
            let mtime = meta.modified().ok().and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
            // Never through a link swapped in since the folder was listed.
            match crate::paths::open_plain_file(abs) {
                Ok(None) => w.skip(format!("{label}/{rel} (not a plain file: left out)")),
                Ok(Some(f)) => {
                    let r = std::io::BufReader::with_capacity(1 << 20, Cancellable(f, ctx.cancel));
                    let whole = w.add_reader(&format!("{label}/{rel}"), meta.len(), r, 0o644, mtime).map_err(write_error)?;
                    // A file still being written (an upload) grew or changed after its size was
                    // taken: what was archived is its start only. (One that shrank is flagged by
                    // the writer.)
                    if whole && changed_since(abs, meta) {
                        w.skip(format!("{label}/{rel} (changed while it was read)"));
                    }
                }
                Err(e) => w.skip(format!("{label}/{rel} (unreadable: {e})")),
            }
            ctx.bytes(step, app, w.bytes());
            Ok(())
        })
        .map_err(|e| fail(step, e))?;
        if !skipped.is_empty() {
            crate::log(paths, &format!("backup: {} entries of {label} left out, e.g. {}", skipped.len(), skipped[0]));
        }
        for s in skipped {
            w.skip(s);
        }
    }

    let (buf, sums) = w.finish(created).map_err(|e| fail("finish", write_error(e)))?;
    let file = buf.into_inner().map_err(|e| fail("finish", write_error(e.into_error())))?;
    file.sync_all().map_err(|e| fail("finish", write_error(e)))?;
    drop(file);
    if !sums.skipped.is_empty() {
        crate::log(paths, &format!("backup: {} entries (apps or files) left out or changed while read", sums.skipped.len()));
    }

    // The whole file read back (decrypted, every checksum) before it gets its final name.
    ctx.step("verify", None, ctx.total.get());
    let b = fmt::open(&partial, pw).map_err(|e| fail("verify", e.to_string()))?;
    let read_back = b.manifest.clone();
    b.for_each_entry(|_, _, _| if ctx.cancelled() { Err(CANCELLED.into()) } else { Ok(()) }).map_err(|e| fail("verify", e.to_string()))?;
    if read_back != manifest {
        return Err(fail("verify", "backup_damaged: the manifest read back differs"));
    }

    ctx.step("finish", None, ctx.total.get());
    std::fs::rename(&partial, &final_path).map_err(|e| fail("finish", format!("cannot rename the finished backup: {e}")))?;
    *partial_out = None;
    let mut left_out = sums.skipped;
    left_out.extend(not_started);
    ids_out.retain(|i| !absent.contains(i));
    Ok((final_path, left_out))
}

/// One Windows folder of user files a run copies: `prefix` names its entries (`content/<id>/<VAR>`,
/// or the library's name), `step` is the progress step (`content`, or the library's name).
struct UserFolder {
    prefix: String,
    step: &'static str,
    /// The app whose content it is; `None` for a library.
    app: Option<String>,
    root: PathBuf,
}

/// This PC's content folders of app `id`, by storage variable: from its install record (the
/// folders it was given), else the catalog entry's defaults; none for an app neither knows.
pub(crate) fn content_folders(paths: &Paths, id: &str) -> BTreeMap<String, String> {
    definition_of(paths, id).map(|def| crate::records::local_storage_paths(paths, &def)).unwrap_or_default()
}

/// The app's definition: its install record's, else the catalog's.
fn definition_of(paths: &Paths, id: &str) -> Option<crate::catalog::Manifest> {
    match crate::records::load(paths, id) {
        Ok(crate::records::Loaded::Known(r)) => Some(r.definition),
        _ => crate::catalog::get(id).cloned(),
    }
}

/// The user files of `spec`, in the order they are written: the content folders of each chosen
/// app among `ids` (the apps in the file), then each chosen library once. The folders that exist
/// now, and the chosen ones that do not.
fn user_files(paths: &Paths, spec: &CopySpec, ids: &[&str]) -> (Vec<UserFolder>, Vec<UserFolder>) {
    let mut all = vec![];
    for id in ids.iter().filter(|id| spec.content.iter().any(|c| c == *id)) {
        for (var, folder) in content_folders(paths, id) {
            all.push(UserFolder { prefix: format!("content/{id}/{var}"), step: "content", app: Some(id.to_string()), root: PathBuf::from(folder) });
        }
    }
    for library in crate::catalog::LIBRARIES.iter().filter(|l| spec.libraries.iter().any(|c| c == *l)) {
        if let Some(root) = paths.library(library) {
            all.push(UserFolder { prefix: library.to_string(), step: library, app: None, root: root.clone() });
        }
    }
    all.into_iter().partition(|f| f.root.is_dir())
}

/// What each user-file choice of the Settings page would add to a backup now (`user_file_sizes`):
/// every library, and the content folders of each installed app that has any; `None` when the
/// folder does not exist (yet).
#[derive(Serialize, Clone, Debug, PartialEq, Default)]
pub struct UserFileSizes {
    pub libraries: BTreeMap<String, Option<u64>>,
    pub content: BTreeMap<String, Option<u64>>,
}

/// Walks every folder, so it takes a while on a large library: call it off the UI thread.
pub fn user_file_sizes(paths: &Paths) -> UserFileSizes {
    let size_of = |p: &Path| p.is_dir().then(|| folder_size(p));
    let libraries = crate::catalog::LIBRARIES.iter().map(|l| (l.to_string(), paths.library(l).and_then(|p| size_of(p)))).collect();
    let mut content = BTreeMap::new();
    for a in State::load(paths).apps {
        let folders = content_folders(paths, &a.id);
        if folders.is_empty() {
            continue;
        }
        let sizes: Vec<Option<u64>> = folders.values().map(|f| size_of(Path::new(f))).collect();
        let total = sizes.iter().any(Option::is_some).then(|| sizes.iter().flatten().sum());
        content.insert(a.id, total);
    }
    UserFileSizes { libraries, content }
}

/// The file's size or write time differs from `meta` (taken before it was read).
fn changed_since(path: &Path, meta: &std::fs::Metadata) -> bool {
    match std::fs::metadata(path) {
        Ok(now) => now.len() != meta.len() || now.modified().ok() != meta.modified().ok(),
        Err(_) => true,
    }
}

/// Streams one app's folder (from its snapshot `snapshot`) and named volumes out of the distro into
/// the archive.
fn archive_app<W: Write>(apps: &dyn Apps, ctx: &Ctx, w: &mut Writer<W>, z: &AppSize, snapshot: &str, mtime: u64) -> Result<(), String> {
    let id = z.id.as_str();
    let not_files = apps.not_files(id, snapshot)?;
    for entry in not_files.iter().take(NOT_FILES_NAMED) {
        match entry.strip_prefix(NESTED_MARK) {
            Some(nested) => w.skip(format!("apps/{id}/{nested}{NESTED_NOTE}")),
            None => w.skip(format!("apps/{id}/{entry}{NOT_FILE_NOTE}")),
        }
    }
    if not_files.len() > NOT_FILES_NAMED {
        w.skip(format!("apps/{id} ({} more entries that are not files or folders: left out)", not_files.len() - NOT_FILES_NAMED));
    }
    apps.read_folder(id, snapshot, &mut |out| w.add_stream(&format!("apps/{id}/folder"), Cancellable(out, ctx.cancel), mtime, &mut |n| ctx.bytes("app", Some(id), n)).map(|_| ()).map_err(write_error))
        .map_err(|e| format!("archiving the folder of {id} failed: {e}"))?;
    for v in &z.volumes {
        apps.read_volume(&v.podman_name, &mut |out| w.add_stream(&format!("apps/{id}/volumes/{}", v.name), Cancellable(out, ctx.cancel), mtime, &mut |n| ctx.bytes("app", Some(id), n)).map(|_| ()).map_err(write_error))
            .map_err(|e| format!("exporting volume {} of {id} failed: {e}", v.podman_name))?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Makers racing for the first install key all end with the one key stored: the losers of
    /// the create-new link read the winner's, never replace it.
    /// "Back up now" and a restore that cannot start name what holds the run guard, not always a backup.
    #[test]
    fn the_busy_code_names_the_run_that_holds_the_guard() {
        assert_eq!(busy_code_for(Some("backup")), "backup_running");
        assert_eq!(busy_code_for(Some("restore")), "restore_running");
        assert_eq!(busy_code_for(Some("update")), "update_running");
        assert_eq!(busy_code_for(Some("recover")), "backup_housekeeping");
        assert_eq!(busy_code_for(None), "backup_running");
    }

    #[test]
    fn racing_makers_of_the_install_key_get_one_key() {
        let paths = crate::settings::tests::temp_paths("install-key-race");
        std::fs::create_dir_all(&paths.home).unwrap();
        let start = std::sync::Barrier::new(8);
        let keys: Vec<[u8; 32]> = std::thread::scope(|s| {
            let makers: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| {
                        start.wait();
                        *install_key(&paths, true).expect("a key").expose_secret()
                    })
                })
                .collect();
            makers.into_iter().map(|m| m.join().unwrap()).collect()
        });
        let stored = install_key(&paths, false).map(|k| *k.expose_secret());
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(keys.iter().all(|k| Some(*k) == stored), "every maker got the stored key");
    }
    use time::macros::datetime;

    /// Apps without a distro: `sizes` as given, and every folder and volume stream is `data`.
    /// `on_read` hears `folder <id>` / `volume <podman name>` before each stream is handed over.
    struct FakeApps {
        running: bool,
        fail_stop: bool,
        /// Only this app's stop fails.
        fail_stop_of: Option<&'static str>,
        fail_start: bool,
        /// Appended to a failed stop's text (docker-compose output).
        stop_detail: &'static str,
        calls: RefCell<Vec<String>>,
        sizes: Vec<AppSize>,
        data: Vec<u8>,
        on_read: Option<ReadHook>,
        /// What `not_files` names for every app.
        not_files: Vec<String>,
        /// Every app's folder read fails.
        fail_read: bool,
        /// `snapshot` fails (as storage.sh's exit 5 maps it).
        fail_snapshot: bool,
        /// How many `drop_snapshot` calls fail first.
        drop_fails: std::cell::Cell<u32>,
        /// `sizes` fails with this text.
        sizes_error: Option<String>,
    }

    type ReadHook = Box<dyn Fn(&str)>;
    /// What was read, and the inflight marker's app at that moment.
    type Seen = std::rc::Rc<RefCell<Vec<(String, Option<String>)>>>;

    impl FakeApps {
        fn new(running: bool) -> Self {
            FakeApps { running, fail_stop: false, fail_stop_of: None, fail_start: false, stop_detail: "", calls: RefCell::new(vec![]), sizes: vec![], data: b"tar".to_vec(), on_read: None, not_files: vec![], fail_read: false, fail_snapshot: false, drop_fails: std::cell::Cell::new(0), sizes_error: None }
        }
        fn read(&self, what: String, read: &mut dyn FnMut(&mut dyn std::io::Read) -> Result<(), String>) -> Result<(), String> {
            if let Some(f) = &self.on_read {
                f(&what);
            }
            self.calls.borrow_mut().push(format!("read {what}"));
            read(&mut self.data.as_slice())
        }
    }

    impl Apps for FakeApps {
        fn running(&self, id: &str) -> Result<bool, String> {
            self.calls.borrow_mut().push(format!("running {id}"));
            Ok(self.running)
        }
        fn stop(&self, id: &str) -> Result<(), String> {
            self.calls.borrow_mut().push(format!("stop {id}"));
            if self.fail_stop || self.fail_stop_of == Some(id) { Err(format!("stop failed{}", self.stop_detail)) } else { Ok(()) }
        }
        fn start(&self, id: &str) -> Result<(), String> {
            self.calls.borrow_mut().push(format!("start {id}"));
            if self.fail_start { Err("start failed".into()) } else { Ok(()) }
        }
        fn sizes(&self, ids: &[&str]) -> Result<Vec<AppSize>, String> {
            if let Some(e) = &self.sizes_error {
                return Err(e.clone());
            }
            Ok(self.sizes.iter().filter(|s| ids.contains(&s.id.as_str())).cloned().collect())
        }
        fn snapshot(&self, id: &str) -> Result<String, String> {
            self.calls.borrow_mut().push(format!("snapshot {id}"));
            if self.fail_snapshot { Err("storage_not_ready".into()) } else { Ok("backup-1".into()) }
        }
        fn drop_snapshot(&self, id: &str, name: &str) -> Result<(), String> {
            self.calls.borrow_mut().push(format!("drop {id}@{name}"));
            let fails = self.drop_fails.get();
            if fails > 0 {
                self.drop_fails.set(fails - 1);
                return Err("Could not destroy subvolume: Device or resource busy".into());
            }
            Ok(())
        }
        fn not_files(&self, _: &str, _: &str) -> Result<Vec<String>, String> {
            Ok(self.not_files.clone())
        }
        fn read_folder(&self, id: &str, snapshot: &str, read: &mut dyn FnMut(&mut dyn std::io::Read) -> Result<(), String>) -> Result<(), String> {
            if self.fail_read {
                self.calls.borrow_mut().push(format!("read folder {id}@{snapshot}"));
                return Err("tar failed".into());
            }
            self.read(format!("folder {id}@{snapshot}"), read)
        }
        fn read_volume(&self, podman_name: &str, read: &mut dyn FnMut(&mut dyn std::io::Read) -> Result<(), String>) -> Result<(), String> {
            self.read(format!("volume {podman_name}"), read)
        }
        fn redactor(&self) -> crate::redact::Redactor {
            crate::redact::Redactor::new(vec![FAKE_SECRET.into()])
        }
    }

    /// A secret of an installed app, as `FakeApps::redactor` knows it.
    const FAKE_SECRET: &str = "s3cret-of-the-app";

    #[test]
    fn apps_come_back_to_their_previous_state() {
        // Running: stopped for the archive, started again, also when the archive fails.
        let a = FakeApps::new(true);
        assert_eq!(with_stopped(&a, "nextcloud", || Ok(5)), Ok(5));
        assert_eq!(*a.calls.borrow(), ["running nextcloud", "stop nextcloud", "start nextcloud"]);
        let a = FakeApps::new(true);
        let r: Result<(), String> = with_stopped(&a, "nextcloud", || Err("disk full".into()));
        assert_eq!(r.unwrap_err(), "disk full");
        assert_eq!(*a.calls.borrow(), ["running nextcloud", "stop nextcloud", "start nextcloud"]);
        // Stopped by the user: never started.
        let a = FakeApps::new(false);
        let r: Result<(), String> = with_stopped(&a, "jellyfin", || Err("x".into()));
        assert!(r.is_err());
        assert_eq!(*a.calls.borrow(), ["running jellyfin"]);
        // A failed stop is undone; the archive does not run.
        let a = FakeApps { fail_stop: true, ..FakeApps::new(true) };
        let ran = Cell::new(false);
        let r = with_stopped(&a, "immich", || {
            ran.set(true);
            Ok(())
        });
        assert!(r.is_err() && !ran.get());
        assert_eq!(*a.calls.borrow(), ["running immich", "stop immich", "start immich"]);
        // A start that fails after a good archive is still a failure, and says so.
        let a = FakeApps { fail_start: true, ..FakeApps::new(true) };
        let e = with_stopped(&a, "vaultwarden", || Ok(())).unwrap_err();
        assert!(e.contains("did not start again") && e.contains("start failed"), "{e}");
    }

    /// An app started again after its snapshot counts as started once its port answers within its
    /// health time, as after an install; one that never answers is a start that failed.
    #[test]
    fn a_restarted_app_must_answer_on_its_port() {
        let tries = Cell::new(0);
        let third = |_: u16| {
            tries.set(tries.get() + 1);
            tries.get() >= 3
        };
        assert_eq!(answering("nextcloud", 17100, Duration::from_secs(30), Duration::ZERO, &third, &|| false), Ok(()));
        assert_eq!(tries.get(), 3);
        let e = answering("nextcloud", 17100, Duration::ZERO, Duration::ZERO, &|_| false, &|| false).unwrap_err();
        assert!(e.contains("did not answer") && e.contains("17100"), "{e}");
    }

    /// Audit X5 (a): a Cancel ends the wait at the next try; the app was started.
    #[test]
    fn a_cancel_ends_the_wait_for_a_restarted_app() {
        let t0 = Instant::now();
        let r = answering("nextcloud", 17100, Duration::from_secs(5), Duration::from_millis(10), &|_| false, &|| true);
        assert_eq!(r, Ok(()));
        assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
    }

    /// Audit X5 (b, c): a start waits for the app's port only when this process saw it answer just
    /// before it stopped it. One that did not answer then (it was unhealthy before the backup) is not
    /// held for its whole health time, nor reported as not started; an app Konak's start brings
    /// back after a cut-off backup (`recover`) is not waited for under the run guard.
    #[test]
    fn a_start_waits_only_for_an_app_that_answered_before_its_stop() {
        note_answered("x5-healthy", true);
        note_answered("x5-unhealthy", false);
        let healthy = wait_after_start("x5-healthy");
        let again = wait_after_start("x5-healthy");
        assert!(healthy, "it answered before the stop");
        assert!(!again, "the note is used once");
        assert!(!wait_after_start("x5-unhealthy"));
        assert!(!wait_after_start("x5-never-stopped"), "nothing noted: Konak's start");
    }

    fn sched(kind: &str, time: &str, weekday: u8) -> Schedule {
        Schedule { kind: kind.into(), time: time.into(), weekday }
    }

    #[test]
    fn schedule_decisions() {
        let daily = sched("daily", "03:00", 0);
        // 2026-11-26 is a Thursday.
        let yesterday_run = datetime!(2026-11-25 03:00:05);
        assert!(!due(&daily, yesterday_run, datetime!(2026-11-26 02:59:59)));
        assert!(due(&daily, yesterday_run, datetime!(2026-11-26 03:00:00)));
        assert!(!due(&daily, datetime!(2026-11-26 03:00:10), datetime!(2026-11-26 23:00)), "once per slot");
        // The PC was off for three days: one run at the next start, even before today's slot.
        assert!(due(&daily, datetime!(2026-11-22 03:00:30), datetime!(2026-11-26 01:00)));
        // Set at 14:00: the first run is the next 03:00.
        assert!(!due(&daily, datetime!(2026-11-26 14:00), datetime!(2026-11-26 23:59)));
        assert!(due(&daily, datetime!(2026-11-26 14:00), datetime!(2026-11-27 03:00)));

        let sunday = sched("weekly", "22:30", 0);
        assert_eq!(latest_slot(&sunday, datetime!(2026-11-26 12:00)), Some(datetime!(2026-11-22 22:30)));
        assert_eq!(latest_slot(&sunday, datetime!(2026-11-22 22:29)), Some(datetime!(2026-11-15 22:30)));
        assert_eq!(latest_slot(&sunday, datetime!(2026-11-22 22:30)), Some(datetime!(2026-11-22 22:30)));
        assert!(!due(&sunday, datetime!(2026-11-23 09:00), datetime!(2026-11-29 22:29)));
        assert!(due(&sunday, datetime!(2026-11-23 09:00), datetime!(2026-11-29 22:30)));
        // Thursday is 4.
        assert_eq!(latest_slot(&sched("weekly", "00:00", 4), datetime!(2026-11-26 00:00)), Some(datetime!(2026-11-26 00:00)));

        assert!(!due(&sched("off", "03:00", 0), datetime!(2020-01-01 00:00), datetime!(2026-11-26 12:00)));
        assert!(!due(&sched("daily", "bad", 0), datetime!(2020-01-01 00:00), datetime!(2026-11-26 12:00)));
        assert!(!due(&sched("weekly", "03:00", 9), datetime!(2020-01-01 00:00), datetime!(2026-11-26 12:00)));
    }

    #[test]
    fn local_time_and_names() {
        let t = local_of(1_795_000_000).unwrap();
        assert!(t.year() == 2026 || t.year() == 2027);
        assert_eq!(file_name(datetime!(2026-11-26 03:04:05)), "konak-20261126-030405.konakbackup");
        assert!(is_backup_name("konak-20261126-030405.konakbackup"));
        for bad in ["konak-20261126-030405.konakbackup.partial", "konak-2026112-030405.konakbackup", "Konak-20261126-030405.konakbackup", "konak-20261126x030405.konakbackup", "my.konakbackup"] {
            assert!(!is_backup_name(bad), "{bad}");
        }
        assert!(is_partial_name("konak-20261126-030405.konakbackup.partial"));
    }

    #[test]
    fn sizes_are_parsed() {
        let text = "F nextcloud 4096\nV nextcloud nextcloud_db db 1000\nV nextcloud nextcloud_nextcloud nextcloud 2000\nF immich 50\nV immich immich_model-cache model-cache 999999\ntime=\"x\" level=warning msg=\"y\"\nend\n";
        let s = parse_sizes(text, &["nextcloud", "immich"]).unwrap();
        assert_eq!(s[0].folder, 4096);
        assert_eq!(s[0].volumes.iter().map(|v| (v.podman_name.as_str(), v.name.as_str(), v.bytes)).collect::<Vec<_>>(), [("nextcloud_db", "db", 1000), ("nextcloud_nextcloud", "nextcloud", 2000)]);
        assert_eq!((s[1].folder, s[1].volumes.len()), (50, 1));
        assert!(parse_sizes("F nextcloud 1\n", &["nextcloud"]).is_err(), "no end line");
        assert!(parse_sizes("V nextcloud x Bad/Name 1\nend\n", &["nextcloud"]).is_err());
    }

    /// The run guard, once another test (backup's or restore's) has let it go.
    pub(crate) fn test_guard() -> Guard {
        loop {
            match Guard::acquire("backup") {
                Ok(g) => return g,
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("konak-backup-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// The list does not open a saved location the share check refuses (opening a share signs in to
    /// its host): it shows the history and one row that says why the files are not listed. A local
    /// folder reached by a device path stands in for a share here, so nothing goes on the network.
    #[test]
    fn list_does_not_open_a_location_off_the_local_network() {
        let paths = crate::settings::tests::temp_paths("list-not-lan");
        let dir = temp_dir("list-not-lan");
        std::fs::write(dir.join("konak-20260101-000000.konakbackup"), fmt::MAGIC).unwrap();
        let device = format!(r"\\?\GLOBALROOT\GLOBAL??\{}", dir.to_string_lossy());
        assert!(settings::remote_unc(&device), "the share check refuses the device path");
        let mut s = settings::Settings::default();
        s.backup.location = Some(device);
        // Saved by an older Konak: a save now refuses the location.
        settings::write_atomic(&paths.home.join("settings.json"), serde_json::to_string(&s).unwrap().as_bytes()).unwrap();
        record(&paths, HistoryEntry { file: String::new(), created_unix: 7, size_bytes: 0, apps: vec![], status: "failed".into(), error: Some("settings_location_not_lan".into()), detail: None, step: None, skipped: 0, notes: vec![], scheduled: true, password: None });
        let listed = list(&paths);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&paths.home);
        let rows: Vec<(&str, &str, Option<&str>)> = listed.iter().map(|e| (e.status, e.file.as_str(), e.error.as_deref())).collect();
        assert_eq!(rows, [("location_not_lan", "", Some("settings_location_not_lan")), ("failed", "", Some("settings_location_not_lan"))]);
    }

    /// A folder of a user folder swapped for a junction after its parent was listed is left out,
    /// not followed: the walk opens each folder never through a link and checks it on the handle.
    #[test]
    fn a_folder_swapped_for_a_junction_during_the_walk_is_not_followed() {
        let base = temp_dir("walk-swap");
        let (root, outside) = (base.join("Photos"), base.join("outside"));
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(root.join("sub").join("a.jpg"), b"a").unwrap();
        std::fs::write(root.join("z.txt"), b"z").unwrap();
        std::fs::write(outside.join("secret.txt"), b"s").unwrap();
        let (mut seen, mut skipped) = (vec![], vec![]);
        let r = walk(&root, &mut skipped, "photos", &mut |rel, _, _| {
            // Files are taken while their folder is listed; `sub` comes after `z.txt`.
            if rel == "z.txt" {
                std::fs::rename(root.join("sub"), root.join("sub-real")).unwrap();
                let out = shell::run("cmd.exe", &["/c", "mklink", "/J", &root.join("sub").to_string_lossy(), &outside.to_string_lossy()]);
                assert!(out.ok, "{}", out.text);
            }
            seen.push(rel.to_string());
            Ok(())
        });
        let _ = std::fs::remove_dir(root.join("sub"));
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(r, Ok(()));
        assert_eq!(seen, ["z.txt"], "skipped: {skipped:?}");
    }

    /// While the files of a folder are read, the folder (and every one above it) cannot be renamed
    /// or replaced: the walk holds it open without delete sharing.
    #[test]
    fn the_folder_being_read_is_held() {
        let base = temp_dir("walk-held");
        let root = base.join("Photos");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub").join("a.jpg"), b"a").unwrap();
        let mut moved = None;
        let r = walk(&root, &mut vec![], "photos", &mut |_, _, _| {
            moved = Some(std::fs::rename(root.join("sub"), root.join("sub-moved")).is_ok());
            Ok(())
        });
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!((r, moved), (Ok(()), Some(false)));
    }

    /// A file of a user folder that is a link is never read through it, even when it was swapped
    /// in after the folder was listed: it is opened without following links and checked.
    #[test]
    fn a_link_in_place_of_a_file_is_not_read() {
        let base = temp_dir("walk-file-link");
        let dir = base.join("Photos");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(base.join("secret.txt"), b"s").unwrap();
        // A file symlink needs Developer Mode or admin rights; without them there is nothing to test.
        if std::os::windows::fs::symlink_file(base.join("secret.txt"), dir.join("a.jpg")).is_err() {
            let _ = std::fs::remove_dir_all(&base);
            eprintln!("no symlink rights here");
            return;
        }
        let opened = crate::paths::open_plain_file(&dir.join("a.jpg")).map(|f| f.is_some());
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(opened.ok(), Some(false));
    }

    #[test]
    fn retention_prunes_only_konak_files() {
        use crate::backup_format::tests::{manifest, pw, write_sample};
        let paths = crate::settings::tests::temp_paths("retention");
        let dir = temp_dir("retention");
        let (pw_now, t) = ("the backup password", now());
        let day = 86_400;
        let ours = |created: u64| Manifest { install_id: Some(install_id(&paths)), ..manifest(created) };
        // Real backups of this install, made with the current password: (name, created).
        let real = [
            ("konak-20261120-030000.konakbackup", t - 4 * day),
            ("konak-20261121-030000.konakbackup", t - 3 * day),
            ("konak-20261122-030000.konakbackup", t - 2 * day),
            ("konak-20261123-030000.konakbackup", t - day),
        ];
        for (n, created) in real {
            write_sample(&dir.join(n), pw_now, &ours(created), b"x");
        }
        // The one this run wrote, older by its manifest than the others (a clock that went back):
        // still never deleted.
        let written = dir.join("konak-20261124-030000.konakbackup");
        write_sample(&written, pw_now, &ours(t - 10 * day), b"x");
        // Old, but made with another password: not deleted, not counted.
        write_sample(&dir.join("konak-20261101-030000.konakbackup"), "an earlier password", &ours(t - 30 * day), b"x");
        // Old, same password, but another install's (a shared NAS folder), or without an id and
        // unknown to this install's history (copied in by hand): not deleted, not counted.
        write_sample(&dir.join("konak-20261104-030000.konakbackup"), pw_now, &Manifest { install_id: Some("0".repeat(32)), ..manifest(t - 20 * day) }, b"x");
        write_sample(&dir.join("konak-20261105-030000.konakbackup"), pw_now, &manifest(t - 20 * day), b"x");
        // Planted: names far in the future with only the magic line, and one that opens but claims
        // a future time. None of them takes a place or is deleted.
        for i in 1..=7 {
            std::fs::write(dir.join(format!("konak-9999010{i}-000000.konakbackup")), fmt::MAGIC).unwrap();
        }
        write_sample(&dir.join("konak-20991231-000000.konakbackup"), pw_now, &ours(t + 365 * day), b"x");
        // Konak's name without Konak's content, and other files: never touched.
        std::fs::write(dir.join("konak-20261102-030000.konakbackup"), b"not a backup").unwrap();
        std::fs::write(dir.join("holiday.jpg"), b"jpg").unwrap();
        std::fs::write(dir.join("konak-20261103-030000.konakbackup.old"), fmt::MAGIC).unwrap();
        let deleted = prune(&paths, &dir, 3, &pw(pw_now), &written, &[]);
        let left: Vec<String> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&paths.home);
        // keep 3: the written one plus the two newest real ones.
        assert_eq!(deleted, ["konak-20261121-030000.konakbackup", "konak-20261120-030000.konakbackup"]);
        assert!(left.contains(&"konak-20261124-030000.konakbackup".to_string()));
        assert!(left.contains(&"konak-20261123-030000.konakbackup".to_string()) && left.contains(&"konak-20261122-030000.konakbackup".to_string()));
        assert_eq!(left.len(), 19 - 2, "only the two oldest real ones are gone: {left:?}");
        assert!(left.contains(&"konak-20261104-030000.konakbackup".to_string()) && left.contains(&"konak-20261105-030000.konakbackup".to_string()));
        assert_eq!(prune_candidates(vec![("a".into(), 1), ("b".into(), 3), ("c".into(), 2)], 1), ["c", "a"]);
        assert!(prune_candidates(vec![("a".into(), 1)], 5).is_empty());
    }

    /// A run made while the install id could not be read carries an id made for that run only; it
    /// is still this install's file, by its history entry, and is pruned like the others.
    #[test]
    fn retention_counts_a_file_of_this_installs_history_whatever_its_id() {
        use crate::backup_format::tests::{manifest, pw, write_sample};
        let paths = crate::settings::tests::temp_paths("retention-id");
        let dir = temp_dir("retention-id");
        let (pw_now, t, day) = ("the backup password", now(), 86_400);
        let old = dir.join("konak-20261120-030000.konakbackup");
        write_sample(&old, pw_now, &Manifest { install_id: Some("1".repeat(32)), ..manifest(t - 3 * day) }, b"x");
        record(&paths, HistoryEntry { file: old.to_string_lossy().to_string(), created_unix: t - 3 * day, size_bytes: 1, apps: vec![], status: "ok".into(), error: None, detail: None, step: None, skipped: 0, notes: vec![], scheduled: true, password: None });
        let written = dir.join("konak-20261123-030000.konakbackup");
        write_sample(&written, pw_now, &Manifest { install_id: Some(install_id(&paths)), ..manifest(t) }, b"x");
        let deleted = prune(&paths, &dir, 1, &pw(pw_now), &written, &[]);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(deleted, ["konak-20261120-030000.konakbackup"]);
    }

    /// Newer runs that left something out (a folder on an unplugged drive, a busy app) never push
    /// out the newest file that still holds it: each installed app and each ticked folder keeps one
    /// file, beyond `keep` if need be.
    #[test]
    fn retention_keeps_the_newest_file_of_what_later_runs_left_out() {
        use crate::backup_format::tests::{manifest, pw, write_sample};
        let paths = crate::settings::tests::temp_paths("retention-partial");
        let dir = temp_dir("retention-partial");
        let (pw_now, t, day) = ("the backup password", now(), 86_400);
        let st = State { apps: ["nextcloud", "vaultwarden"].iter().map(|id| serde_json::from_value(serde_json::json!({"id": id, "name": id, "installed_unix": 1})).unwrap()).collect(), ..State::default() };
        st.save(&paths);
        settings::update(&paths, |s| s.backup.include.content = vec!["nextcloud".into()]).unwrap();
        let app = |id: &str| AppManifest { id: id.into(), ..manifest(0).apps[0].clone() };
        let ours = |created: u64, apps: &[&str], content: bool| Manifest {
            install_id: Some(install_id(&paths)),
            apps: apps.iter().map(|a| app(a)).collect(),
            content: if content { BTreeMap::from([("nextcloud".to_string(), 5)]) } else { BTreeMap::new() },
            ..manifest(created)
        };
        let name = |d: u64| format!("konak-202611{d:02}-030000.konakbackup");
        let entry = |file: &Path, created: u64, apps: &[&str], status: &str| HistoryEntry { file: file.to_string_lossy().to_string(), created_unix: created, size_bytes: 1, apps: apps.iter().map(|a| a.to_string()).collect(), status: status.into(), error: None, detail: None, step: None, skipped: 0, notes: vec![], scheduled: true, password: None };
        // Day 10: everything. From day 11 on vaultwarden is busy, left out (its manifest lists it,
        // its history does not); from day 12 on the content folder's drive is unplugged too.
        let files = [(10, &["nextcloud", "vaultwarden"][..], true, "ok"), (11, &["nextcloud"][..], true, "partial"), (12, &["nextcloud"][..], false, "partial"), (13, &["nextcloud"][..], false, "partial")];
        for (d, apps, content, status) in files {
            let path = dir.join(name(d));
            let listed = ["nextcloud", "vaultwarden"];
            write_sample(&path, pw_now, &ours(t - (20 - d) * day, &listed, content), b"x");
            record(&paths, entry(&path, t - (20 - d) * day, apps, status));
        }
        // Today: the drive is still unplugged.
        let written = dir.join(name(14));
        write_sample(&written, pw_now, &ours(t, &["nextcloud", "vaultwarden"], false), b"x");
        let deleted = prune(&paths, &dir, 2, &pw(pw_now), &written, &["nextcloud".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&paths.home);
        // keep 2: today's and day 13's; day 11 is the newest with the content folder and day 10
        // the newest with vaultwarden, so both stay too.
        assert_eq!(deleted, [name(12)]);
    }

    /// An app the user took out of backups (a selection of apps that leaves it out) keeps no old file
    /// beyond `keep`: only the apps backups hold count as left out.
    #[test]
    fn retention_keeps_nothing_for_an_app_taken_out_of_backups() {
        use crate::backup_format::tests::{manifest, pw, write_sample};
        let paths = crate::settings::tests::temp_paths("retention-taken-out");
        let dir = temp_dir("retention-taken-out");
        let (pw_now, t, day) = ("the backup password", now(), 86_400);
        let st = State { apps: ["nextcloud", "vaultwarden"].iter().map(|id| serde_json::from_value(serde_json::json!({"id": id, "name": id, "installed_unix": 1})).unwrap()).collect(), ..State::default() };
        st.save(&paths);
        settings::update(&paths, |s| s.backup.include.apps = vec!["nextcloud".into()]).unwrap();
        let app = |id: &str| AppManifest { id: id.into(), ..manifest(0).apps[0].clone() };
        let ours = |created: u64, apps: &[&str]| Manifest { install_id: Some(install_id(&paths)), apps: apps.iter().map(|a| app(a)).collect(), ..manifest(created) };
        let name = |d: u64| format!("konak-202611{d:02}-030000.konakbackup");
        let entry = |file: &Path, created: u64, apps: &[&str]| HistoryEntry { file: file.to_string_lossy().to_string(), created_unix: created, size_bytes: 1, apps: apps.iter().map(|a| a.to_string()).collect(), status: "ok".into(), error: None, detail: None, step: None, skipped: 0, notes: vec![], scheduled: true, password: None };
        // Day 10: both apps. Then vaultwarden was taken out of backups.
        for (d, apps) in [(10, &["nextcloud", "vaultwarden"][..]), (11, &["nextcloud"][..]), (12, &["nextcloud"][..]), (13, &["nextcloud"][..])] {
            let path = dir.join(name(d));
            write_sample(&path, pw_now, &ours(t - (20 - d) * day, apps), b"x");
            record(&paths, entry(&path, t - (20 - d) * day, apps));
        }
        let written = dir.join(name(14));
        write_sample(&written, pw_now, &ours(t, &["nextcloud"]), b"x");
        let mut deleted = prune(&paths, &dir, 2, &pw(pw_now), &written, &["nextcloud".to_string()]);
        deleted.sort();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(deleted, [name(10), name(11), name(12)]);
    }

    #[test]
    fn retention_with_keep_one_keeps_only_the_written_file() {
        use crate::backup_format::tests::{manifest, pw, write_sample};
        let paths = crate::settings::tests::temp_paths("retention-one");
        let dir = temp_dir("retention-one");
        let t = now();
        // A file of an earlier build (no install id) that this install's history lists: its own.
        let old = dir.join("konak-20261120-030000.konakbackup");
        write_sample(&old, "the backup password", &manifest(t - 100), b"x");
        record(&paths, HistoryEntry { file: old.to_string_lossy().to_string(), created_unix: t - 100, size_bytes: 1, apps: vec![], status: "ok".into(), error: None, detail: None, step: None, skipped: 0, notes: vec![], scheduled: false, password: None });
        let written = dir.join("konak-20261121-030000.konakbackup");
        write_sample(&written, "the backup password", &manifest(t), b"x");
        let deleted = prune(&paths, &dir, 1, &pw("the backup password"), &written, &[]);
        let written_left = written.is_file();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(deleted, ["konak-20261120-030000.konakbackup"]);
        assert!(written_left);
    }

    struct FakeHost {
        events: RefCell<Vec<Progress>>,
        busy: RefCell<Vec<String>>,
        released: RefCell<Vec<(String, Result<(), String>)>>,
    }

    impl Host for FakeHost {
        fn progress(&self, p: &Progress) {
            self.events.borrow_mut().push(p.clone());
        }
        fn try_busy(&self, id: &str) -> bool {
            self.busy.borrow_mut().push(id.into());
            true
        }
        fn release(&self, id: &str, r: &Result<(), String>) {
            self.released.borrow_mut().push((id.into(), r.clone()));
        }
    }

    #[test]
    fn a_failed_scheduled_run_needs_no_notice_after_a_newer_good_run_or_with_the_schedule_off() {
        let paths = crate::settings::tests::temp_paths("last-scheduled");
        let e = |status: &str, scheduled: bool| HistoryEntry { file: String::new(), created_unix: 1, size_bytes: 0, apps: vec![], status: status.into(), error: None, detail: None, step: None, skipped: 0, notes: vec![], scheduled, password: None };
        record(&paths, e("failed", true));
        let failed = last_scheduled(&paths).map(|r| r.status);
        record(&paths, e("cancelled", false));
        let after_cancel = last_scheduled(&paths).map(|r| r.status);
        record(&paths, e("ok", false));
        let after_manual = last_scheduled(&paths);
        record(&paths, e("failed", true));
        let mut s = settings::load(&paths);
        s.backup.schedule.kind = "off".into();
        settings::save(&paths, &s).unwrap();
        let schedule_off = last_scheduled(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(failed.as_deref(), Some("failed"));
        assert_eq!(after_cancel.as_deref(), Some("failed"), "a run without a file does not clear it");
        assert_eq!(after_manual, None, "a newer manual backup wrote a file");
        assert_eq!(schedule_off, None);
    }

    #[test]
    fn a_run_without_a_location_fails_cleanly_and_is_recorded() {
        let paths = crate::settings::tests::temp_paths("run-noloc");
        let st = State { done: true, ..State::default() };
        st.save(&paths);
        let host = FakeHost { events: RefCell::new(vec![]), busy: RefCell::new(vec![]), released: RefCell::new(vec![]) };
        let guard = test_guard();
        assert_eq!(Guard::acquire("backup").err().as_deref(), Some("backup_running"));
        let r = run(&paths, &host, &FakeApps::new(true), &guard, 10, true, None);
        drop(guard);
        let listed = list(&paths);
        let history = load_history(&paths);
        let last = last_scheduled(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        let last = last.unwrap();
        assert_eq!((last.status.as_str(), last.error.as_deref()), ("failed", Some("backup_no_location")), "the scheduled run's result for the panel's notice");
        assert_eq!(r.unwrap_err(), fail("prepare", "backup_no_location"));
        let last = host.events.borrow().last().cloned().unwrap();
        assert_eq!((last.state, last.step, last.error.as_deref(), last.detail.as_deref()), ("failed", "prepare", Some("backup_no_location"), None));
        assert_eq!((history[0].status.as_str(), history[0].error.as_deref()), ("failed", Some("backup_no_location")));
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].status, "failed");
        assert!(host.busy.borrow().is_empty());
    }

    /// A real backup in a throwaway distro. Env: `KONAK_TEST_DISTRO=konak-<name>`, `KONAK_TEST_HOME`,
    /// `KONAK_TEST_OUT` (backup folder), `KONAK_TEST_PHOTOS`. Provisions the distro with the setup's
    /// distro/systemd/engine steps when it is missing, installs Vaultwarden and Nextcloud (already
    /// listed in state.json, so no LAN name check runs), backs up, verifies and lists the archive.
    #[test]
    #[ignore]
    fn live_backup() {
        let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
        let distro = env("KONAK_TEST_DISTRO");
        assert!(distro.starts_with("konak-") && distro != "konak", "only a throwaway Konak distro");
        let home = PathBuf::from(env("KONAK_TEST_HOME"));
        let out = PathBuf::from(env("KONAK_TEST_OUT"));
        let photos = PathBuf::from(env("KONAK_TEST_PHOTOS"));
        let res = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources");
        let paths = Paths { home: home.clone(), distro: distro.clone(), bin: res.join("bin"), media: photos.with_file_name("media"), photos: photos.clone(), data: photos.with_file_name("data") };
        std::fs::create_dir_all(&out).unwrap();
        std::fs::create_dir_all(&photos).unwrap();
        std::fs::write(photos.join("p1.jpg"), vec![7u8; 300_000]).unwrap();
        let t = Instant::now();
        if !crate::installer::distro_exists(&distro).unwrap() {
            let sup = crate::services::Supervisor::new(paths.clone());
            let mut st = State::default();
            for step in ["distro", "systemd", "engine"] {
                crate::installer::run_step(step, &paths, &mut st, &crate::installer::Preflight::default(), false, &sup).unwrap();
                println!("{step} done at {:.0} s", t.elapsed().as_secs_f64());
            }
        }
        let mut st = State::try_load(&paths).unwrap();
        st.done = true;
        for id in ["vaultwarden", "nextcloud"] {
            if !st.apps.iter().any(|a| a.id == id) {
                st.apps.push(InstalledApp { id: id.into(), name: id.into(), installed_unix: now(), claimed: false, stopped: false, last_update: None, skipped_revision: None });
            }
        }
        st.save(&paths);
        for id in ["vaultwarden", "nextcloud"] {
            crate::apps::install(&paths, id, &crate::apps::InstallChoices::default()).unwrap();
            println!("{id} installed at {:.0} s", t.elapsed().as_secs_f64());
        }
        let mut s = settings::load(&paths);
        s.backup.location = Some(out.to_string_lossy().to_string());
        s.backup.schedule.kind = "off".into();
        settings::save(&paths, &s).unwrap();
        if !settings::password_set(&paths) {
            settings::set_password(&paths, None, "live test password 1").unwrap();
        }
        struct Print;
        impl Host for Print {
            fn progress(&self, p: &Progress) {
                println!("progress {} {} {:?} {:?}/{:?} {:?}", p.state, p.step, p.app, p.done_bytes, p.total_bytes, p.error);
            }
            fn try_busy(&self, _: &str) -> bool {
                true
            }
            fn release(&self, id: &str, r: &Result<(), String>) {
                println!("release {id}: {r:?}");
            }
        }
        let apps = DistroApps(&paths);
        let before: Vec<bool> = ["vaultwarden", "nextcloud"].iter().map(|id| apps.running(id).unwrap()).collect();
        let t1 = Instant::now();
        let guard = Guard::acquire("backup").unwrap();
        let file = run(&paths, &Print, &apps, &guard, fmt::SCRYPT_LOG_N, false, None).unwrap();
        println!("backup took {:.1} s, {} bytes: {}", t1.elapsed().as_secs_f64(), std::fs::metadata(&file).unwrap().len(), file.display());
        let after: Vec<bool> = ["vaultwarden", "nextcloud"].iter().map(|id| apps.running(id).unwrap()).collect();
        assert_eq!(before, after, "apps back in their previous state");
        // The folder chunks concatenate to a tar of the app folder, .env included.
        let pw = SecretString::from("live test password 1".to_string());
        let b = fmt::open(&file, &pw).unwrap();
        println!("manifest: {}", serde_json::to_string(&b.manifest).unwrap());
        let mut streams: std::collections::BTreeMap<String, Vec<u8>> = Default::default();
        let sums = b
            .for_each_entry(|e, p, r| {
                if let fmt::Entry::AppFolder { .. } | fmt::Entry::AppVolume { .. } = e {
                    let key = p.rsplit_once('/').unwrap().0.to_string();
                    r.read_to_end(streams.entry(key).or_default()).map_err(|e| e.to_string())?;
                }
                Ok(())
            })
            .unwrap();
        println!("{} entries, skipped {:?}", sums.entries.len(), sums.skipped);
        for (k, v) in &streams {
            let mut a = tar::Archive::new(v.as_slice());
            let names: Vec<String> = a.entries().unwrap().map(|e| e.unwrap().path().unwrap().to_string_lossy().to_string()).collect();
            println!("{k}: {} bytes, {} members, e.g. {:?}", v.len(), names.len(), &names[..names.len().min(3)]);
            if k.ends_with("/folder") {
                assert!(names.iter().any(|n| n.ends_with("/.env")), "{k}");
            }
        }
        assert!(streams.contains_key("apps/nextcloud/volumes/db") && streams.contains_key("apps/nextcloud/volumes/nextcloud"));
        println!("list: {:?}", list(&paths));
    }

    /// The whole run without a distro: no apps, the Konak files and a Photos folder, into a real
    /// folder; then verified, listed and pruned.
    #[test]
    fn a_run_with_photos_only_writes_one_verified_file() {
        let paths = crate::settings::tests::temp_paths("run-photos");
        let out = temp_dir("run-photos-out");
        std::fs::create_dir_all(paths.photos.join("2026")).unwrap();
        std::fs::write(paths.photos.join("2026").join("a.jpg"), b"jpeg data").unwrap();
        std::fs::write(paths.photos.join("b.png"), b"png").unwrap();
        let st = State { done: true, ..State::default() };
        st.save(&paths);
        let mut s = settings::Settings::default();
        s.backup.location = Some(out.to_string_lossy().to_string());
        s.backup.schedule.kind = "off".into();
        s.backup.include.libraries = vec!["photos".into()];
        settings::save(&paths, &s).unwrap();
        settings::set_password(&paths, None, "a long enough secret").unwrap();
        // A partial left by an earlier run is cleared.
        std::fs::write(out.join("konak-20200101-000000.konakbackup.partial"), b"").unwrap();
        let host = FakeHost { events: RefCell::new(vec![]), busy: RefCell::new(vec![]), released: RefCell::new(vec![]) };
        let guard = test_guard();
        let r = run(&paths, &host, &FakeApps::new(true), &guard, 10, false, None);
        drop(guard);
        let file = r.unwrap();
        let (m, sums) = fmt::verify(&file, &SecretString::from("a long enough secret".to_string())).unwrap();
        let listed = list(&paths);
        let inspected = inspect(&paths, &file.to_string_lossy(), &SecretString::from(String::new())).unwrap();
        let wrong = inspect(&paths, &file.to_string_lossy(), &SecretString::from("wrong password!".to_string()));
        let names: Vec<String> = std::fs::read_dir(&out).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
        // Files this PC has no record of: one the stored password opens (copied from another
        // install), one it does not.
        let mut other = m.clone();
        other.created_unix = 5;
        other.apps = vec![AppManifest { id: "nextcloud".into(), name: "git".into(), claimed: true, stopped: false, size_bytes: 1, volumes: vec![], images: vec![], record: None, older_than_installed: false }];
        for (name, password) in [("konak-20250101-000000.konakbackup", "a long enough secret"), ("konak-20240101-000000.konakbackup", "another password!")] {
            let w = std::io::BufWriter::new(std::fs::File::create(out.join(name)).unwrap());
            let (mut f, _) = Writer::new(w, &SecretString::from(password.to_string()), &other, 10).unwrap().finish(5).unwrap();
            f.flush().unwrap();
        }
        let unknown = list(&paths);
        let _ = std::fs::remove_dir_all(&out);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(names.len(), 1, "{names:?}");
        assert!(is_backup_name(&names[0]));
        assert_eq!(m.libraries, BTreeMap::from([("photos".to_string(), 12)]));
        assert!(m.apps.is_empty() && m.content.is_empty());
        let paths_in: Vec<&str> = sums.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths_in, ["manifest.json", "konak/state.json", "konak/settings.json", "photos/b.png", "photos/2026/a.jpg"]);
        // The file is proven this PC's; inspect shows everything else of the manifest, not the proof.
        assert!(m.own_proof.is_some());
        assert_eq!(inspected.manifest, Manifest { own_proof: None, ..m.clone() });
        assert_eq!((inspected.ca_fingerprint, inspected.ca_valid), (None, false));
        assert_eq!(wrong.unwrap_err(), "backup_wrong_password");
        assert_eq!(listed.len(), 1);
        assert_eq!((listed[0].status, listed[0].error.as_deref()), ("ok", None));
        let row = |name: &str| unknown.iter().find(|e| e.file.ends_with(name)).cloned().unwrap();
        let (copied, foreign) = (row("konak-20250101-000000.konakbackup"), row("konak-20240101-000000.konakbackup"));
        assert_eq!((copied.status, copied.created_unix, copied.apps.as_slice()), ("unverified", 5, &["nextcloud".to_string()][..]), "the manifest's time and apps");
        assert_eq!(foreign.status, "other_password", "the stored password does not open it");
        assert!(foreign.created_unix > 1_000_000_000 && foreign.apps.is_empty(), "the file's write time: {foreign:?}");
        let steps: Vec<&str> = host.events.borrow().iter().map(|e| e.step).collect();
        assert!(steps.starts_with(&["prepare", "konak", "photos"]) && steps.ends_with(&["verify", "finish", "done"]), "{steps:?}");
    }

    /// Every file `keep` can hold stays in the history, so listing never opens (scrypt) a file this
    /// PC wrote (L12).
    #[test]
    fn the_history_holds_every_file_keep_can_hold() {
        assert!(HISTORY_MAX >= settings::MAX_KEEP as usize + 10, "{HISTORY_MAX}");
    }

    /// A file is opened (scrypt) once per size and write time, not on every list and prune (L12, 11-27 #4).
    #[test]
    fn a_backup_file_is_opened_once_until_it_changes() {
        let dir = temp_dir("open-cache");
        let file = dir.join("konak-20250101-000000.konakbackup");
        let write = |path: &Path, created: u64| {
            crate::backup_format::tests::write_sample(path, PW, &crate::backup_format::tests::manifest(created), b"x");
        };
        write(&file, 7);
        let pw = SecretString::from(PW.to_string());
        let first = open_cached(&file, &pw).map(|m| m.created_unix);
        let opens = OPENS.load(Ordering::SeqCst);
        let again = open_cached(&file, &pw).map(|m| m.created_unix);
        let after_again = OPENS.load(Ordering::SeqCst);
        std::thread::sleep(std::time::Duration::from_millis(20));
        write(&file, 8);
        let changed = open_cached(&file, &pw).map(|m| m.created_unix);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!((first, again, changed), (Ok(7), Ok(7), Ok(8)));
        assert_eq!(after_again, opens, "the second list did not open the file again");
    }

    /// A file this PC wrote before the password was changed: listed as made with another password
    /// (L9), and never deleted by retention (the settings promise that).
    #[test]
    fn a_backup_made_before_a_password_change_is_flagged() {
        let paths = crate::settings::tests::temp_paths("old-password");
        let out = temp_dir("old-password-out");
        let mut s = settings::Settings::default();
        s.backup.location = Some(out.to_string_lossy().to_string());
        settings::save(&paths, &s).unwrap();
        settings::set_password(&paths, None, PW).unwrap();
        let file = out.join("konak-20250101-000000.konakbackup");
        std::fs::write(&file, fmt::MAGIC).unwrap();
        record(&paths, HistoryEntry { file: file.to_string_lossy().to_string(), created_unix: 5, size_bytes: 1, apps: vec![], status: "ok".into(), error: None, detail: None, step: None, skipped: 0, notes: vec![], scheduled: false, password: password_stamp(&paths) });
        let before = list(&paths);
        std::thread::sleep(std::time::Duration::from_millis(20));
        settings::set_password(&paths, Some(PW), "another long secret").unwrap();
        let after = list(&paths);
        let _ = std::fs::remove_dir_all(&out);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(before[0].status, "ok");
        assert_eq!(after[0].status, "other_password");
    }

    const PW: &str = "a long enough secret";

    fn fake_host() -> FakeHost {
        FakeHost { events: RefCell::new(vec![]), busy: RefCell::new(vec![]), released: RefCell::new(vec![]) }
    }

    fn size(id: &str, volumes: &[&str]) -> AppSize {
        AppSize { id: id.into(), folder: 3, volumes: volumes.iter().map(|v| VolumeSize { podman_name: format!("{id}_{v}"), name: v.to_string(), bytes: 3 }).collect() }
    }

    /// A set-up Konak with these apps installed (running unless listed as stopped), a backup folder,
    /// a password and one photo. Returns the paths and the backup folder.
    fn konak_with_apps(tag: &str, ids: &[&str]) -> (Paths, PathBuf) {
        let paths = crate::settings::tests::temp_paths(tag);
        let out = temp_dir(&format!("{tag}-out"));
        std::fs::create_dir_all(&paths.photos).unwrap();
        std::fs::write(paths.photos.join("p.jpg"), b"jpeg").unwrap();
        let st = State { done: true, apps: ids.iter().map(|id| InstalledApp { id: id.to_string(), name: id.to_string(), installed_unix: 1, claimed: true, stopped: false, last_update: None, skipped_revision: None }).collect(), ..State::default() };
        st.save(&paths);
        let mut s = settings::Settings::default();
        s.backup.location = Some(out.to_string_lossy().to_string());
        s.backup.schedule.kind = "off".into();
        // These runs cover the Photos folder; it is no longer in by default.
        s.backup.include.libraries = vec!["photos".into()];
        settings::save(&paths, &s).unwrap();
        settings::set_password(&paths, None, PW).unwrap();
        (paths, out)
    }

    fn cleanup(paths: &Paths, out: &Path) {
        let _ = std::fs::remove_dir_all(out);
        let _ = std::fs::remove_dir_all(&paths.home);
    }

    fn files_in(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect()
    }

    /// The marker that has the next start start an app again is written only for an app the run
    /// stops: one that was not running (it crashed, or never came up) is not started by a Konak that
    /// ends while it is read.
    #[test]
    fn an_app_that_was_not_running_gets_no_restart_marker() {
        let (paths, out) = konak_with_apps("run-not-running", &["nextcloud"]);
        let seen: Seen = Default::default();
        let mut apps = FakeApps::new(false);
        // With a named volume it is read inside the stop window, where the marker would be.
        apps.sizes = vec![size("nextcloud", &["db"])];
        let (log, p2) = (seen.clone(), paths.clone());
        apps.on_read = Some(Box::new(move |what| log.borrow_mut().push((what.to_string(), inflight_app(&p2)))));
        let guard = test_guard();
        let r = run(&paths, &fake_host(), &apps, &guard, 10, false, None);
        drop(guard);
        cleanup(&paths, &out);
        assert!(r.is_ok(), "{r:?}");
        let seen = seen.borrow().clone();
        assert!(!seen.is_empty() && seen.iter().all(|(_, marker)| marker.is_none()), "{seen:?}");
    }

    #[test]
    fn a_run_archives_each_app_at_rest_then_photos() {
        let (paths, out) = konak_with_apps("run-apps", &["nextcloud", "jellyfin"]);
        let seen: Seen = Default::default();
        let mut apps = FakeApps::new(true);
        apps.sizes = vec![size("nextcloud", &["db"]), size("jellyfin", &[])];
        let (log, p2) = (seen.clone(), paths.clone());
        apps.on_read = Some(Box::new(move |what| log.borrow_mut().push((what.to_string(), inflight_app(&p2)))));
        let host = fake_host();
        let guard = test_guard();
        let r = run(&paths, &host, &apps, &guard, 10, false, None);
        drop(guard);
        let file = r.unwrap();
        let mut settings_entry = String::new();
        let b = fmt::open(&file, &SecretString::from(PW.to_string())).unwrap();
        let manifest = b.manifest.clone();
        let sums = b
            .for_each_entry(|_, p, r| {
                if p == "konak/settings.json" {
                    r.read_to_string(&mut settings_entry).map_err(|e| e.to_string())?;
                }
                Ok(())
            })
            .unwrap();
        let history = load_history(&paths);
        let (left_inflight, id) = (inflight_app(&paths), install_id(&paths));
        cleanup(&paths, &out);
        let order: Vec<&str> = sums.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(order, ["manifest.json", "konak/state.json", "konak/settings.json", "apps/nextcloud/folder/000000", "apps/nextcloud/volumes/db/000000", "apps/jellyfin/folder/000000", "photos/p.jpg"], "apps first, Photos after them");
        assert_eq!(
            *apps.calls.borrow(),
            [
                "running nextcloud", "stop nextcloud", "snapshot nextcloud", "read folder nextcloud@backup-1", "read volume nextcloud_db", "start nextcloud", "drop nextcloud@backup-1",
                "running jellyfin", "stop jellyfin", "snapshot jellyfin", "start jellyfin", "read folder jellyfin@backup-1", "drop jellyfin@backup-1"
            ],
            "each app stopped for its snapshot only, then read from the snapshot; one with named volumes is read while stopped"
        );
        // The app runs again while it is read: no inflight marker. One with named volumes is read
        // while stopped, under its marker (a Konak that ends then starts it again at the next start).
        for (what, marker) in seen.borrow().iter() {
            let want = what.contains("nextcloud").then(|| "nextcloud".to_string());
            assert_eq!(*marker, want, "{what}");
        }
        assert_eq!(left_inflight, None);
        assert!(settings_entry.contains("\"password_set\": false"), "{settings_entry}");
        assert_eq!(manifest.install_id.as_deref(), Some(id.as_str()));
        assert_eq!(*host.busy.borrow(), ["nextcloud", "jellyfin"]);
        assert_eq!((history[0].status.as_str(), history[0].skipped), ("ok", 0));
    }

    /// What `one_app_run` saw: the apps (their calls), the file's entries, the history, the releases.
    type OneRun = (FakeApps, Vec<String>, Vec<HistoryEntry>, Vec<(String, Result<(), String>)>);

    /// One app's backup run through `run`.
    fn one_app_run(tag: &str, apps: FakeApps) -> OneRun {
        let (paths, out) = konak_with_apps(tag, &["nextcloud"]);
        let apps = FakeApps { sizes: vec![size("nextcloud", &[])], ..apps };
        let host = fake_host();
        let guard = test_guard();
        let file = run(&paths, &host, &apps, &guard, 10, false, None).unwrap();
        drop(guard);
        let sums = fmt::open(&file, &SecretString::from(PW.to_string())).unwrap().for_each_entry(|_, _, _| Ok(())).unwrap();
        let history = load_history(&paths);
        cleanup(&paths, &out);
        let entries = sums.entries.into_iter().map(|e| e.path).collect();
        let released = host.released.borrow().clone();
        (apps, entries, history, released)
    }

    #[test]
    fn the_app_is_stopped_only_for_its_snapshot() {
        let (apps, entries, history, _) = one_app_run("snap-stop", FakeApps::new(true));
        assert_eq!(*apps.calls.borrow(), ["running nextcloud", "stop nextcloud", "snapshot nextcloud", "start nextcloud", "read folder nextcloud@backup-1", "drop nextcloud@backup-1"], "the read comes after the start");
        assert!(entries.contains(&"apps/nextcloud/folder/000000".to_string()));
        assert_eq!((history[0].status.as_str(), history[0].skipped), ("ok", 0));
    }

    #[test]
    fn a_user_stopped_app_is_snapshotted_without_a_start() {
        let (apps, entries, history, _) = one_app_run("snap-user-stopped", FakeApps::new(false));
        assert_eq!(*apps.calls.borrow(), ["running nextcloud", "snapshot nextcloud", "read folder nextcloud@backup-1", "drop nextcloud@backup-1"]);
        assert!(entries.contains(&"apps/nextcloud/folder/000000".to_string()));
        assert_eq!(history[0].status, "ok");
    }

    #[test]
    fn a_failed_restart_after_the_snapshot_is_reported_as_today() {
        let (apps, entries, history, released) = one_app_run("snap-no-start", FakeApps { fail_start: true, ..FakeApps::new(true) });
        assert_eq!(*apps.calls.borrow(), ["running nextcloud", "stop nextcloud", "snapshot nextcloud", "start nextcloud", "read folder nextcloud@backup-1", "drop nextcloud@backup-1"]);
        assert!(entries.contains(&"apps/nextcloud/folder/000000".to_string()), "the file holds the app: {entries:?}");
        assert_eq!(history[0].status, "partial");
        assert_eq!(history[0].apps, ["nextcloud"]);
        assert_eq!(history[0].notes, ["apps/nextcloud (backed up, but nextcloud did not start again: start failed)"]);
        assert!(matches!(&released[..], [(id, Err(e))] if id == "nextcloud" && e.contains("did not start again")), "{released:?}");
    }

    /// A snapshot that cannot be taken (the store not ready, a name that exists) starts the app
    /// again, reads and drops nothing, and leaves the app out of the file with a note.
    #[test]
    fn a_failed_snapshot_restarts_the_app_and_leaves_it_out() {
        let (apps, entries, history, released) = one_app_run("snap-fails", FakeApps { fail_snapshot: true, ..FakeApps::new(true) });
        assert_eq!(*apps.calls.borrow(), ["running nextcloud", "stop nextcloud", "snapshot nextcloud", "start nextcloud"], "no read, no drop");
        assert!(entries.iter().all(|e| !e.starts_with("apps/nextcloud/")), "{entries:?}");
        assert_eq!(history[0].status, "partial");
        assert_eq!(history[0].notes, ["apps/nextcloud (left out: storage_not_ready)"]);
        assert!(matches!(&released[..], [(id, Err(e))] if id == "nextcloud" && e == "storage_not_ready"), "{released:?}");
    }

    #[test]
    fn the_snapshot_goes_even_when_the_read_fails() {
        let (apps, entries, history, _) = one_app_run("snap-read-fails", FakeApps { fail_read: true, ..FakeApps::new(true) });
        assert_eq!(*apps.calls.borrow(), ["running nextcloud", "stop nextcloud", "snapshot nextcloud", "start nextcloud", "read folder nextcloud@backup-1", "drop nextcloud@backup-1"]);
        assert!(entries.iter().all(|e| !e.starts_with("apps/nextcloud/")), "{entries:?}");
        assert_eq!(history[0].status, "partial");
        assert_eq!(history[0].notes, ["apps/nextcloud (left out: archiving the folder of nextcloud failed: tar failed)"]);
    }

    /// The distro's list of entries that are not files or folders is read raw: its NUL separators
    /// survive (`distro_script` drops every NUL) and nothing on stderr becomes an entry.
    #[test]
    fn not_files_are_read_with_their_separators() {
        let paths = crate::settings::tests::temp_paths("not-files-raw");
        let fake = shell::fake::distro(|_, _| shell::Out { ok: true, code: Some(0), text: "vw-data/fifo\0vw-data/link\0".into() });
        let listed = DistroApps(&paths).not_files("vaultwarden", "backup-1");
        drop(fake);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(listed, Ok(vec!["vw-data/fifo".to_string(), "vw-data/link".to_string()]));
    }

    /// An entry of an app's state that is neither a file nor a folder (a link, a socket) is left
    /// out of the stream with a note naming it, and the run is partial: the app itself is backed up,
    /// and its backup stays restorable (a restore takes files and folders only).
    #[test]
    fn links_and_special_files_are_left_out_with_a_note() {
        let (paths, out) = konak_with_apps("run-not-files", &["nextcloud"]);
        let mut apps = FakeApps::new(true);
        apps.sizes = vec![size("nextcloud", &[])];
        apps.not_files = vec!["data/current".into(), "run/db.sock".into()];
        let host = fake_host();
        let guard = test_guard();
        let file = run(&paths, &host, &apps, &guard, 10, false, None).unwrap();
        drop(guard);
        let b = fmt::open(&file, &SecretString::from(PW.to_string())).unwrap();
        let sums = b.for_each_entry(|_, _, _| Ok(())).unwrap();
        let history = load_history(&paths);
        cleanup(&paths, &out);
        assert!(sums.entries.iter().any(|e| e.path == "apps/nextcloud/folder/000000"), "the app is in the file");
        assert_eq!(history[0].status, "partial");
        assert_eq!(history[0].skipped, 2);
        assert_eq!(history[0].notes, [format!("apps/nextcloud/data/current{NOT_FILE_NOTE}"), format!("apps/nextcloud/run/db.sock{NOT_FILE_NOTE}")]);
        // One rule (entry-rule.sh) for what the stream holds, what is named, and what a restore's
        // extract accepts.
        let rule = include_str!("../scripts/entry-rule.sh");
        assert!(FOLDER_SH.starts_with(rule) && FOLDER_SH.contains("app_entries \"$id@$snap\" | tar") && FOLDER_SH.contains("--no-recursion -T -"));
        assert!(NOT_FILES_SH.starts_with(rule) && NOT_FILES_SH.contains("not_app_entries \"$id@$snap\""));
        assert!(include_str!("../scripts/app-restore.sh").contains(r#"bad=$(not_app_entries "$staging/$id" | tr '\0' '\n')"#));
    }

    /// An app's state is read whole from its snapshot (`FOLDER_SH`), its members named `<id>/...`;
    /// the live subvolume, its cache folder (`/var/lib/konak/cache/<id>`) and other apps' folders are
    /// never in the stream. Only a backup snapshot's name is taken.
    #[test]
    fn cache_never_in_backup() {
        use crate::restore::script_tests::{git_bash, run, slash, temp};
        let Some(bash) = git_bash() else { return };
        let base = temp("folder-tar");
        let root = base.join("root");
        for (rel, body) in [
            ("apps/nextcloud@backup-1/state/db.sqlite", "db"),
            ("apps/nextcloud@backup-1/.env", "X=1"),
            ("apps/nextcloud/live-only", "written after the snapshot"),
            ("cache/nextcloud/thumbs/a-thumbnail.jpg", "thumb"),
            ("apps/vaultwarden/state/repo", "r"),
        ] {
            let f = root.join(rel);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, body).unwrap();
        }
        let env = [("KONAK_ROOT", slash(&root))];
        let (code, out) = run(&bash, &base, FOLDER_SH, &["nextcloud", "backup-1"], &env, b"");
        let (listed, names) = run(&bash, &base, NOT_FILES_SH, &["nextcloud", "backup-1"], &env, b"");
        let bad: Vec<i32> = [["nextcloud", "update-1"], ["nextcloud", "backup-1/.."], ["nextcloud", "backup-2"]].iter().map(|args| run(&bash, &base, FOLDER_SH, args, &env, b"").0).collect();
        assert_eq!(split_not_files(b"data/current\0odd\nname\0"), ["data/current", "odd\nname"]);
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!((code, listed), (0, 0), "{out}{names}");
        assert_eq!(names, "", "files and folders only");
        assert!(out.contains("nextcloud/state/db.sqlite") && out.contains("nextcloud/.env"), "the state is in: {out}");
        // (GNU tar's pax header records keep the snapshot's folder in their own names; a reader
        // never makes them members.)
        let members: Vec<String> = tar::Archive::new(out.as_bytes()).entries().unwrap().map(|e| String::from_utf8_lossy(&e.unwrap().path_bytes()).into_owned()).collect();
        assert_eq!(members.iter().filter(|m| !m.starts_with("nextcloud/")).count(), 0, "named by the app: {members:?}");
        assert!(!out.contains("live-only"), "read from the snapshot: {out}");
        assert!(!out.contains("thumbnail") && !out.contains("cache") && !out.contains("vaultwarden"), "nothing else: {out}");
        assert_eq!(bad, [2, 2, 3], "an update snapshot or a bad name is refused, a missing snapshot named");
    }

    /// "Back up now" while Konak's upkeep holds the guard says so, not that a backup runs: its
    /// first check (`precheck`, which `start_backup` runs before taking the guard) names it.
    #[test]
    fn a_busy_guard_names_housekeeping_apart() {
        let paths = crate::settings::tests::temp_paths("busy-upkeep");
        let take = |op: &str| loop {
            if let Ok(g) = Guard::acquire(op) {
                break g;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let g = take(RECOVER_OP);
        // Audit T-F4: what the panel's busy list asks (`busy_apps`).
        let (upkeep, recovers) = (precheck(&paths), recovering());
        drop(g);
        let g = take("restore");
        let restore_recovers = recovering();
        drop(g);
        let g = take("update");
        let other = precheck(&paths);
        drop(g);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!((upkeep.unwrap_err().as_str(), other.unwrap_err().as_str()), ("backup_housekeeping", "update_running"));
        assert!(recovers && !restore_recovers, "only the upkeep reads as recovering");
    }

    /// An app from an older install record with named volumes (a database volume) has them
    /// exported while it is stopped, as before snapshots: a live export could copy a database
    /// mid-write. An app without volumes runs again as soon as its snapshot is taken.
    #[test]
    fn named_volumes_are_exported_while_the_app_is_stopped() {
        let (paths, out) = konak_with_apps("run-volumes-stopped", &["nextcloud", "vaultwarden"]);
        let mut apps = FakeApps::new(true);
        apps.sizes = vec![size("nextcloud", &["db"]), size("vaultwarden", &[])];
        let host = fake_host();
        let guard = test_guard();
        run(&paths, &host, &apps, &guard, 10, false, None).unwrap();
        drop(guard);
        cleanup(&paths, &out);
        let calls = apps.calls.borrow().clone();
        let at = |c: &str| calls.iter().position(|x| x == c).unwrap_or_else(|| panic!("{c} in {calls:?}"));
        assert!(at("read volume nextcloud_db") < at("start nextcloud"), "{calls:?}");
        assert!(at("start vaultwarden") < at("read folder vaultwarden@backup-1"), "{calls:?}");
    }

    /// A backup snapshot whose drop fails (busy for a moment) is tried again at the end of the run,
    /// instead of keeping the app's old blocks until Konak's next start.
    #[test]
    fn a_snapshot_whose_drop_failed_is_dropped_at_the_end_of_the_run() {
        let (paths, out) = konak_with_apps("run-drop-retry", &["nextcloud"]);
        let mut apps = FakeApps::new(true);
        apps.sizes = vec![size("nextcloud", &[])];
        apps.drop_fails.set(1);
        let host = fake_host();
        let guard = test_guard();
        run(&paths, &host, &apps, &guard, 10, false, None).unwrap();
        drop(guard);
        let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
        cleanup(&paths, &out);
        let drops = apps.calls.borrow().iter().filter(|c| c.starts_with("drop ")).count();
        assert_eq!(drops, 2, "{:?}", apps.calls.borrow());
        assert!(log.contains("snapshot backup-1 of nextcloud deleted on the second try"), "{log}");
    }

    /// A subvolume a container made inside the app's folder is an empty folder in the snapshot, so
    /// its files cannot be in the backup: `NOT_FILES_SH` names each (marked, deepest first, only
    /// those inside this app's subvolume), and the backup notes it as left out.
    #[test]
    fn nested_subvolumes_are_noted_as_left_out() {
        if let Some(bash) = crate::restore::script_tests::git_bash() {
            use crate::restore::script_tests::{run, slash, temp};
            let base = temp("nested-noted");
            let root = base.join("root");
            std::fs::create_dir_all(root.join("apps").join("nextcloud@backup-1").join("data").join("sub")).unwrap();
            for rel in ["nextcloud/data/sub/deep", "vaultwarden/x"] {
                std::fs::create_dir_all(root.join("apps").join(rel)).unwrap();
            }
            let apps = slash(&root.join("apps"));
            // The app's subvolume holds data/sub, which holds data/sub/deep (subvol.sh's walk:
            // inode 256 folders); a path outside the app that the walk named is never taken.
            let fake = format!(
                "btrfs() {{ case \"$1 $2 ${{@: -1}}\" in\n  'subvolume show {apps}/nextcloud'|'subvolume show {apps}/nextcloud/data/sub'|'subvolume show {apps}/nextcloud/data/sub/deep'|'subvolume show {apps}/vaultwarden/x') return 0 ;;\n  *) return 1 ;;\n  esac; }}\nfind() {{ case \" $* \" in *' -inum 256 '*) ;; *) command find \"$@\"; return ;; esac\n  case \"$1\" in\n  {apps}/nextcloud) printf '%s\\0' {apps}/nextcloud/data/sub {apps}/vaultwarden/x ;;\n  {apps}/nextcloud/data/sub) printf '%s\\0' {apps}/nextcloud/data/sub/deep ;;\n  esac; }}\n"
            );
            std::fs::write(base.join("fake.sh"), fake).unwrap();
            let env = [("KONAK_ROOT", slash(&root)), ("BASH_ENV", slash(&base.join("fake.sh")))];
            let (code, out) = run(&bash, &base, NOT_FILES_SH, &["nextcloud", "backup-1"], &env, b"");
            let _ = std::fs::remove_dir_all(&base);
            assert_eq!(code, 0, "{out}");
            assert_eq!(split_not_files(out.as_bytes()), [format!("{NESTED_MARK}data/sub/deep"), format!("{NESTED_MARK}data/sub")]);
        }
        let (paths, out) = konak_with_apps("run-nested", &["nextcloud"]);
        let mut apps = FakeApps::new(true);
        apps.sizes = vec![size("nextcloud", &[])];
        apps.not_files = vec![format!("{NESTED_MARK}data/sub"), "run/db.sock".into()];
        let host = fake_host();
        let guard = test_guard();
        run(&paths, &host, &apps, &guard, 10, false, None).unwrap();
        drop(guard);
        let history = load_history(&paths);
        cleanup(&paths, &out);
        assert_eq!(history[0].status, "partial");
        assert_eq!(history[0].notes, [format!("apps/nextcloud/data/sub{NESTED_NOTE}"), format!("apps/nextcloud/run/db.sock{NOT_FILE_NOTE}")]);
    }

    /// Content (per app) and libraries are in a backup only when ticked; they come after every app's
    /// state, each library once, each app's content from this PC's folders of it; the manifest lists them.
    #[test]
    fn user_files_are_in_only_when_chosen() {
        let (paths, out) = konak_with_apps("run-files", &["nextcloud", "vaultwarden"]);
        let mut folders = vec![];
        for id in ["nextcloud", "vaultwarden"] {
            let dir = paths.home.join(format!("{id}-files"));
            std::fs::create_dir_all(dir.join("sub")).unwrap();
            std::fs::write(dir.join("sub").join("doc.txt"), b"document").unwrap();
            let mut rec = crate::records::from_catalog(crate::catalog::get(id).unwrap());
            rec.definition.definition_mut().storage.insert("FILES".into(), crate::catalog::Storage::Content { owner: 33, mode: "0770".into() });
            rec.storage_paths.insert("FILES".into(), dir.to_string_lossy().into_owned());
            crate::records::save(&paths, &rec).unwrap();
            folders.push(dir);
        }
        std::fs::create_dir_all(&paths.media).unwrap();
        std::fs::write(paths.media.join("film.mkv"), b"film").unwrap();
        let mut s = settings::load(&paths);
        s.backup.include.content = vec!["nextcloud".into()];
        settings::save(&paths, &s).unwrap();
        let mut apps = FakeApps::new(true);
        apps.sizes = vec![size("nextcloud", &[]), size("vaultwarden", &[])];
        let host = fake_host();
        let guard = test_guard();
        let r = run(&paths, &host, &apps, &guard, 10, false, None);
        drop(guard);
        let file = r.unwrap();
        let (m, sums) = fmt::verify(&file, &SecretString::from(PW.to_string())).unwrap();
        let steps: Vec<(&str, Option<String>)> = host.events.borrow().iter().map(|e| (e.step, e.app.clone())).collect();
        cleanup(&paths, &out);
        let order: Vec<&str> = sums.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(order, ["manifest.json", "konak/state.json", "konak/settings.json", "apps/nextcloud/folder/000000", "apps/vaultwarden/folder/000000", "content/nextcloud/FILES/sub/doc.txt", "photos/p.jpg"]);
        assert_eq!(m.content, BTreeMap::from([("nextcloud".to_string(), 8)]));
        assert_eq!(m.libraries, BTreeMap::from([("photos".to_string(), 4)]), "Media is not ticked");
        assert!(steps.contains(&("content", Some("nextcloud".to_string()))), "{steps:?}");
    }

    /// A ticked content or library folder that is missing (renamed, its disk gone) is named in the
    /// notes and the run is partial, so retention never quietly drops the backups that hold its files.
    #[test]
    fn a_missing_ticked_folder_makes_the_run_partial() {
        let (paths, out) = konak_with_apps("run-missing-folder", &["nextcloud"]);
        let mut rec = crate::records::from_catalog(crate::catalog::get("nextcloud").unwrap());
        rec.storage_paths.insert("NC_FILES".into(), paths.home.join("renamed-away").to_string_lossy().into_owned());
        crate::records::save(&paths, &rec).unwrap();
        let mut s = settings::load(&paths);
        s.backup.include.content = vec!["nextcloud".into()];
        s.backup.include.libraries = vec!["photos".into(), "media".into()];
        settings::save(&paths, &s).unwrap();
        let mut apps = FakeApps::new(true);
        apps.sizes = vec![size("nextcloud", &[])];
        let host = fake_host();
        let guard = test_guard();
        let file = run(&paths, &host, &apps, &guard, 10, false, None).unwrap();
        drop(guard);
        let (m, _) = fmt::verify(&file, &SecretString::from(PW.to_string())).unwrap();
        let history = load_history(&paths);
        cleanup(&paths, &out);
        assert_eq!(history[0].status, "partial");
        assert_eq!(history[0].notes, ["content/nextcloud/NC_FILES (folder missing: left out)"], "no installed app uses Media: not noted");
        assert!(m.content.is_empty(), "{:?}", m.content);
        assert_eq!(m.libraries, BTreeMap::from([("photos".to_string(), 4)]));
    }

    /// A ticked library that an installed app uses and that is missing is noted.
    #[test]
    fn a_missing_library_an_app_uses_is_noted() {
        let (paths, out) = konak_with_apps("run-missing-media", &["jellyfin"]);
        let mut s = settings::load(&paths);
        s.backup.include.libraries = vec!["media".into()];
        settings::save(&paths, &s).unwrap();
        let mut apps = FakeApps::new(true);
        apps.sizes = vec![size("jellyfin", &[])];
        let host = fake_host();
        let guard = test_guard();
        run(&paths, &host, &apps, &guard, 10, false, None).unwrap();
        drop(guard);
        let history = load_history(&paths);
        cleanup(&paths, &out);
        assert_eq!(history[0].status, "partial");
        assert_eq!(history[0].notes, ["media (folder missing: left out)"]);
    }

    #[test]
    fn an_app_that_cannot_be_stopped_is_left_out_and_the_run_goes_on() {
        let (paths, out) = konak_with_apps("run-partial", &["nextcloud", "jellyfin"]);
        // Its content was chosen: it is left out with the app.
        let files = paths.home.join("nextcloud-files");
        std::fs::create_dir_all(&files).unwrap();
        std::fs::write(files.join("doc.txt"), b"doc").unwrap();
        let mut rec = crate::records::from_catalog(crate::catalog::get("nextcloud").unwrap());
        rec.definition.definition_mut().storage.insert("FILES".into(), crate::catalog::Storage::Content { owner: 33, mode: "0770".into() });
        rec.storage_paths.insert("FILES".into(), files.to_string_lossy().into_owned());
        crate::records::save(&paths, &rec).unwrap();
        let mut s = settings::load(&paths);
        s.backup.include.content = vec!["nextcloud".into()];
        settings::save(&paths, &s).unwrap();
        let mut apps = FakeApps::new(true);
        apps.sizes = vec![size("nextcloud", &["db"]), size("jellyfin", &[])];
        apps.fail_stop_of = Some("nextcloud");
        apps.stop_detail = ": .env line 3: s3cret-of-the-app";
        let host = fake_host();
        let guard = test_guard();
        let r = run(&paths, &host, &apps, &guard, 10, false, None);
        drop(guard);
        let file = r.unwrap();
        let (_, sums) = fmt::verify(&file, &SecretString::from(PW.to_string())).unwrap();
        let listed = list(&paths);
        let history = load_history(&paths);
        let inspected = inspect(&paths, &file.to_string_lossy(), &SecretString::from(PW.to_string())).unwrap().manifest;
        let offered: Vec<String> = inspected.apps.iter().map(|a| a.id.clone()).collect();
        let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
        cleanup(&paths, &out);
        assert!(!log.contains(FAKE_SECRET) && log.contains("nextcloud left out: stop failed: .env line 3: [redacted]"), "{log}");
        assert_eq!(history[0].apps, ["jellyfin"], "the history lists only the apps in the file");
        assert_eq!(listed[0].apps, ["jellyfin"]);
        assert_eq!(offered, ["jellyfin"], "a restore does not offer the left-out app");
        assert!(sums.entries.iter().all(|e| !e.path.starts_with("apps/nextcloud/") && !e.path.starts_with("content/nextcloud/")));
        assert!(inspected.content.is_empty(), "its files are not offered either: {:?}", inspected.content);
        assert!(sums.entries.iter().any(|e| e.path == "apps/jellyfin/folder/000000"));
        assert_eq!(sums.skipped, ["apps/nextcloud (left out: stop failed: .env line 3: [redacted])"]);
        assert_eq!((history[0].status.as_str(), history[0].skipped, history[0].notes.as_slice()), ("partial", 1, &["apps/nextcloud (left out: stop failed: .env line 3: [redacted])".to_string()][..]));
        assert_eq!((listed[0].status, listed[0].skipped), ("partial", 1));
        let done = host.events.borrow().last().cloned().unwrap();
        assert_eq!((done.state, done.skipped), ("done", Some(1)));
        // Its stop was undone.
        assert!(apps.calls.borrow().starts_with(&["running nextcloud".to_string(), "stop nextcloud".to_string(), "start nextcloud".to_string()]));
    }

    /// A password change during a run does not mark the run's file as made with the new password:
    /// the stamp is the one of the password the run read at its start.
    #[test]
    fn a_password_change_during_a_run_keeps_the_runs_stamp() {
        let (paths, out) = konak_with_apps("run-stamp", &["nextcloud"]);
        let before = password_stamp(&paths);
        let mut apps = FakeApps::new(true);
        apps.sizes = vec![size("nextcloud", &[])];
        let p = paths.clone();
        apps.on_read = Some(Box::new(move |_| {
            std::thread::sleep(Duration::from_millis(20));
            settings::set_password(&p, Some(PW), "a new password for later runs").unwrap();
        }));
        let host = fake_host();
        let guard = test_guard();
        let r = run(&paths, &host, &apps, &guard, 10, false, None);
        drop(guard);
        let history = load_history(&paths);
        let listed = list(&paths);
        cleanup(&paths, &out);
        r.unwrap();
        assert!(before.is_some());
        assert_eq!(history[0].password, before);
        assert_eq!(listed[0].status, "other_password", "made with the password before the change");
    }

    /// An app whose install record cannot be read is still backed up, with a note: the file holds
    /// its data but not its settings, and a restore uses the catalog's entry.
    #[test]
    fn an_app_with_an_unreadable_record_is_backed_up_with_a_note() {
        let (paths, out) = konak_with_apps("run-no-record", &["nextcloud", "jellyfin"]);
        let rec = crate::records::path(&paths, "nextcloud").unwrap();
        std::fs::create_dir_all(rec.parent().unwrap()).unwrap();
        std::fs::write(&rec, b"{ not json").unwrap();
        let mut apps = FakeApps::new(true);
        apps.sizes = vec![size("nextcloud", &[]), size("jellyfin", &[])];
        let host = fake_host();
        let guard = test_guard();
        let r = run(&paths, &host, &apps, &guard, 10, false, None);
        drop(guard);
        let file = r.unwrap();
        let (_, sums) = fmt::verify(&file, &SecretString::from(PW.to_string())).unwrap();
        let history = load_history(&paths);
        cleanup(&paths, &out);
        let note = format!("apps/nextcloud{RECORD_NOTE}");
        assert!(sums.entries.iter().any(|e| e.path.starts_with("apps/nextcloud/")), "its data is in the file");
        assert_eq!(history[0].apps, ["nextcloud", "jellyfin"]);
        assert_eq!((history[0].status.as_str(), history[0].notes.as_slice()), ("partial", &[note.clone()][..]));
        assert_eq!(left_out_code(&note), "app_record_unreadable");
    }

    #[test]
    fn a_file_damaged_after_writing_is_never_published() {
        let (paths, out) = konak_with_apps("run-verify", &["nextcloud"]);
        let mut apps = FakeApps::new(true);
        apps.sizes = vec![size("nextcloud", &["db"])];
        // Incompressible, so most of it is on disk when the volume is read; then one byte of what
        // is already written changes (a bad disk, a sync tool).
        let mut x = 0x2545_f491_u32;
        apps.data = (0..3 << 20)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect();
        let dir = out.clone();
        apps.on_read = Some(Box::new(move |what| {
            if what.starts_with("volume") {
                let name = files_in(&dir).into_iter().find(|n| n.ends_with(PARTIAL)).unwrap();
                let mut bytes = std::fs::read(dir.join(&name)).unwrap();
                assert!(bytes.len() > 4096);
                bytes[2000] ^= 1;
                let mut f = std::fs::OpenOptions::new().write(true).open(dir.join(&name)).unwrap();
                f.write_all(&bytes).unwrap();
            }
        }));
        let host = fake_host();
        let guard = test_guard();
        let r = run(&paths, &host, &apps, &guard, 10, false, None);
        drop(guard);
        let left = files_in(&out);
        cleanup(&paths, &out);
        assert_eq!(r.unwrap_err().step, "verify");
        assert!(left.is_empty(), "no backup file, no partial file: {left:?}");
    }

    #[test]
    fn a_copy_spec_writes_one_app_outside_the_history() {
        let (paths, out) = konak_with_apps("copy-spec", &["nextcloud", "jellyfin"]);
        let dir = temp_dir("copy-spec-dir");
        // A backup of the user's in the same folder is neither counted nor pruned.
        std::fs::write(dir.join("konak-20260101-000000.konakbackup"), b"other").unwrap();
        let mut apps = FakeApps::new(false);
        apps.sizes = vec![size("nextcloud", &["db"]), size("jellyfin", &[])];
        let spec = |ids: &[&str]| CopySpec {
            dir: dir.clone(),
            file_name: "nextcloud-7.konakbackup".into(),
            passphrase: SecretString::from("copy key".to_string()),
            apps: ids.iter().map(|s| s.to_string()).collect(),
            libraries: vec![],
            content: vec![],
            log_n: 10,
        };
        let host = fake_host();
        let r = write(&paths, &host, &apps, &spec(&["nextcloud"]));
        let ghost = write(&paths, &host, &apps, &CopySpec { file_name: "ghost-7.konakbackup".into(), ..spec(&["ghost"]) });
        let file = r.unwrap();
        let b = fmt::open(&file, &SecretString::from("copy key".to_string())).unwrap();
        let manifest = b.manifest.clone();
        let sums = b.for_each_entry(|_, _, _| Ok(())).unwrap();
        let own = proves_own(&paths, &manifest);
        let (history, mut names) = (load_history(&paths), files_in(&dir));
        names.sort();
        cleanup(&paths, &out);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(file, dir.join("nextcloud-7.konakbackup"));
        assert_eq!(manifest.apps.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(), ["nextcloud"]);
        assert!(manifest.libraries.is_empty() && manifest.content.is_empty());
        assert!(sums.entries.iter().all(|e| !e.path.starts_with("photos/") && !e.path.starts_with("apps/jellyfin")));
        assert!(own, "the copy carries its own proof");
        assert!(history.is_empty(), "never in the backup history");
        assert_eq!(names, ["konak-20260101-000000.konakbackup", "nextcloud-7.konakbackup"], "nothing pruned, no partial left");
        assert!(ghost.is_err(), "an app the copy cannot hold fails it");
        assert!(sums.skipped.is_empty());
    }

    /// A copy is not a backup run: a cancel of the running backup (the run's flag) never stops it.
    /// It was the cause of this module's flaky copy test (Q1-F1).
    #[test]
    fn a_copy_ignores_a_cancel_of_the_backup_run() {
        let (paths, out) = konak_with_apps("copy-cancel", &["nextcloud"]);
        let dir = temp_dir("copy-cancel-dir");
        let mut apps = FakeApps::new(false);
        apps.sizes = vec![size("nextcloud", &["db"])];
        let spec = CopySpec {
            dir: dir.clone(),
            file_name: "nextcloud-7.konakbackup".into(),
            passphrase: SecretString::from("copy key".to_string()),
            apps: vec!["nextcloud".into()],
            libraries: vec![],
            content: vec![],
            log_n: 10,
        };
        // Held so no backup run of another test sees this cancel.
        let guard = test_guard();
        CANCEL.store(true, Ordering::SeqCst);
        let r = write(&paths, &fake_host(), &apps, &spec);
        CANCEL.store(false, Ordering::SeqCst);
        drop(guard);
        cleanup(&paths, &out);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(r.is_ok(), "{r:?}");
    }

    /// A marker names its process by pid and start time: a pid Windows gave to a newer process of the
    /// same program (a `--mcp` konak.exe after Konak ended mid-run) is not that run.
    #[test]
    fn a_marker_whose_pid_was_reused_is_not_a_run() {
        let paths = crate::settings::tests::temp_paths("marker-reused");
        // Wherever this Windows is installed (audit T-F9).
        let exe = &crate::shell::system_dir().join("PING.EXE");
        let mut child = std::process::Command::new(exe).args(["-n", "30", "127.0.0.1"]).stdout(std::process::Stdio::null()).spawn().unwrap();
        let pid = child.id();
        let started = crate::diag::process_started(pid).unwrap();
        std::fs::write(run_marker_file(&paths), format!(r#"{{"pid":{pid},"started":{started},"op":"backup"}}"#)).unwrap();
        let live = running_elsewhere(&paths, exe);
        std::fs::write(run_marker_file(&paths), format!(r#"{{"pid":{pid},"started":{},"op":"backup"}}"#, started - 1)).unwrap();
        let reused = running_elsewhere(&paths, exe);
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(live, Some((pid, "backup".to_string())), "the marker's own process is a run");
        assert_eq!(reused, None, "a newer process with the marker's pid is not");
    }

    /// The markers this process writes carry its start time.
    #[test]
    fn markers_carry_the_start_time() {
        let paths = crate::settings::tests::temp_paths("marker-started");
        let own = crate::diag::process_started(std::process::id());
        let read = |f: PathBuf| serde_json::from_slice::<serde_json::Value>(&std::fs::read(f).unwrap()).unwrap()["started"].as_u64();
        let run = RunMarker::new(&paths, "backup");
        let install = InstallMarker::new(&paths);
        let (r, i) = (read(run_marker_file(&paths)), read(install_marker_file(&paths)));
        drop((run, install));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(own.is_some());
        assert_eq!((r, i), (own, own));
    }

    /// At the window's start, markers another process left go (its pid may now be a `--mcp`
    /// konak.exe that `--stop` would wait for); this process's own stay.
    #[test]
    fn markers_of_another_process_are_cleared_at_start() {
        let paths = crate::settings::tests::temp_paths("marker-stale");
        let parent = crate::diag::parent_pid(std::process::id()).unwrap();
        std::fs::write(run_marker_file(&paths), format!(r#"{{"pid":{parent},"op":"backup"}}"#)).unwrap();
        std::fs::write(install_marker_file(&paths), format!(r#"{{"pid":{parent},"op":"install"}}"#)).unwrap();
        clear_stale_markers(&paths);
        let gone = !run_marker_file(&paths).exists() && !install_marker_file(&paths).exists();
        let own = RunMarker::new(&paths, "recover");
        clear_stale_markers(&paths);
        let kept = run_marker_file(&paths).exists();
        drop(own);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(gone, "another process's markers go");
        assert!(kept, "this process's own marker stays");
    }

    #[test]
    fn run_markers_nest() {
        let paths = crate::settings::tests::temp_paths("marker-nest");
        let op = || std::fs::read(run_marker_file(&paths)).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()).map(|v| v["op"].as_str().unwrap_or_default().to_string());
        // A stale marker of another process is not nested into.
        std::fs::write(run_marker_file(&paths), r#"{"pid":4294967295,"op":"restore"}"#).unwrap();
        drop(RunMarker::new(&paths, "backup"));
        let stale_gone = !run_marker_file(&paths).exists();
        let outer = RunMarker::new(&paths, "update");
        let inner = RunMarker::new(&paths, "restore");
        let during = op();
        drop(inner);
        let after_inner = op();
        drop(outer);
        let after_outer = op();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(during.as_deref(), Some("restore"));
        assert_eq!(after_inner.as_deref(), Some("update"), "the outer marker survives the inner one");
        assert_eq!(after_outer, None);
        assert!(stale_gone);
    }

    #[test]
    fn the_op_is_known_from_the_moment_the_guard_is_taken() {
        let g = test_guard();
        let during = running_op();
        drop(g);
        assert_eq!(during.as_deref(), Some("backup"), "not `recover` before the run's marker is written");
        // Another test may take the guard right after the drop; the op must clear once none holds it.
        let t0 = Instant::now();
        while running_op().is_some() && t0.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(running_op(), None);
    }

    /// `inspect` decompresses at most `scan_max` bytes of other entries while it looks for the CA:
    /// a file whose CA lies after more app data (a file of an earlier build, or a crafted one that
    /// expands to terabytes) is shown without its CA instead of being read to its end.
    #[test]
    fn the_ca_scan_stops_after_its_limit() {
        let dir = temp_dir("ca-scan-cap");
        let file = dir.join("b.konakbackup");
        // Its apps come before the CA: 16 bytes of folder, then the volume stream.
        fmt::tests::write_sample(&file, "pw", &fmt::tests::manifest(1), &[7u8; 4096]);
        let open = || fmt::open(&file, &fmt::tests::pw("pw")).unwrap();
        let (within, _) = ca_files(open(), 1 << 20);
        let (past, _) = ca_files(open(), 1024);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(within.as_deref(), Some("-----BEGIN CERTIFICATE-----"));
        assert_eq!(past, None, "the scan stopped in the volume stream");
    }

    /// A run leaves a row from its start: a Konak that ends in the middle of it (killed, the PC
    /// switched off) still has the run in the history, shown as interrupted. While the run goes on
    /// the row is not listed, and its end replaces it.
    #[test]
    fn a_run_that_never_ends_is_listed_as_interrupted() {
        let (paths, out) = konak_with_apps("run-killed", &["nextcloud"]);
        let mut apps = FakeApps::new(true);
        apps.sizes = vec![size("nextcloud", &[])];
        // The history file's statuses and how many rows `list` shows, while the app is read.
        type During = std::rc::Rc<RefCell<Option<(Vec<String>, usize)>>>;
        let during: During = Default::default();
        let (seen, p) = (during.clone(), paths.clone());
        apps.on_read = Some(Box::new(move |_| {
            let file: Vec<serde_json::Value> = serde_json::from_slice(&std::fs::read(history_file(&p)).unwrap_or_default()).unwrap_or_default();
            *seen.borrow_mut() = Some((file.iter().map(|h| h["status"].as_str().unwrap_or("").to_string()).collect(), list(&p).len()));
        }));
        let guard = test_guard();
        let r = run(&paths, &fake_host(), &apps, &guard, 10, true, None);
        drop(guard);
        let after = load_history(&paths);
        // What a Konak that ended there leaves: the run's start row, and no run going on.
        let mut killed = after[0].clone();
        killed.status = "running".into();
        killed.created_unix = 5;
        let mut h = after.clone();
        h.push(killed);
        settings::write_atomic(&history_file(&paths), &serde_json::to_vec(&h).unwrap()).unwrap();
        let listed = list(&paths);
        let runs = recent_runs(&paths, 5, false);
        cleanup(&paths, &out);
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(during.borrow().clone(), Some((vec!["running".to_string()], 0)), "written at the start, not listed meanwhile");
        assert_eq!(after.iter().map(|h| h.status.as_str()).collect::<Vec<_>>(), ["ok"], "the end replaced it");
        let row = listed.iter().find(|e| e.created_unix == 5).expect("the interrupted run is listed");
        assert_eq!((row.status, row.error.as_deref(), row.file.as_str()), ("failed", Some(INTERRUPTED), ""));
        assert_eq!(runs.iter().map(|r| r.result.as_str()).collect::<Vec<_>>(), ["finished", "failed"]);
    }

    /// A failed run's detail (history and event) is masked with the apps' secret values, not only
    /// by the patterns: the distro's output can carry them.
    #[test]
    fn a_failed_run_detail_is_masked_with_the_known_secrets() {
        let (paths, out) = konak_with_apps("run-fail-secret", &["nextcloud"]);
        let mut apps = FakeApps::new(true);
        apps.sizes = vec![size("nextcloud", &[])];
        apps.sizes_error = Some(format!("du said {FAKE_SECRET}"));
        let host = fake_host();
        let guard = test_guard();
        let r = run(&paths, &host, &apps, &guard, 10, false, None);
        drop(guard);
        let history = load_history(&paths);
        let event = host.events.borrow().last().cloned().unwrap();
        cleanup(&paths, &out);
        assert!(r.is_err());
        for detail in [history[0].detail.clone(), event.detail.clone()] {
            let detail = detail.unwrap_or_default();
            assert!(detail.contains(crate::redact::MASK) && !detail.contains(FAKE_SECRET), "{detail}");
        }
    }

    /// A cancelled run's row names the apps it had archived before the cancel, not every app chosen.
    #[test]
    fn a_cancelled_row_lists_only_the_apps_done() {
        let (paths, out) = konak_with_apps("run-cancel-apps", &["nextcloud", "jellyfin"]);
        let mut apps = FakeApps::new(true);
        apps.sizes = vec![size("nextcloud", &[]), size("jellyfin", &[])];
        apps.on_read = Some(Box::new(|what| {
            if what.starts_with("folder jellyfin") {
                cancel("backup").unwrap();
            }
        }));
        let guard = test_guard();
        let r = run(&paths, &fake_host(), &apps, &guard, 10, false, None);
        drop(guard);
        let history = load_history(&paths);
        let listed = list(&paths);
        cleanup(&paths, &out);
        assert!(r.is_err());
        assert_eq!((history[0].status.as_str(), history[0].apps.clone()), ("cancelled", vec!["nextcloud".to_string()]));
        assert_eq!(listed[0].apps, ["nextcloud"]);
    }

    #[test]
    fn a_cancelled_run_restarts_the_app_and_leaves_no_file() {
        {
            let _g = loop {
                if let Ok(g) = Guard::acquire("recover") {
                    break g;
                }
                std::thread::sleep(Duration::from_millis(20));
            };
            assert_eq!(cancel("backup").unwrap_err(), "backup_not_running", "nothing to cancel while no backup runs");
        }
        let (paths, out) = konak_with_apps("run-cancel", &["nextcloud"]);
        let mut apps = FakeApps::new(true);
        apps.sizes = vec![size("nextcloud", &["db"])];
        apps.on_read = Some(Box::new(|what| {
            if what.starts_with("folder") {
                assert_eq!(running_op().as_deref(), Some("backup"));
                cancel("backup").unwrap();
            }
        }));
        let host = fake_host();
        let guard = test_guard();
        let r = run(&paths, &host, &apps, &guard, 10, false, None);
        let after = cancelled();
        drop(guard);
        let left = files_in(&out);
        let history = load_history(&paths);
        let listed = list(&paths);
        let inflight = inflight_app(&paths);
        cleanup(&paths, &out);
        assert!(r.is_err());
        assert!(!after, "the cancel request is cleared for the next run");
        assert_eq!(*host.released.borrow(), [("nextcloud".to_string(), Ok(()))], "a cancel is not shown as the app's failure");
        assert_eq!(listed.iter().map(|e| (e.status, e.file.as_str(), e.error.as_deref())).collect::<Vec<_>>(), [("cancelled", "", Some(CANCELLED))], "listed, with no file name");
        assert!(left.is_empty(), "{left:?}");
        assert_eq!(inflight, None);
        assert_eq!((history[0].status.as_str(), history[0].error.as_deref()), ("cancelled", Some(CANCELLED)));
        let last = host.events.borrow().last().cloned().unwrap();
        assert_eq!((last.state, last.error.as_deref()), ("cancelled", Some(CANCELLED)));
        // With a named volume, the app is read while it is stopped.
        assert_eq!(*apps.calls.borrow(), ["running nextcloud", "stop nextcloud", "snapshot nextcloud", "read folder nextcloud@backup-1", "start nextcloud", "drop nextcloud@backup-1"], "started again, the snapshot dropped");
    }

    #[test]
    fn recover_starts_only_an_app_the_user_had_running() {
        let paths = crate::settings::tests::temp_paths("recover");
        let mut st = State { done: true, ..State::default() };
        st.apps = vec![
            InstalledApp { id: "jellyfin".into(), name: "jellyfin".into(), installed_unix: 1, claimed: true, stopped: true, last_update: None, skipped_revision: None },
            InstalledApp { id: "immich".into(), name: "immich".into(), installed_unix: 1, claimed: true, stopped: false, last_update: None, skipped_revision: None },
        ];
        st.save(&paths);
        let apps = FakeApps::new(false);
        let mark = |id: &str| settings::write_atomic(&inflight_file(&paths), serde_json::json!({ "app": id }).to_string().as_bytes()).unwrap();
        let none = recover(&paths, &apps);
        mark("jellyfin");
        let stopped = recover(&paths, &apps);
        let calls_after_stopped = apps.calls.borrow().clone();
        mark("immich");
        let running = recover(&paths, &apps);
        let left = inflight_app(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(none, None);
        assert_eq!(stopped.as_deref(), Some("jellyfin"));
        assert!(calls_after_stopped.is_empty(), "a user-stopped app stays stopped: {calls_after_stopped:?}");
        assert_eq!(running.as_deref(), Some("immich"));
        assert_eq!(*apps.calls.borrow(), ["start immich"]);
        assert_eq!(left, None);
    }

    #[test]
    fn schedule_checks_move_the_starting_point_only_when_they_should() {
        let paths = crate::settings::tests::temp_paths("schedule-check");
        let out = temp_dir("schedule-check-out");
        let (t, day) = (now(), 86_400);
        let mut s = settings::Settings::default();
        assert_eq!(s.backup.schedule.kind, "daily");
        // Not set up (no folder, no password): the slot is passed over, so setting them up later
        // does not start a backup at once.
        write_baseline(&paths, t - 3 * day);
        let not_ready = schedule_check(&paths, &s, t);
        let after_not_ready = read_baseline(&paths);
        s.backup.location = Some(out.to_string_lossy().to_string());
        s.backup.password_set = true;
        let just_ready = schedule_check(&paths, &s, t);
        // A due slot is consumed by the run that starts, not by the check.
        write_baseline(&paths, t - 3 * day);
        let due_now = schedule_check(&paths, &s, t);
        let after_due = read_baseline(&paths);
        consume_slot(&paths);
        let consumed = read_baseline(&paths);
        // A starting point in the future (a clock that was wrong) is reset to now.
        write_baseline(&paths, t + 365 * day);
        let future = schedule_check(&paths, &s, t);
        let after_future = read_baseline(&paths);
        // The folder's drive is not connected: kept due.
        let free = (b'D'..=b'Z').rev().map(|l| format!("{}:\\konak-backups", l as char)).find(|l| drive_missing(l));
        let missing = free.map(|loc| {
            s.backup.location = Some(loc);
            write_baseline(&paths, t - 3 * day);
            (schedule_check(&paths, &s, t), read_baseline(&paths))
        });
        cleanup(&paths, &out);
        assert!(!not_ready);
        assert_eq!(after_not_ready, Some(t));
        assert!(!just_ready, "the first scheduled run is the next slot");
        assert!(due_now);
        assert_eq!(after_due, Some(t - 3 * day));
        assert!(consumed.is_some_and(|b| b >= t));
        assert!(!future);
        assert_eq!(after_future, Some(t));
        if let Some((due, baseline)) = missing {
            assert!(!due);
            assert_eq!(baseline, Some(t - 3 * day), "still due once the drive is back");
        }
        assert!(!drive_missing(r"\\nas\share") && !drive_missing(r"C:\x"));
    }

    /// Ledger 04 Tier 1 #3: a scheduled run that failed, or that Konak's end cut off, is tried
    /// again an hour later, up to three runs a slot; one that ends well or is cancelled is not.
    #[test]
    fn a_failed_or_cut_off_scheduled_run_is_tried_again() {
        let paths = crate::settings::tests::temp_paths("schedule-retry");
        let out = temp_dir("schedule-retry-out");
        let (t, day, hour) = (now(), 86_400, RETRY_AFTER);
        let mut s = settings::Settings::default();
        s.backup.location = Some(out.to_string_lossy().to_string());
        s.backup.password_set = true;
        // The daily slot is an hour before `t`, so the next one is a day away and no slot falls
        // inside the hours this test steps through, whatever the time it runs at.
        let slot = local_of(t - hour).unwrap();
        s.backup.schedule.time = format!("{:02}:{:02}", slot.hour(), slot.minute());
        let sched = s.backup.schedule.clone();
        // A slot is due and its run starts; Konak ends before the run does.
        write_baseline(&paths, t - 3 * day);
        let first = schedule_check(&paths, &s, t);
        consume_slot_at(&paths, &sched, t);
        let during = schedule_check(&paths, &s, t + 60);
        let cut_off = schedule_check(&paths, &s, t + hour);
        // The second run fails: tried again an hour after it ended.
        consume_slot_at(&paths, &sched, t + hour);
        settle_slot(&paths, true, t + 2 * hour);
        let too_soon = schedule_check(&paths, &s, t + 2 * hour + 60);
        let third_due = schedule_check(&paths, &s, t + 3 * hour);
        // The third run fails too: no fourth run for this slot.
        consume_slot_at(&paths, &sched, t + 3 * hour);
        settle_slot(&paths, true, t + 3 * hour + 60);
        let fourth = schedule_check(&paths, &s, t + 5 * hour);
        // The next slot starts counting again from one.
        consume_slot_at(&paths, &sched, t + day + 60);
        let next_slot_tries = read_schedule_state(&paths).map(|x| (x.tries, x.retry_unix));
        // A run that ends well is settled, and so is a cancelled one.
        settle_slot(&paths, false, t + day + 120);
        let after_ok = schedule_check(&paths, &s, t + day + 2 * hour);
        // A file an older Konak wrote (no retry fields) still reads.
        std::fs::write(schedule_file(&paths), format!("{{\"baseline_unix\":{}}}", t - 3 * day)).unwrap();
        let old_file = schedule_check(&paths, &s, t);
        cleanup(&paths, &out);
        assert!(first && !during, "{first} {during}");
        assert!(cut_off, "a run Konak's end cut off is tried again");
        assert!(!too_soon && third_due, "{too_soon} {third_due}");
        assert!(!fourth, "three runs a slot at most");
        assert_eq!(next_slot_tries, Some((1, Some(t + day + 60 + hour))));
        assert!(!after_ok);
        assert!(old_file);
    }

    #[test]
    fn a_file_that_grows_while_read_is_noticed() {
        let dir = temp_dir("grow");
        let f = dir.join("upload.jpg");
        std::fs::write(&f, b"first part").unwrap();
        let meta = std::fs::metadata(&f).unwrap();
        let same = changed_since(&f, &meta);
        std::fs::OpenOptions::new().append(true).open(&f).unwrap().write_all(b" and more").unwrap();
        let grown = changed_since(&f, &meta);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!same && grown);
    }

    #[test]
    fn keep_awake_holds_the_pc_up_for_its_thread_only_while_it_lives() {
        use windows_sys::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED};
        // SAFETY: this test thread's own execution state only.
        let state = || unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
        state();
        let during = {
            let _awake = KeepAwake::new();
            let s = state();
            // Put it back for the rest of the block, as `state` cleared it.
            unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) };
            s
        };
        let after = state();
        assert_eq!(during & (ES_CONTINUOUS | ES_SYSTEM_REQUIRED), ES_CONTINUOUS | ES_SYSTEM_REQUIRED);
        assert_eq!(after & ES_SYSTEM_REQUIRED, 0);
    }

    #[test]
    fn the_install_id_is_made_once() {
        let paths = crate::settings::tests::temp_paths("install-id");
        let (a, b) = (install_id(&paths), install_id(&paths));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(a, b);
        assert!(a.len() == 32 && a.bytes().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn a_missing_install_id_is_created_and_kept() {
        let paths = crate::settings::tests::temp_paths("install-id-missing");
        std::fs::create_dir_all(&paths.home).unwrap();
        assert!(!install_id_file(&paths).exists());
        let a = install_id(&paths);
        let on_disk = std::fs::read_to_string(install_id_file(&paths)).unwrap();
        let b = install_id(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!((on_disk.trim(), b.as_str()), (a.as_str(), a.as_str()));
    }

    #[test]
    fn an_invalid_install_id_is_replaced() {
        let paths = crate::settings::tests::temp_paths("install-id-invalid");
        std::fs::create_dir_all(&paths.home).unwrap();
        std::fs::write(install_id_file(&paths), "not an id").unwrap();
        let a = install_id(&paths);
        let on_disk = std::fs::read_to_string(install_id_file(&paths)).unwrap();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(on_disk.trim(), a);
        assert!(a.len() == 32 && a.bytes().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn an_unreadable_install_id_is_not_overwritten() {
        let paths = crate::settings::tests::temp_paths("install-id-unreadable");
        // A directory in place of the file: reading it fails with something other than NotFound.
        std::fs::create_dir_all(install_id_file(&paths)).unwrap();
        let a = install_id(&paths);
        let still_a_dir = install_id_file(&paths).is_dir();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(still_a_dir, "the stored id was not replaced");
        assert!(a.len() == 32 && a.bytes().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn backup_includes_record() {
        let (paths, out) = konak_with_apps("run-record", &["jellyfin"]);
        let mut rec = crate::records::from_catalog(crate::catalog::get("jellyfin").unwrap());
        rec.definition.definition_mut().compose = "services:
  web:
    image: example.test/frozen:7
".into();
        crate::records::save(&paths, &rec).unwrap();
        let mut apps = FakeApps::new(true);
        apps.sizes = vec![size("jellyfin", &[])];
        let host = fake_host();
        let guard = test_guard();
        let r = run(&paths, &host, &apps, &guard, 10, false, None);
        drop(guard);
        let manifest = fmt::open(&r.unwrap(), &SecretString::from(PW.to_string())).unwrap().manifest;
        cleanup(&paths, &out);
        let am = &manifest.apps[0];
        let record = am.record.as_ref().expect("the manifest carries the record");
        assert_eq!(record["format"], crate::records::FORMAT);
        assert_eq!(serde_json::from_value::<crate::records::InstallRecord>(record.clone()).unwrap(), rec);
        assert_eq!(am.images, ["example.test/frozen:7"], "images come from the record's compose");
    }

    #[test]
    fn backup_keeps_a_newer_record_as_it_is() {
        let (paths, out) = konak_with_apps("run-record-newer", &["jellyfin"]);
        let raw = serde_json::json!({ "format": crate::records::FORMAT + 1, "revision": 9, "definition": { "port": 17101, "health_path": "/", "future_field": [1] } });
        std::fs::create_dir_all(paths.records_dir()).unwrap();
        std::fs::write(paths.records_dir().join("jellyfin.json"), raw.to_string()).unwrap();
        let mut apps = FakeApps::new(true);
        apps.sizes = vec![size("jellyfin", &[])];
        let host = fake_host();
        let guard = test_guard();
        let r = run(&paths, &host, &apps, &guard, 10, false, None);
        drop(guard);
        let manifest = fmt::open(&r.unwrap(), &SecretString::from(PW.to_string())).unwrap().manifest;
        cleanup(&paths, &out);
        assert_eq!(manifest.apps[0].record, Some(raw));
    }

    #[test]
    fn backup_keeps_an_app_the_catalog_lacks() {
        let paths = crate::settings::tests::temp_paths("included-record-only");
        let mut rec = crate::records::from_catalog(crate::catalog::get("jellyfin").unwrap());
        rec.definition.definition_mut().id = "ghost".into();
        crate::records::save(&paths, &rec).unwrap();
        std::fs::write(paths.records_dir().join("broken.json"), "not json").unwrap();
        let st = State { apps: ["ghost", "jellyfin", "unknown", "broken"].iter().map(|id| InstalledApp { id: id.to_string(), name: id.to_string(), installed_unix: 1, claimed: true, stopped: false, last_update: None, skipped_revision: None }).collect(), ..State::default() };
        let ids: Vec<&str> = included(&paths, &st, &[]).iter().map(|a| a.id.as_str()).collect();
        let only: Vec<&str> = included(&paths, &st, &["ghost".to_string()]).iter().map(|a| a.id.as_str()).collect();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(ids, ["ghost", "jellyfin"], "an app with neither a readable record nor a catalog entry is left out");
        assert_eq!(only, ["ghost"]);
    }

    use crate::records::tests::FORMAT1_FIXTURES as FIXTURES;

    fn app(id: &str) -> InstalledApp {
        InstalledApp { id: id.into(), name: id.into(), installed_unix: 1, claimed: true, stopped: false, last_update: None, skipped_revision: None }
    }

    fn state_of(ids: &[&str]) -> State {
        let st = State { apps: ids.iter().map(|id| app(id)).collect(), ..State::default() };
        st
    }

    fn put(paths: &Paths, id: &str, text: &str) {
        std::fs::create_dir_all(paths.records_dir()).unwrap();
        std::fs::write(paths.records_dir().join(format!("{id}.json")), text).unwrap();
    }

    fn routed_port(state: &State, paths: &Paths, id: &str) -> Option<u16> {
        let (routes, skipped) = crate::services::routes_checked(state, &|i| crate::apps::serve(paths, i));
        assert!(skipped.is_empty());
        routes.iter().find(|r| r.id == id).map(|r| r.port)
    }

    /// Records of the layout before storage roles (the captured format-1 ones, and format 2) keep
    /// nothing of the floor: the layout they describe is refused at start. Not served or routed, not
    /// rendered, not in a backup, and the file is left as it is.
    #[test]
    fn legacy_records_keep_no_floor() {
        use crate::records::{self, Loaded};
        for (id, text) in FIXTURES {
            for format in [1, 2] {
                let paths = crate::settings::tests::temp_paths(&format!("floor-legacy-{id}-{format}"));
                let mut v: serde_json::Value = serde_json::from_str(text).unwrap();
                v["format"] = format.into();
                let text = v.to_string();
                put(&paths, id, &text);
                assert!(matches!(records::load(&paths, id), Ok(Loaded::Legacy { .. })), "{id} {format}");
                assert_eq!(crate::apps::serve(&paths, id), None, "{id} {format}: serve");
                let state = state_of(&[id]);
                assert_eq!(routed_port(&state, &paths, id), None, "{id} {format}: route");
                assert!(included(&paths, &state, &[]).is_empty(), "{id} {format}: backup");
                assert_eq!(record_of(&paths, id).0, None, "{id} {format}: no record in a backup");
                assert!(!record_of(&paths, id).2, "{id} {format}: a legacy record is not noted");
                assert_eq!(crate::apps::definition(&paths, id), Err("record_legacy".to_string()), "{id} {format}: definition");
                assert_eq!(std::fs::read_to_string(paths.records_dir().join(format!("{id}.json"))).unwrap(), text, "{id} {format}");
                let _ = std::fs::remove_dir_all(&paths.home);
            }
        }
    }

    #[test]
    fn floor_holds_for_a_newer_record() {
        use crate::records::FORMAT;
        for (id, text) in FIXTURES {
            let paths = crate::settings::tests::temp_paths(&format!("floor-newer-{id}"));
            let mut v: serde_json::Value = serde_json::from_str(text).unwrap();
            let port = v["definition"]["port"].as_u64().unwrap() as u16;
            v["format"] = (FORMAT + 1).into();
            v["future_field"] = true.into();
            v["definition"]["future_field"] = "x".into();
            put(&paths, id, &v.to_string());

            let state = state_of(&[id]);
            assert_eq!(crate::apps::serve(&paths, id).map(|s| s.port), Some(port), "{id}: serve");
            assert_eq!(routed_port(&state, &paths, id), Some(port), "{id}: route");
            assert_eq!(included(&paths, &state, &[]).len(), 1, "{id}: backup");
            assert_eq!(crate::apps::definition(&paths, id), Err("record_newer".to_string()), "{id}: definition");
            // Item 45.15: none of them rewrote the newer record.
            let after = std::fs::read_to_string(paths.records_dir().join(format!("{id}.json")));
            let _ = std::fs::remove_dir_all(&paths.home);
            assert_eq!(after.ok(), Some(v.to_string()), "{id}: the record is left as it is");
        }
    }

    /// A run given its own choice archives exactly that, and leaves the settings file alone.
    #[test]
    fn a_run_with_its_own_include_holds_exactly_that() {
        let (paths, out) = konak_with_apps("run-own-include", &["nextcloud", "vaultwarden"]);
        // The settings say: every app plus Photos. This run says: vaultwarden and Media only.
        std::fs::create_dir_all(&paths.media).unwrap();
        std::fs::write(paths.media.join("film.mkv"), b"film").unwrap();
        let before = std::fs::read(paths.home.join("settings.json")).unwrap();
        let own = settings::Include { apps: vec!["vaultwarden".into()], libraries: vec!["media".into()], content: vec![] };
        let mut apps = FakeApps::new(true);
        apps.sizes = vec![size("nextcloud", &[]), size("vaultwarden", &[])];
        let host = fake_host();
        let guard = test_guard();
        let file = run(&paths, &host, &apps, &guard, 10, false, Some(&own)).unwrap();
        drop(guard);
        let (m, sums) = fmt::verify(&file, &SecretString::from(PW.to_string())).unwrap();
        let after = std::fs::read(paths.home.join("settings.json")).unwrap();
        let history = load_history(&paths);
        cleanup(&paths, &out);
        let order: Vec<&str> = sums.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(order, ["manifest.json", "konak/state.json", "konak/settings.json", "apps/vaultwarden/folder/000000", "media/film.mkv"]);
        assert_eq!(m.libraries, BTreeMap::from([("media".to_string(), 4)]));
        assert_eq!(before, after, "settings.json must not change");
        assert_eq!(history[0].apps, ["vaultwarden"], "the history records what it held");
    }

    #[test]
    fn check_include_refuses_what_is_not_there_and_accepts_what_is() {
        let (paths, out) = konak_with_apps("check-include", &["nextcloud"]);
        let inc = |apps: &[&str], libs: &[&str], content: &[&str]| settings::Include {
            apps: apps.iter().map(|s| s.to_string()).collect(),
            libraries: libs.iter().map(|s| s.to_string()).collect(),
            content: content.iter().map(|s| s.to_string()).collect(),
        };
        let r = (
            check_include(&paths, &inc(&["nextcloud"], &["photos", "media"], &["nextcloud"])),
            check_include(&paths, &inc(&[], &[], &[])),
            check_include(&paths, &inc(&["no-such-app"], &[], &[])),
            check_include(&paths, &inc(&["vaultwarden"], &[], &[])),
            check_include(&paths, &inc(&[], &["music"], &[])),
            check_include(&paths, &inc(&[], &[], &["vaultwarden"])),
        );
        cleanup(&paths, &out);
        assert_eq!(r.0, Ok(()));
        assert_eq!(r.1, Ok(()));
        assert_eq!(r.2, Err("backup_unknown_app".into()));
        assert_eq!(r.3, Err("backup_app_not_installed".into()));
        assert_eq!(r.4, Err("backup_unknown_library".into()));
        assert_eq!(r.5, Err("backup_content_not_installed".into()));
    }

    /// A per-run choice that names an app's content puts that app's files in the archive.
    #[test]
    fn a_run_with_its_own_include_can_hold_content() {
        let (paths, out) = konak_with_apps("run-own-content", &["nextcloud"]);
        let dir = paths.home.join("nextcloud-files");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub").join("doc.txt"), b"document").unwrap();
        let mut rec = crate::records::from_catalog(crate::catalog::get("nextcloud").unwrap());
        rec.definition.definition_mut().storage.insert("FILES".into(), crate::catalog::Storage::Content { owner: 33, mode: "0770".into() });
        rec.storage_paths.insert("FILES".into(), dir.to_string_lossy().into_owned());
        crate::records::save(&paths, &rec).unwrap();
        let own = settings::Include { apps: vec![], libraries: vec![], content: vec!["nextcloud".into()] };
        let mut apps = FakeApps::new(true);
        apps.sizes = vec![size("nextcloud", &[])];
        let host = fake_host();
        let guard = test_guard();
        let file = run(&paths, &host, &apps, &guard, 10, false, Some(&own)).unwrap();
        drop(guard);
        let (m, sums) = fmt::verify(&file, &SecretString::from(PW.to_string())).unwrap();
        cleanup(&paths, &out);
        assert!(sums.entries.iter().any(|e| e.path == "content/nextcloud/FILES/sub/doc.txt"));
        assert_eq!(m.content, BTreeMap::from([("nextcloud".to_string(), 8)]));
        assert!(m.libraries.is_empty(), "the settings' Photos choice does not apply: {:?}", m.libraries);
    }

    #[test]
    fn the_outcome_follows_the_final_progress() {
        assert_eq!(outcome(Some("done"), None), Ok(()));
        assert_eq!(outcome(Some("failed"), Some("backup_app_failed")), Err("backup_app_failed".into()));
        assert_eq!(outcome(Some("cancelled"), Some("backup_cancelled")), Err("backup_cancelled".into()));
        assert_eq!(outcome(Some("failed"), None), Err("backup_failed".into()));
        assert_eq!(outcome(None, None), Err("backup_failed".into()));
        assert_eq!(outcome(Some("running"), None), Err("backup_failed".into()));
    }

    /// The choice an MCP backup request resolves to: what the run holds, checked before any dialog.
    #[test]
    fn an_mcp_choice_resolves_what_the_run_holds() {
        let (paths, out) = konak_with_apps("mcp-choice", &["nextcloud", "jellyfin"]);
        let files = paths.home.join("nc-files");
        std::fs::create_dir_all(&files).unwrap();
        std::fs::write(files.join("a.txt"), b"12345").unwrap();
        let mut rec = crate::records::from_catalog(crate::catalog::get("nextcloud").unwrap());
        rec.definition.definition_mut().storage.insert("FILES".into(), crate::catalog::Storage::Content { owner: 33, mode: "0770".into() });
        rec.storage_paths.insert("FILES".into(), files.to_string_lossy().into_owned());
        crate::records::save(&paths, &rec).unwrap();
        let list = |l: &[&str]| Some(l.iter().map(|s| s.to_string()).collect());
        let inc = |apps: &[&str], libs: &[&str], content: &[&str]| crate::pipe::RunChoice { apps: list(apps), libraries: list(libs), content: list(content) };
        // The settings' choice: every installed app, Photos.
        let from_settings = choice(&paths, None);
        // Its own: one app, its files, no library; the content of an app it leaves out is not held.
        let own = choice(&paths, Some(&inc(&["nextcloud"], &[], &["nextcloud"])));
        let other_content = choice(&paths, Some(&inc(&["jellyfin"], &["media"], &["nextcloud"])));
        let bad = (choice(&paths, Some(&inc(&["no-such-app"], &[], &[]))), choice(&paths, Some(&inc(&[], &["music"], &[]))), choice(&paths, Some(&inc(&[], &[], &["vaultwarden"]))));
        let sizes = estimate_bytes(&paths, &own.clone().unwrap());
        let photos = estimate_bytes(&paths, &from_settings.clone().unwrap());
        // No location, then no password: refused with the panel's codes.
        let mut s = settings::load(&paths);
        s.backup.location = None;
        settings::save(&paths, &s).unwrap();
        let no_location = choice(&paths, None);
        let unset = crate::settings::tests::temp_paths("mcp-choice-nopw");
        State { done: true, ..State::default() }.save(&unset);
        let mut s = settings::Settings::default();
        s.backup.location = Some(out.to_string_lossy().to_string());
        settings::save(&unset, &s).unwrap();
        let no_password = choice(&unset, None);
        let _ = std::fs::remove_dir_all(&unset.home);
        cleanup(&paths, &out);
        let want = |apps: &[&str], libs: &[&str], content: &[&str], from_settings: bool| crate::confirm::BackupChoice {
            apps: apps.iter().map(|s| s.to_string()).collect(),
            libraries: libs.iter().map(|s| s.to_string()).collect(),
            content: content.iter().map(|s| s.to_string()).collect(),
            estimate_bytes: None,
            from_settings,
        };
        assert_eq!(from_settings, Ok(want(&["nextcloud", "jellyfin"], &["photos"], &[], true)));
        assert_eq!(own, Ok(want(&["nextcloud"], &[], &["nextcloud"], false)));
        assert_eq!(other_content, Ok(want(&["jellyfin"], &["media"], &[], false)));
        assert_eq!(bad, (Err("backup_unknown_app".into()), Err("backup_unknown_library".into()), Err("backup_content_not_installed".into())));
        assert_eq!((sizes, photos), (5, 4), "the chosen user files only");
        assert_eq!(no_location, Err("backup_no_location".into()));
        assert_eq!(no_password, Err("backup_no_password".into()));
    }

    /// A request that changes some fields takes the others from the settings as the settings mean
    /// them: a settings list naming an app removed with its data kept does not refuse a request
    /// that only changes the libraries. Only the agent's own fields are checked.
    #[test]
    fn a_partial_choice_takes_the_other_fields_from_the_settings() {
        let (paths, out) = konak_with_apps("mcp-partial", &["nextcloud", "jellyfin"]);
        let mut s = settings::load(&paths);
        // `vaultwarden` was removed with its data kept: still in the settings, no longer installed.
        s.backup.include = settings::Include { apps: vec!["nextcloud".into(), "vaultwarden".into()], libraries: vec!["photos".into()], content: vec!["vaultwarden".into()] };
        settings::save(&paths, &s).unwrap();
        let libraries_only = crate::pipe::RunChoice { libraries: Some(vec!["media".into()]), ..Default::default() };
        let changed = choice(&paths, Some(&libraries_only));
        let unchanged = choice(&paths, None);
        // The agent's own field is still checked.
        let named = choice(&paths, Some(&crate::pipe::RunChoice { apps: Some(vec!["vaultwarden".into()]), ..Default::default() }));
        let content = choice(&paths, Some(&crate::pipe::RunChoice { content: Some(vec!["vaultwarden".into()]), ..Default::default() }));
        cleanup(&paths, &out);
        let want = |libraries: &[&str], from_settings| crate::confirm::BackupChoice {
            apps: vec!["nextcloud".into()],
            libraries: libraries.iter().map(|s| s.to_string()).collect(),
            content: vec![],
            estimate_bytes: None,
            from_settings,
        };
        assert_eq!(changed, Ok(want(&["media"], false)), "the dialog lists what is backed up");
        assert_eq!(unchanged, Ok(want(&["photos"], true)));
        assert_eq!(named, Err("backup_app_not_installed".into()));
        assert_eq!(content, Err("backup_content_not_installed".into()));
    }

    /// The settings name apps that are all gone while other apps are installed: a request that takes
    /// its apps from the settings is refused before any dialog; one that names its apps is not.
    #[test]
    fn settings_apps_that_are_all_gone_are_refused() {
        let (paths, out) = konak_with_apps("mcp-settings-gone", &["nextcloud", "jellyfin"]);
        let old = r#"{"format":2,"revision":1,"definition":{"id":"jellyfin","port":17101,"health_path":"/health","secrets":["A"],"mounts":{"MEDIA_DIR":"media"}}}"#;
        std::fs::create_dir_all(paths.records_dir()).unwrap();
        std::fs::write(crate::records::path(&paths, "jellyfin").unwrap(), old).unwrap();
        let mut s = settings::load(&paths);
        // `vaultwarden` was removed with its data kept; `jellyfin` has an old record.
        s.backup.include.apps = vec!["vaultwarden".into(), "jellyfin".into()];
        settings::save(&paths, &s).unwrap();
        let none = choice(&paths, None);
        let libraries_only = choice(&paths, Some(&crate::pipe::RunChoice { libraries: Some(vec![]), ..Default::default() }));
        let named = choice(&paths, Some(&crate::pipe::RunChoice { apps: Some(vec!["nextcloud".into()]), ..Default::default() }));
        let every = choice(&paths, Some(&crate::pipe::RunChoice { apps: Some(vec![]), ..Default::default() }));
        // With no app a run can back up installed at all, the settings' choice holds the files only.
        let mut state = State::try_load(&paths).unwrap();
        state.apps.retain(|a| a.id == "jellyfin");
        state.save(&paths);
        let only_old = choice(&paths, None);
        cleanup(&paths, &out);
        assert_eq!(none, Err("backup_settings_apps_gone".into()));
        assert_eq!(libraries_only, Err("backup_settings_apps_gone".into()));
        assert_eq!(named.unwrap().apps, ["nextcloud"]);
        assert_eq!(every.unwrap().apps, ["nextcloud"]);
        assert!(only_old.unwrap().apps.is_empty());
    }

    /// An installed app whose install record is of the old kind is left out of every run: naming it
    /// is refused before any dialog, not shown as a backup without it.
    #[test]
    fn naming_an_app_with_an_old_record_is_refused() {
        let (paths, out) = konak_with_apps("mcp-legacy", &["nextcloud", "jellyfin"]);
        let old = r#"{"format":2,"revision":1,"definition":{"id":"jellyfin","port":17101,"health_path":"/health","secrets":["A"],"mounts":{"MEDIA_DIR":"media"}}}"#;
        std::fs::create_dir_all(paths.records_dir()).unwrap();
        std::fs::write(crate::records::path(&paths, "jellyfin").unwrap(), old).unwrap();
        let named = choice(&paths, Some(&crate::pipe::RunChoice { apps: Some(vec!["jellyfin".into()]), ..Default::default() }));
        let checked = check_include(&paths, &settings::Include { apps: vec!["jellyfin".into()], ..Default::default() });
        // Not named: the settings' "every app" skips it, as the panel's run does.
        let all = choice(&paths, None);
        cleanup(&paths, &out);
        assert_eq!(named, Err("record_legacy".into()));
        assert_eq!(checked, Err("record_legacy".into()));
        assert_eq!(all.unwrap().apps, ["nextcloud"]);
    }

    /// An approved settings-based choice is what the run holds, even when the settings or the
    /// installed apps change while the dialog is open.
    #[test]
    fn an_approved_choice_is_what_the_run_holds() {
        let (paths, out) = konak_with_apps("approved-choice", &["nextcloud", "jellyfin"]);
        let approved = choice(&paths, None).unwrap();
        assert!(approved.from_settings);
        // The settings change after the approval: one app only, Media instead of Photos.
        let mut s = settings::load(&paths);
        s.backup.include = settings::Include { apps: vec!["jellyfin".into()], libraries: vec!["media".into()], content: vec![] };
        settings::save(&paths, &s).unwrap();
        let include = approved_include(&paths, &approved).unwrap();
        let state = State::try_load(&paths).unwrap();
        let held = resolve(&paths, &state, &include, true);
        assert_eq!((held.apps, held.libraries), (approved.apps.clone(), approved.libraries.clone()));
        // An app removed meanwhile is a clear refusal, not a smaller run.
        let mut state = State::try_load(&paths).unwrap();
        state.apps.retain(|a| a.id != "nextcloud");
        state.save(&paths);
        let removed = approved_include(&paths, &approved).and_then(|i| check_include(&paths, &i).map(|()| i));
        // A choice with no app, and an app installed afterwards, is refused too.
        let none = crate::confirm::BackupChoice { apps: vec![], ..approved.clone() };
        let appeared = approved_include(&paths, &none);
        cleanup(&paths, &out);
        assert_eq!(removed.map(|_| ()), Err("backup_app_not_installed".into()));
        assert_eq!(appeared.map(|_| ()), Err("backup_changed".into()));
    }

    /// Every note a run can leave has a reason code; the code never carries the note's file name.
    #[test]
    fn left_out_notes_have_reason_codes() {
        let cases = [
            ("apps/nextcloud (left out: busy)", "app_busy"),
            ("apps/nextcloud (left out: stop failed: .env line 3: [redacted])", "app_not_copied"),
            ("apps/nextcloud (removed during the backup)", "app_removed"),
            ("apps/nextcloud (backed up, but nextcloud did not start again: x)", "app_not_started_again"),
            (&format!("apps/nextcloud/sub{NESTED_NOTE}"), "nested_volume"),
            (&format!("apps/nextcloud/link{NOT_FILE_NOTE}"), "not_a_file"),
            ("apps/nextcloud (12 more entries that are not files or folders: left out)", "not_a_file"),
            ("media (folder missing: left out)", "missing_folder"),
            ("photos/2026/a.jpg (changed while it was read)", "file_changed_while_read"),
            ("photos/x (unreadable: Access is denied. (os error 5))", "unreadable"),
            ("photos/x (unreadable)", "unreadable"),
            ("photos/x/\u{FFFD} (name is not Unicode)", "non_unicode_name"),
            ("something new", "other"),
        ];
        for (note, code) in cases {
            assert_eq!(left_out_code(note), code, "{note}");
        }
    }

    /// The newest runs for MCP: time, size, result and the left-out reason codes; never the file's path.
    #[test]
    fn recent_runs_say_how_each_ended() {
        let paths = crate::settings::tests::temp_paths("recent-runs");
        let entry = |created_unix: u64, status: &str, size_bytes: u64, notes: &[&str]| HistoryEntry {
            file: r"D:\Backups\Jane Doe\konak.age".into(),
            created_unix,
            size_bytes,
            apps: vec![],
            status: status.into(),
            error: None,
            detail: None,
            step: None,
            skipped: notes.len() as u64,
            notes: notes.iter().map(|n| n.to_string()).collect(),
            scheduled: false,
            password: None,
        };
        for e in [
            entry(1, "ok", 10, &[]),
            entry(2, "failed", 0, &[]),
            entry(3, "partial", 30, &["apps/nextcloud (left out: busy)", "media (folder missing: left out)"]),
            entry(4, "cancelled", 0, &[]),
            entry(5, "ok", 50, &[]),
            entry(6, "ok", 60, &[]),
        ] {
            record(&paths, e);
        }
        let runs = recent_runs(&paths, 5, false);
        let none = recent_runs(&crate::settings::tests::temp_paths("recent-runs-none"), 5, false);
        let _ = std::fs::remove_dir_all(&paths.home);
        let r = |created_unix, size_bytes, result: &str, left_out: &[&str]| RunSummary { created_unix, size_bytes, result: result.into(), left_out: left_out.iter().map(|c| c.to_string()).collect() };
        assert_eq!(
            runs,
            [r(6, 60, "finished", &[]), r(5, 50, "finished", &[]), r(4, 0, "cancelled", &[]), r(3, 30, "finished_with_items_left_out", &["app_busy", "missing_folder"]), r(2, 0, "failed", &[])]
        );
        assert!(none.is_empty());
        let text = serde_json::to_string(&runs).unwrap();
        assert!(!text.contains(":\\") && !text.contains("\\\\") && !text.contains("Jane"), "{text}");
    }

    /// Audit M-1: the MCP process has no live run of its own, so while the window runs a backup the
    /// newest `running` row is that run, not one Konak's end cut off.
    #[test]
    fn a_run_going_on_in_another_process_is_not_reported_as_interrupted() {
        let paths = crate::settings::tests::temp_paths("recent-runs-elsewhere");
        let entry = |created_unix: u64, status: &str| HistoryEntry {
            file: String::new(),
            created_unix,
            size_bytes: 0,
            apps: vec![],
            status: status.into(),
            error: None,
            detail: None,
            step: None,
            skipped: 0,
            notes: vec![],
            scheduled: false,
            password: None,
        };
        save_history(&paths, vec![entry(3, "running"), entry(2, "running"), entry(1, "ok")]);
        let elsewhere = recent_runs(&paths, 5, true);
        let not = recent_runs(&paths, 5, false);
        let _ = std::fs::remove_dir_all(&paths.home);
        let results = |runs: &[RunSummary]| runs.iter().map(|r| (r.created_unix, r.result.clone())).collect::<Vec<_>>();
        assert_eq!(results(&elsewhere), [(2, "failed".to_string()), (1, "finished".to_string())], "only the newest running row is the live run");
        assert_eq!(results(&not), [(3, "failed".to_string()), (2, "failed".to_string()), (1, "finished".to_string())]);
    }

    /// A run's own entry is found by the file it wrote, also when a scheduled run finished after it
    /// (its entry is then the newest).
    #[test]
    fn a_runs_summary_is_its_own_entry() {
        let paths = crate::settings::tests::temp_paths("run-summary");
        let entry = |file: &str, created_unix: u64, status: &str, scheduled: bool, notes: &[&str]| HistoryEntry {
            file: file.into(),
            created_unix,
            size_bytes: created_unix * 10,
            apps: vec![],
            status: status.into(),
            error: None,
            detail: None,
            step: None,
            skipped: notes.len() as u64,
            notes: notes.iter().map(|n| n.to_string()).collect(),
            scheduled,
            password: None,
        };
        record(&paths, entry(r"D:\B\konak-20261210-100000.konakbackup", 100, "partial", false, &["apps/nextcloud (left out: busy)"]));
        record(&paths, entry("", 101, "failed", true, &[]));
        record(&paths, entry(r"D:\B\konak-20261210-100005.konakbackup", 105, "ok", true, &[]));
        let mine = run_summary(&paths, Path::new("d:/B/konak-20261210-100000.konakbackup"));
        let scheduled = run_summary(&paths, Path::new(r"D:\B\konak-20261210-100005.konakbackup"));
        let none = run_summary(&paths, Path::new(r"D:\B\konak-20261210-110000.konakbackup"));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(mine, Some(RunSummary { created_unix: 100, size_bytes: 1000, result: "finished_with_items_left_out".into(), left_out: vec!["app_busy".into()] }));
        assert_eq!(scheduled.map(|s| s.created_unix), Some(105));
        assert_eq!(none, None);
    }
}
