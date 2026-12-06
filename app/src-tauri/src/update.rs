//! The update engine: moves one installed app along its chain of catalog definitions
//! (`updates::path`) to a newer revision, with a copy of the app first, a rollback from that copy
//! when any step fails, and a recovery at the next start when Konak ended mid-update.
//!
//! Order of a run (one chain = one copy):
//! 1. check: the request against `updates::path` (every breaking step accepted), the copy's key;
//! 2. preflight: room for the copy, for the restore of it a rollback needs, and for the new images;
//! 3. pull: every image of every definition in the chain, while the app keeps running; then the
//!    room is checked again with the images in;
//! 4. the app's route is paused, the app stopped, and copied (`backup::write`, one app);
//! 5. each step: rendered from its definition, started, health-checked and its migration probe
//!    passed (app-install.sh, within `health_timeout_s`);
//! 6. commit: the last step's install record is saved, the route resumed, the copy kept.
//!
//! A failure after the stop restores the copy (`restore::run`, which brings back the old compose,
//! images and data), a failed copy starts the old app again; the route resumes once the app is
//! back, and stays closed (until the next start retries) when that fails.
//! `update-inflight.json` records the phase at each change, so `recover` can finish or undo it.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use age::secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};

use crate::backup::Guard;
use crate::catalog::Manifest;
use crate::installer::{now, InstalledApp, LastUpdate, State};
use crate::paths::Paths;
use crate::records::{self, InstallRecord, Loaded};
use crate::services::Supervisor;
use crate::settings;
use crate::shell;
use crate::updates;

/// How long an update can be undone, and how long its copy is kept.
pub const UNDO_DAYS: u64 = 7;
const DAY: u64 = 24 * 60 * 60;

/// The new images are not measured before the pull: until it is done, this much room is kept for
/// them in the distro and on the Windows volume of its VHDX. The check after the pull sees the real
/// free space instead.
const IMAGE_ALLOWANCE: u64 = 2 << 30;

#[derive(Clone, Debug, PartialEq)]
pub struct UpdateRequest {
    pub id: String,
    /// The revision to end at: the last step of the chain the panel showed.
    pub to: u32,
    /// The revisions of the breaking steps the user ticked one by one.
    pub accepted_breaking: Vec<u32>,
    /// The revision the confirmed chain starts from; a record at another one refuses with
    /// `update_changed` (the app changed after the person confirmed).
    pub expected_from: Option<u32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Outcome {
    pub id: String,
    pub from: Option<u32>,
    pub to: u32,
    /// The pre-update copy, kept for Undo.
    pub copy: PathBuf,
}

/// Where an update failed; `reason` is a code (`update_no_space`, ...) or the technical text.
#[derive(Debug, PartialEq)]
pub struct Failed {
    pub step: &'static str,
    pub reason: String,
}

fn fail(step: &'static str, reason: impl Into<String>) -> Failed {
    Failed { step, reason: reason.into() }
}

/// Why a restore of the copy did not put the app back.
#[derive(Debug, PartialEq)]
pub enum NotRestored {
    /// Refused before it changed anything (a code: `restore_no_space`, `record_unreadable`, ...):
    /// the app is as it was before the restore was tried.
    Refused(String),
    /// It ran and failed, or the app did not come back with the copy's own definition.
    Failed(String),
}

impl std::fmt::Display for NotRestored {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NotRestored::Refused(code) => write!(f, "refused, nothing changed: {code}"),
            NotRestored::Failed(e) => f.write_str(e),
        }
    }
}

impl From<String> for NotRestored {
    fn from(e: String) -> Self {
        NotRestored::Failed(e)
    }
}

/// Progress of a run, for the panel.
pub trait UpdateHost {
    fn step(&self, id: &str, step: &str);
}

/// A host that reports nothing (the startup recovery logs instead).
pub struct Quiet;

impl UpdateHost for Quiet {
    fn step(&self, _id: &str, _step: &str) {}
}

/// What an update changes; `DistroUpdateTarget` in Konak's distro.
pub trait UpdateTarget {
    /// Pulls every image of the definition (by digest); the app keeps running.
    fn pull(&self, def: &Manifest) -> Result<(), String>;
    /// Takes the app's site out of Caddy and mDNS until `resume_route`.
    fn pause_route(&self, id: &str);
    fn resume_route(&self, id: &str);
    /// Stops the app's containers (kept, so `start_old` starts them again).
    fn stop(&self, id: &str) -> Result<(), String>;
    /// Starts the app again from what it ran before the update.
    fn start_old(&self, id: &str) -> Result<(), String>;
    /// Writes the copy of the stopped app to `dest` (the backup engine, one app).
    fn copy(&self, id: &str, dest: &Path) -> Result<(), String>;
    /// Renders the app from `def`, starts it, waits for its health check and migration probe.
    fn render(&self, def: &Manifest, name: &str, claimed: bool) -> Result<(), String>;
    /// Puts the app back as the copy holds it: data, compose, images and install record.
    fn restore_copy(&self, id: &str, copy: &Path) -> Result<(), NotRestored>;
    /// Bytes free on the Windows volume of `dir`.
    fn free_windows(&self, dir: &Path) -> Result<u64, String>;
    /// Bytes free on the distro's disk (`/var/lib/konak`).
    fn free_distro(&self) -> Result<u64, String>;
    /// The app's folder and volumes, in bytes.
    fn app_bytes(&self, id: &str) -> Result<u64, String>;
    /// Every image of the definition's compose is in the distro's store (`podman image exists`).
    fn images_present(&self, def: &Manifest) -> Result<bool, String>;
}

// ---- The operation record ---------------------------------------------------------------------

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
struct Inflight {
    id: String,
    from: Option<u32>,
    to: u32,
    steps_done: Vec<u32>,
    /// `pulled` | `stopped` | `copied` | `rendered` | `commit`.
    phase: String,
    copy: Option<PathBuf>,
    /// The install record before the update, as the record file held it.
    old_record: serde_json::Value,
}

fn inflight_file(paths: &Paths) -> PathBuf {
    paths.home.join("update-inflight.json")
}

fn copies_dir(paths: &Paths) -> PathBuf {
    paths.home.join("update-copies")
}

fn update_key_file(paths: &Paths) -> PathBuf {
    paths.home.join("update-key.dpapi")
}

/// Why an update is refused when its copy would have no key (the update key cannot be read);
/// nothing is touched then.
const NO_KEY: &str = "update_no_copy_key";

/// The passphrase of a copy: always this PC's update key (made on first need), never the backup
/// password, so a later password change cannot break Undo; copies serve only Undo on this PC. A
/// key file that cannot be read is never replaced: `update_no_copy_key` until it can be read again.
pub(crate) fn copy_passphrase(paths: &Paths) -> Result<SecretString, String> {
    match update_key(paths, true) {
        Ok(Some(k)) => Ok(k),
        Ok(None) => Err(NO_KEY.into()),
        Err(e) => {
            crate::log(paths, &format!("update: {e} (kept as it is); no copy can be made"));
            Err(NO_KEY.into())
        }
    }
}

fn hex(bytes: &[u8]) -> SecretString {
    SecretString::from(bytes.iter().map(|b| format!("{b:02x}")).collect::<String>())
}

/// The stored update key as hex; `Ok(None)` when there is none.
fn read_update_key(paths: &Paths) -> Result<Option<SecretString>, String> {
    use age::secrecy::zeroize::Zeroize;
    let blob = match std::fs::read(update_key_file(paths)) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read the update key: {e}")),
    };
    let mut plain = settings::dpapi::unprotect_bytes(&blob, settings::dpapi::UPDATE_KEY_ENTROPY).map_err(|e| format!("cannot unprotect the update key: {e}"))?;
    let key = (plain.len() == 32).then(|| hex(&plain));
    plain.zeroize();
    key.map(Some).ok_or_else(|| "the update key file does not hold a key".into())
}

/// The update key: 32 random bytes, DPAPI-protected for this Windows user in the Konak home, so a
/// copy made with it opens only on this PC. With `create`, made on first need with create-new
/// semantics (a temp file hard-linked to the name): two makers never make two keys.
fn update_key(paths: &Paths, create: bool) -> Result<Option<SecretString>, String> {
    use age::secrecy::zeroize::Zeroize;
    match read_update_key(paths)? {
        Some(k) => return Ok(Some(k)),
        None if !create => return Ok(None),
        None => {}
    }
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| format!("no random bytes for the update key: {e}"))?;
    let blob = settings::dpapi::protect_with(&bytes, settings::dpapi::UPDATE_KEY_ENTROPY);
    let key = hex(&bytes);
    bytes.zeroize();
    let blob = blob.map_err(|e| format!("cannot protect a new update key: {e}"))?;
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = paths.home.join(format!("update-key.new{}-{n}", std::process::id()));
    let linked = settings::write_atomic(&tmp, &blob).and_then(|()| settings::link_new(&tmp, &update_key_file(paths)));
    let _ = std::fs::remove_file(&tmp);
    match linked {
        Ok(()) => Ok(Some(key)),
        // Made meanwhile by another thread or process: that key is the one.
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => read_update_key(paths),
        Err(e) => Err(format!("cannot save a new update key: {e}")),
    }
}

fn mark(paths: &Paths, m: &Inflight) -> Result<(), String> {
    settings::write_atomic(&inflight_file(paths), &serde_json::to_vec(m).expect("the record serializes")).map_err(|e| format!("cannot record the update in progress: {e}"))
}

fn unmark(paths: &Paths) {
    if let Err(e) = std::fs::remove_file(inflight_file(paths)) {
        if e.kind() != std::io::ErrorKind::NotFound {
            crate::log(paths, &format!("update: cannot remove {}: {e}", inflight_file(paths).display()));
        }
    }
}

/// One update, start to end. `_guard` proves no backup, restore or other update runs.
pub fn run(paths: &Paths, host: &dyn UpdateHost, t: &dyn UpdateTarget, guard: &Guard, req: &UpdateRequest) -> Result<Outcome, Failed> {
    let defs = crate::catalog::definitions(&req.id);
    run_with(paths, host, t, guard, req, &defs)
}

/// The definitions of the request's chain, the app's record before it, and its `state.json` entry.
fn check<'d>(paths: &Paths, req: &UpdateRequest, defs: &[&'d Manifest]) -> Result<(Vec<&'d Manifest>, InstallRecord, InstalledApp), Failed> {
    let refuse = |code: &str| fail("check", code);
    let state = State::try_load(paths).map_err(|e| fail("check", e))?;
    let app = state.apps.iter().find(|a| a.id == req.id).cloned().ok_or_else(|| refuse("update_not_installed"))?;
    // A user-stopped app is not updated: each step must start it to prove it healthy.
    if app.stopped {
        return Err(refuse("update_app_stopped"));
    }
    let rec = match records::load(paths, &req.id) {
        Ok(Loaded::Known(r)) => r,
        Ok(Loaded::Newer { .. }) => return Err(refuse("record_newer")),
        Ok(Loaded::Legacy { .. }) => return Err(refuse("record_legacy")),
        Ok(Loaded::Missing) => return Err(refuse("update_no_record")),
        Err(e) => return Err(refuse(&e)),
    };
    if rec.revision != req.expected_from {
        return Err(refuse("update_changed"));
    }
    // `to` may stop part-way along the chain; every breaking step up to it is still checked.
    let steps = updates::chain(rec.revision, defs, req.to, &req.accepted_breaking).map_err(refuse)?;
    let plan = steps.iter().map(|s| defs.iter().find(|d| d.revision == s.to).copied()).collect::<Option<Vec<_>>>().ok_or_else(|| refuse("update_target_unknown"))?;
    Ok((plan, rec, app))
}

/// Room for what a failed update needs: its copy (about the app's size, in the Konak home) and the
/// restore of that copy as its rollback (`restore::short_of_space`, the restore's own check), with
/// `images` bytes more for images not pulled yet. Checked before the pull and again after it (with
/// the images in), before the app is stopped.
fn preflight(paths: &Paths, t: &dyn UpdateTarget, id: &str, images: u64) -> Result<(), Failed> {
    let pre = |e: String| fail("preflight", e);
    let bytes = t.app_bytes(id).map_err(pre)?;
    let short = crate::restore::short_of_space(paths, crate::restore::restore_bytes(bytes).saturating_add(images), &[(&paths.home, bytes)], &|| t.free_distro(), &|d| t.free_windows(d)).map_err(pre)?;
    if let Some(why) = short {
        crate::log(paths, &format!("update {id}: not enough room for the copy and its rollback ({bytes} bytes of app data, {images} kept for images): {why}"));
        return Err(fail("preflight", "update_no_space"));
    }
    Ok(())
}

/// Why an update is refused when its copy would not prove to be this install's (the install key
/// cannot be read): its rollback could not trust the copy's definition. Nothing is touched then.
const NO_INSTALL_KEY: &str = "update_no_install_key";

/// The step a failed render is told as: its migration probe, its health checks, or the render.
fn render_step(e: &str) -> &'static str {
    if e.contains("migration probe did not pass") {
        "migrate"
    } else if crate::apps::health_failed(e) {
        "health"
    } else {
        "render"
    }
}

fn run_with(paths: &Paths, host: &dyn UpdateHost, t: &dyn UpdateTarget, _guard: &Guard, req: &UpdateRequest, defs: &[&Manifest]) -> Result<Outcome, Failed> {
    let _marker = crate::backup::RunMarker::new(paths, "update");
    let id = req.id.as_str();
    // An earlier update that did not finish (its rollback failed at the last start): tried again
    // now; while it stays, no update runs.
    if inflight_file(paths).is_file() {
        // The marker may be another app's: its definitions come from the catalog.
        recover_with(paths, host, t, &|i, rev| defs.iter().find(|d| d.id == i && d.revision == rev).map(|d| (*d).clone()).or_else(|| crate::catalog::definition(i, rev).cloned()));
        if inflight_file(paths).is_file() {
            return Err(fail("check", "update_unfinished"));
        }
    }
    host.step(id, "check");
    let (plan, old, app) = check(paths, req, defs)?;
    copy_passphrase(paths).map_err(|e| fail("check", e))?;
    // The copy's own proof is what lets its rollback (and Undo) run the copy's own definition.
    if !crate::backup::install_key_available(paths) {
        return Err(fail("check", NO_INSTALL_KEY));
    }
    host.step(id, "preflight");
    preflight(paths, t, id, IMAGE_ALLOWANCE)?;

    // The app keeps running while the new images come in; a failure here touches nothing.
    host.step(id, "pull");
    for d in &plan {
        t.pull(d).map_err(|e| fail("pull", e))?;
    }
    // The images took their real room now: the copy and its rollback must still fit.
    preflight(paths, t, id, 0)?;
    crate::log(paths, &format!("update {id}: {:?} -> {} starting", old.revision, req.to));
    let mut m = Inflight {
        id: id.to_string(),
        from: old.revision,
        to: req.to,
        steps_done: vec![],
        phase: "pulled".into(),
        copy: None,
        old_record: serde_json::to_value(&old).expect("a record serializes"),
    };
    mark(paths, &m).map_err(|e| fail("pull", e))?;

    t.pause_route(id);
    host.step(id, "stop");
    if let Err(e) = t.stop(id) {
        return Err(back_to_old(paths, t, id, fail("stop", e)));
    }
    m.phase = "stopped".into();
    if let Err(e) = mark(paths, &m) {
        return Err(back_to_old(paths, t, id, fail("stop", e)));
    }

    host.step(id, "copy");
    let copy = copies_dir(paths).join(format!("{id}-{}.konakbackup", now()));
    let copied = std::fs::create_dir_all(copies_dir(paths)).map_err(|e| format!("cannot create {}: {e}", copies_dir(paths).display())).and_then(|()| t.copy(id, &copy));
    if let Err(e) = copied {
        return Err(back_to_old(paths, t, id, fail("copy", e)));
    }
    m.phase = "copied".into();
    m.copy = Some(copy.clone());
    if let Err(e) = mark(paths, &m) {
        let _ = std::fs::remove_file(&copy);
        return Err(back_to_old(paths, t, id, fail("copy", e)));
    }

    for d in &plan {
        host.step(id, &format!("render:{}", d.revision));
        if let Err(e) = t.render(d, &app.name, app.claimed) {
            return Err(roll_back(paths, host, t, &m, fail(render_step(&e), e)));
        }
        m.steps_done.push(d.revision);
        m.phase = "rendered".into();
        if let Err(e) = mark(paths, &m) {
            return Err(roll_back(paths, host, t, &m, fail("render", e)));
        }
        crate::log(paths, &format!("update {id}: revision {} is up and healthy", d.revision));
    }

    host.step(id, "commit");
    m.phase = "commit".into();
    let last = plan.last().expect("a chain has a step");
    // The record is what every later render reads: an update whose record cannot be saved is undone.
    if let Err(e) = mark(paths, &m).and_then(|()| records::save(paths, &records::from_catalog(last).keeping(paths, &old))) {
        // Back to a phase the next start rolls back, should this rollback fail too: a commit
        // mark would be finished as a success.
        m.phase = "rendered".into();
        let _ = mark(paths, &m);
        return Err(roll_back(paths, host, t, &m, fail("commit", e)));
    }
    record_last_update(paths, id, old.revision, req.to, &copy);
    t.resume_route(id);
    unmark(paths);
    crate::log(paths, &format!("update {id}: {:?} -> {} done; copy kept at {}", old.revision, req.to, copy.display()));
    prune_copies(paths, now());
    host.step(id, "done");
    Ok(Outcome { id: id.to_string(), from: old.revision, to: req.to, copy })
}

/// Before the copy exists: the app's own containers start again and the route resumes. When the
/// start fails the route stays paused and the operation record stays, so the next start tries again.
fn back_to_old(paths: &Paths, t: &dyn UpdateTarget, id: &str, failed: Failed) -> Failed {
    let started = t.start_old(id);
    crate::log(paths, &format!("update {id} failed at {}: {}; the old app was started again: {started:?}", failed.step, failed.reason));
    match started {
        Ok(()) => {
            t.resume_route(id);
            unmark(paths);
            failed
        }
        // A step of its own, so the panel can say the app is offline without a copy to come back from.
        Err(e) => Failed { step: "restart_old", reason: format!("{} failed: {}; starting the old app failed: {e}", failed.step, failed.reason) },
    }
}

/// Why the copy before an update failed. An app whose state holds a link, socket or fifo cannot be
/// copied whole (a backup leaves those out, and its restore, the update's rollback, would bring the
/// app back without them): `update_copy_not_files: <first such entry>`, so the panel says why.
fn copy_error(f: &crate::backup::Failed) -> String {
    match f.error.split("; ").find_map(|n| n.strip_suffix(crate::backup::NOT_FILE_NOTE)) {
        Some(entry) => format!("update_copy_not_files: {entry}"),
        None => format!("copy failed at {}: {}", f.step, f.error),
    }
}

/// The install record before the update, written back when the record file holds another.
fn put_back_record(paths: &Paths, id: &str, old: &serde_json::Value) {
    let Ok(old) = records::decode(old.clone()) else {
        return crate::log(paths, &format!("update {id}: the old install record in the operation record is unreadable"));
    };
    if matches!(records::load(paths, id), Ok(Loaded::Known(r)) if r == old) {
        return;
    }
    if let Err(e) = records::save(paths, &old) {
        crate::log(paths, &format!("update {id}: the old install record could not be written back: {e}"));
    }
}

/// After the copy: the app comes back from it (data, compose, images, record), the route resumes.
/// A rollback that fails keeps the operation record and the route paused (in memory): the next
/// start tries again and resumes the route once it worked.
fn roll_back(paths: &Paths, host: &dyn UpdateHost, t: &dyn UpdateTarget, m: &Inflight, failed: Failed) -> Failed {
    let id = m.id.as_str();
    host.step(id, "rollback");
    crate::log(paths, &format!("update {id} failed at {}: {}; rolling back from the copy", failed.step, failed.reason));
    let copy = m.copy.as_deref().expect("a rollback follows the copy");
    match t.restore_copy(id, copy) {
        Ok(()) => {
            put_back_record(paths, id, &m.old_record);
            unmark(paths);
            t.resume_route(id);
            crate::log(paths, &format!("update {id}: rolled back to {:?}", m.from));
            failed
        }
        // Nothing changed, but the app's data is in the new containers now: the route stays
        // closed and the next start tries again; the panel is told why.
        Err(NotRestored::Refused(code)) => {
            crate::log(paths, &format!("update {id}: ROLLBACK REFUSED ({code}); nothing was changed, the route stays closed, the copy stays at {} and the next start tries again", copy.display()));
            Failed { step: "rollback", reason: code }
        }
        Err(e) => {
            crate::log(paths, &format!("update {id}: ROLLBACK FAILED, the app may be broken; its route stays closed, the copy stays at {} and the next start tries again: {e}", copy.display()));
            Failed { step: "rollback", reason: format!("{}: {}; rollback failed: {e}", failed.step, failed.reason) }
        }
    }
}

// ---- Undo, copy retention, skip ---------------------------------------------------------------------

fn unavailable() -> Failed {
    fail("check", "undo_unavailable")
}

fn expired(last: &LastUpdate, now: u64) -> bool {
    now.saturating_sub(last.unix) > UNDO_DAYS * DAY
}

/// A copy named in `state.json`, as a path in `update-copies`; a name with a directory part is not one.
fn copy_path(paths: &Paths, name: &str) -> Option<PathBuf> {
    (Path::new(name).file_name().is_some_and(|n| n == name)).then(|| copies_dir(paths).join(name))
}

fn remove_copy(paths: &Paths, name: &str) {
    let Some(p) = copy_path(paths, name) else { return };
    if let Err(e) = std::fs::remove_file(&p) {
        if e.kind() != std::io::ErrorKind::NotFound {
            crate::log(paths, &format!("update: cannot remove {}: {e}", p.display()));
        }
    }
}

/// Keeps the new copy for Undo; the app's previous copy goes (its Undo would rewind past this update).
fn record_last_update(paths: &Paths, id: &str, from: Option<u32>, to: u32, copy: &Path) {
    let Some(name) = copy.file_name().map(|n| n.to_string_lossy().to_string()) else { return };
    let mut previous = None;
    let saved = crate::apps::update_state(paths, |s| {
        if let Some(a) = s.apps.iter_mut().find(|a| a.id == id) {
            if a.skipped_revision.is_some_and(|r| r <= to) {
                a.skipped_revision = None;
            }
            previous = a.last_update.replace(LastUpdate { from, to, unix: now(), copy: name.clone() }).map(|l| l.copy);
        }
    });
    match saved {
        Ok(()) => {
            if let Some(old) = previous.filter(|o| *o != name) {
                remove_copy(paths, &old);
            }
        }
        Err(e) => crate::log(paths, &format!("update {id}: the copy for Undo could not be recorded (it expires with the others): {e}")),
    }
}

/// The time a copy's file name carries (`<id>-<unix>.konakbackup`).
fn copy_time(name: &str) -> Option<u64> {
    name.strip_suffix(".konakbackup")?.rsplit_once('-')?.1.parse().ok()
}

/// The file name of the copy the operation record names, if there is one.
fn pending_copy_name(paths: &Paths) -> Option<String> {
    let m = std::fs::read(inflight_file(paths)).ok().and_then(|b| serde_json::from_slice::<Inflight>(&b).ok())?;
    m.copy?.file_name().map(|n| n.to_string_lossy().to_string())
}

/// Whether `prune_copies` has anything to do: a copy older than `UNDO_DAYS` that no unfinished
/// operation names, by its `last_update` or by its file name. Reads `state.json` and lists the
/// copies folder only; an unreadable `state.json` counts (the prune logs it).
pub fn copies_to_prune(paths: &Paths, now: u64) -> bool {
    let Ok(state) = State::try_load(paths) else { return true };
    let pending = pending_copy_name(paths);
    let lasts: Vec<&LastUpdate> = state.apps.iter().filter_map(|a| a.last_update.as_ref()).collect();
    if lasts.iter().any(|l| expired(l, now) && pending.as_deref() != Some(l.copy.as_str())) {
        return true;
    }
    let Ok(rd) = std::fs::read_dir(copies_dir(paths)) else { return false };
    rd.flatten().map(|e| e.file_name().to_string_lossy().to_string()).any(|name| {
        copy_time(&name).is_some_and(|t| now.saturating_sub(t) > UNDO_DAYS * DAY) && !lasts.iter().any(|l| l.copy == name) && pending.as_deref() != Some(name.as_str())
    })
}

/// Deletes the copies older than `UNDO_DAYS` and clears their apps' `last_update`; run at start
/// and after each update. A copy an unfinished operation still names stays.
pub fn prune_copies(paths: &Paths, now: u64) {
    let state = match State::try_load(paths) {
        Ok(s) => s,
        Err(e) => return crate::log(paths, &format!("update: copies not pruned, state.json unreadable: {e}")),
    };
    // The copy a pending operation (an Undo to retry) names is never pruned, nor its `last_update`.
    let pending = pending_copy_name(paths);
    let prunable = |l: &LastUpdate| expired(l, now) && pending.as_deref() != Some(l.copy.as_str());
    let old: Vec<String> = state.apps.iter().filter_map(|a| a.last_update.as_ref()).filter(|l| prunable(l)).map(|l| l.copy.clone()).collect();
    if !old.is_empty() {
        let cleared = crate::apps::update_state(paths, |s| {
            for a in &mut s.apps {
                if a.last_update.as_ref().is_some_and(prunable) {
                    a.last_update = None;
                }
            }
        });
        match cleared {
            Ok(()) => old.iter().for_each(|c| remove_copy(paths, c)),
            Err(e) => return crate::log(paths, &format!("update: copies not pruned: {e}")),
        }
    }
    // Copies no app names any more (a failed bookkeeping, a removed app) age out by their file name.
    let state = State::load(paths);
    let kept: Vec<&str> = state.apps.iter().filter_map(|a| a.last_update.as_ref()).map(|l| l.copy.as_str()).collect();
    let Ok(rd) = std::fs::read_dir(copies_dir(paths)) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let aged = copy_time(&name).is_some_and(|t| now.saturating_sub(t) > UNDO_DAYS * DAY);
        if aged && e.path().is_file() && !kept.contains(&name.as_str()) && pending.as_deref() != Some(name.as_str()) {
            remove_copy(paths, &name);
            crate::log(paths, &format!("update: removed {name}, older than {UNDO_DAYS} days"));
        }
    }
}

/// What Undo does after the checks; also what the start retries after a crash. The copy goes back
/// (`restore_copy` also saves the old record; written again here when it did not), the app is marked
/// skipped for the revision it left, the copy is deleted and the route resumes. Needs the route
/// paused. An Err leaves the operation record and the closed route for the next start.
fn finish_undo(paths: &Paths, t: &dyn UpdateTarget, m: &Inflight) -> Result<(), NotRestored> {
    let id = m.id.as_str();
    let copy = m.copy.as_deref().ok_or_else(|| NotRestored::Failed("an Undo without a copy".into()))?;
    // Only a record at `undone` says the copy was restored; a missing copy at `undoing` is a broken app.
    if m.phase != "undone" {
        if !copy.is_file() {
            return Err(format!("the copy {} is missing and the app was not restored", copy.display()).into());
        }
        t.restore_copy(id, copy)?;
        put_back_record(paths, id, &m.old_record);
        mark(paths, &Inflight { phase: "undone".into(), ..m.clone() })?;
    }
    crate::apps::update_state(paths, |s| {
        if let Some(a) = s.apps.iter_mut().find(|a| a.id == id) {
            a.skipped_revision = Some(m.to);
            a.last_update = None;
        }
    })
    .map_err(|e| NotRestored::Failed(format!("the Undo could not be recorded in state.json: {e}")))?;
    if let Some(name) = copy.file_name() {
        remove_copy(paths, &name.to_string_lossy());
    }
    unmark(paths);
    t.resume_route(id);
    crate::log(paths, &format!("update {id}: undone, back at revision {:?}", m.from));
    Ok(())
}

/// The install record a copy holds for `id`, and the size of the app's data in it: read with the
/// update key.
fn open_copy(paths: &Paths, id: &str, copy: &Path) -> Result<(InstallRecord, u64), String> {
    let pw = copy_password(paths, copy)?;
    let inspected = crate::backup::inspect(paths, &copy.to_string_lossy(), &pw)?;
    let app = inspected.manifest.apps.into_iter().find(|a| a.id == id).ok_or("the copy does not hold the app")?;
    let value = app.record.ok_or("the copy holds no install record")?;
    Ok((records::decode(value)?, app.size_bytes))
}

/// Puts the app back as it was before its last update, from that update's copy. Refused with
/// `undo_unavailable` (nothing touched) after `UNDO_DAYS`, without the copy or the key, or without
/// the old definition's images in the distro; with `undo_no_space` without room for the restore.
/// A restore refused before it changed anything leaves the app running the new revision, its route
/// open, and returns the refusal's code. Goes through the operation record, so a crash part-way is
/// finished at the next start. Rewinds the app's own data only.
pub fn undo(paths: &Paths, host: &dyn UpdateHost, t: &dyn UpdateTarget, guard: &Guard, id: &str) -> Result<(), Failed> {
    undo_with(paths, host, t, guard, id, now(), &|copy| open_copy(paths, id, copy))
}

/// Reads a copy: its install record for the app and the size of the app's data (`open_copy`).
type OpenCopy<'a> = dyn Fn(&Path) -> Result<(InstallRecord, u64), String> + 'a;

fn undo_with(paths: &Paths, host: &dyn UpdateHost, t: &dyn UpdateTarget, _guard: &Guard, id: &str, now: u64, open: &OpenCopy) -> Result<(), Failed> {
    let _marker = crate::backup::RunMarker::new(paths, "update");
    if inflight_file(paths).is_file() {
        recover_with(paths, host, t, &|i, rev| crate::catalog::definition(i, rev).cloned());
        if inflight_file(paths).is_file() {
            return Err(fail("check", "update_unfinished"));
        }
    }
    host.step(id, "check");
    let state = State::try_load(paths).map_err(|e| fail("check", e))?;
    let app = state.apps.iter().find(|a| a.id == id).ok_or_else(|| fail("check", "update_not_installed"))?;
    let last = app.last_update.clone().filter(|l| !expired(l, now)).ok_or_else(unavailable)?;
    let copy = copy_path(paths, &last.copy).filter(|p| p.is_file()).ok_or_else(unavailable)?;
    let (old, bytes) = open(&copy).map_err(|e| {
        crate::log(paths, &format!("undo {id}: the copy cannot be read: {e}"));
        unavailable()
    })?;
    match t.images_present(&old.definition) {
        Ok(true) => {}
        Ok(false) => {
            crate::log(paths, &format!("undo {id}: the images of revision {:?} are not all in the distro", old.revision));
            return Err(unavailable());
        }
        Err(e) => {
            crate::log(paths, &format!("undo {id}: the images of revision {:?} could not be checked: {e}", old.revision));
            return Err(unavailable());
        }
    }
    // The restore of the copy checks this too, but only after the route is closed.
    match crate::restore::short_of_space(paths, crate::restore::restore_bytes(bytes), &[], &|| t.free_distro(), &|d| t.free_windows(d)) {
        Ok(None) => {}
        Ok(Some(why)) => {
            crate::log(paths, &format!("undo {id}: not enough room to restore the copy ({bytes} bytes): {why}"));
            return Err(fail("check", "undo_no_space"));
        }
        Err(e) => return Err(fail("check", e)),
    }
    // `from` is the revision Undo returns to, `to` the one it leaves.
    let m = Inflight { id: id.to_string(), from: last.from, to: last.to, steps_done: vec![], phase: "undoing".into(), copy: Some(copy), old_record: serde_json::to_value(&old).expect("a record serializes") };
    mark(paths, &m).map_err(|e| fail("check", e))?;
    host.step(id, "undo");
    t.pause_route(id);
    match finish_undo(paths, t, &m) {
        Ok(()) => {}
        // Nothing changed: the app keeps running the new revision, reachable again.
        Err(NotRestored::Refused(code)) => {
            unmark(paths);
            t.resume_route(id);
            crate::log(paths, &format!("undo {id}: refused before anything changed ({code}); the app keeps running revision {}", m.to));
            return Err(fail("undo", if code == "restore_no_space" { "undo_no_space".to_string() } else { code }));
        }
        Err(e) => {
            crate::log(paths, &format!("undo {id}: FAILED, the route stays closed and the next start tries again: {e}"));
            return Err(fail("undo", e.to_string()));
        }
    }
    host.step(id, "done");
    Ok(())
}

/// At start, under the run guard: an update that did not finish is undone (before its commit) or
/// finished (at its commit); the app's route ends resumed. Returns the app's id.
pub fn recover(paths: &Paths, host: &dyn UpdateHost, t: &dyn UpdateTarget) -> Option<String> {
    recover_with(paths, host, t, &|id, rev| crate::catalog::definition(id, rev).cloned())
}

/// The app an unfinished update left behind, if any (what `recover` works on).
pub fn inflight_app(paths: &Paths) -> Option<String> {
    let body = std::fs::read(inflight_file(paths)).ok()?;
    serde_json::from_slice::<serde_json::Value>(&body).ok().and_then(|v| v["id"].as_str().map(String::from))
}

/// The app `id` was removed: an update or Undo of it that did not finish is cancelled, so no later
/// start puts its copy back over a reinstall or a restore. The copy file stays (its path is logged;
/// it ages out with the other copies after `UNDO_DAYS`). The caller resumes the app's route.
/// Returns whether there was one.
pub fn cancel_for_removal(paths: &Paths, id: &str) -> bool {
    if inflight_app(paths).as_deref() != Some(id) {
        return false;
    }
    let copy = std::fs::read(inflight_file(paths)).ok().and_then(|b| serde_json::from_slice::<Inflight>(&b).ok()).and_then(|m| m.copy);
    let kept = copy.map_or("it had no copy".to_string(), |c| format!("its copy is kept at {}", c.display()));
    crate::log(paths, &format!("update {id}: the app was removed, so its unfinished update or Undo is cancelled; {kept}"));
    unmark(paths);
    true
}

/// Why an app is offline after an update or Undo that did not finish, for the panel.
#[derive(Serialize, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Offline {
    /// An update whose rollback is pending: the pre-update copy is kept.
    Update,
    /// An Undo that did not finish: its copy is kept.
    Undo,
    /// The old app did not start again before any copy was made (or the record is unreadable).
    NoCopy,
}

/// The app an unfinished update or Undo left with its route closed, and why. A record at its commit
/// is not one: every step passed and the route was resumed (or is at the next start).
pub fn inflight_offline(paths: &Paths) -> Option<(String, Offline)> {
    let body = std::fs::read(inflight_file(paths)).ok()?;
    let Ok(m) = serde_json::from_slice::<Inflight>(&body) else {
        return inflight_app(paths).map(|id| (id, Offline::NoCopy));
    };
    let cause = match (m.phase.as_str(), &m.copy) {
        ("commit", _) => return None,
        ("undoing" | "undone", _) => Offline::Undo,
        (_, Some(_)) => Offline::Update,
        (_, None) => Offline::NoCopy,
    };
    Some((m.id, cause))
}

/// Partial copies a run that ended mid-copy left in `update-copies`.
fn remove_partial_copies(paths: &Paths) {
    let Ok(rd) = std::fs::read_dir(copies_dir(paths)) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if name.ends_with(".konakbackup.partial") && e.path().is_file() {
            match std::fs::remove_file(e.path()) {
                Ok(()) => crate::log(paths, &format!("update: removed {name}, left by a copy that did not finish")),
                Err(err) => crate::log(paths, &format!("update: cannot remove {name}: {err}")),
            }
        }
    }
}

fn recover_with(paths: &Paths, host: &dyn UpdateHost, t: &dyn UpdateTarget, def_of: &dyn Fn(&str, u32) -> Option<Manifest>) -> Option<String> {
    remove_partial_copies(paths);
    let body = std::fs::read(inflight_file(paths)).ok()?;
    let Ok(m) = serde_json::from_slice::<Inflight>(&body) else {
        crate::log(paths, "update: the record of an unfinished update is unreadable; removed");
        // Its app's route was paused before the services started.
        if let Some(id) = inflight_app(paths) {
            t.resume_route(&id);
        }
        unmark(paths);
        return None;
    };
    let id = m.id.clone();
    host.step(&id, "recover");
    match (m.phase.as_str(), &m.copy) {
        ("commit", _) => {
            // Every step passed: only the record of the last one may be missing.
            let saved = def_of(&id, m.to).ok_or_else(|| format!("revision {} is not in this catalog", m.to)).and_then(|d| {
                // The content folders of the record from before the update stay the app's.
                let rec = records::from_catalog(&d);
                let rec = match records::decode(m.old_record.clone()) {
                    Ok(old) => rec.keeping(paths, &old),
                    Err(e) => {
                        crate::log(paths, &format!("update {id}: the old install record in the operation record is unreadable ({e}); the content folders start from the defaults"));
                        rec
                    }
                };
                records::save(paths, &rec)
            });
            match &saved {
                Ok(()) => {
                    if let Some(copy) = &m.copy {
                        record_last_update(paths, &id, m.from, m.to, copy);
                    }
                    crate::log(paths, &format!("update {id}: an update had reached its commit; the record of revision {} is saved now", m.to));
                }
                Err(e) => crate::log(paths, &format!("update {id}: the record of revision {} could not be saved at start: {e}", m.to)),
            }
            t.resume_route(&id);
            // A save that failed is tried again at the next start; a missing definition never comes back.
            if saved.is_ok() || def_of(&id, m.to).is_none() {
                unmark(paths);
            }
        }
        // An Undo that did not finish: its copy goes back again (or, when the copy is already gone,
        // only the bookkeeping is finished).
        ("undoing" | "undone", Some(_)) => {
            t.pause_route(&id);
            match finish_undo(paths, t, &m) {
                Ok(()) => crate::log(paths, &format!("update {id}: an unfinished Undo was finished")),
                Err(e) => crate::log(paths, &format!("update {id}: AN UNFINISHED UNDO FAILED; its route stays closed and the next start tries again: {e}")),
            }
        }
        // No copy to restore from: the app may be half restored, so the route stays closed and the
        // record stays for a person to look at.
        ("undoing" | "undone", None) => {
            t.pause_route(&id);
            crate::log(paths, &format!("update {id}: an unfinished Undo names no copy; its route stays closed"));
        }
        ("copied" | "rendered", Some(copy)) => {
            t.pause_route(&id);
            match t.restore_copy(&id, copy) {
                Ok(()) => {
                    put_back_record(paths, &id, &m.old_record);
                    unmark(paths);
                    t.resume_route(&id);
                    crate::log(paths, &format!("update {id}: an unfinished update was rolled back from {}", copy.display()));
                }
                Err(e) => crate::log(paths, &format!("update {id}: ROLLBACK OF AN UNFINISHED UPDATE FAILED; its route stays closed and the next start tries again: {e}")),
            }
        }
        // Before the copy the app's data was never changed: its old containers start again.
        _ => {
            t.pause_route(&id);
            let started = t.start_old(&id);
            crate::log(paths, &format!("update {id}: an unfinished update (phase {}) left the app as it was; started again: {started:?}", m.phase));
            if started.is_ok() {
                t.resume_route(&id);
                unmark(paths);
            }
        }
    }
    Some(id)
}

// ---- In Konak's distro ------------------------------------------------------------------------

/// The update's side in Konak's distro: the backup engine for the copy, the restore engine for the
/// rollback (under the guard the update holds), and the supervisor for the route.
pub struct DistroUpdateTarget<'a>(pub &'a Paths, pub Arc<Supervisor>, pub &'a Guard);

const PULL_SH: &str = r#"set -euo pipefail
for ref in "$@"; do
  [[ "$ref" =~ ^[A-Za-z0-9][A-Za-z0-9._/:@-]*$ ]] || { echo "bad image reference: $ref" >&2; exit 2; }
  podman pull -q "$ref" </dev/null >/dev/null
done
echo pulled
"#;

const FREE_SH: &str = "set -euo pipefail\ndf -B1 --output=avail /var/lib/konak </dev/null | tail -n 1\n";

/// The copy's busy set is the update's: the app is held by the operation that runs the update.
struct CopyHost;

impl crate::backup::Host for CopyHost {
    fn progress(&self, _p: &crate::backup::Progress) {}
    fn try_busy(&self, _id: &str) -> bool {
        true
    }
    fn release(&self, _id: &str, _result: &Result<(), String>) {}
}

struct RollbackHost<'a>(&'a Arc<Supervisor>);

impl crate::restore::Host for RollbackHost<'_> {
    fn progress(&self, _p: &crate::restore::Progress) {}
    fn try_busy(&self, _id: &str) -> bool {
        true
    }
    fn release(&self, _id: &str, _result: &Result<(), String>) {}
    fn apps_changed(&self) {
        self.0.tick();
    }
    fn ca_changed(&self) {
        self.0.restart_web();
    }
}

/// The password a restore of `copy` needs: the update key it was made with.
fn copy_password(paths: &Paths, copy: &Path) -> Result<String, String> {
    match update_key(paths, false) {
        Ok(Some(k)) => Ok(k.expose_secret().to_string()),
        Ok(None) => Err(format!("no update key to open {}", copy.display())),
        Err(e) => Err(format!("{e}; {} cannot be opened", copy.display())),
    }
}

const IMAGES_SH: &str = r#"set -euo pipefail
for ref in "$@"; do
  [[ "$ref" =~ ^[A-Za-z0-9][A-Za-z0-9._/:@-]*$ ]] || { echo "bad image reference: $ref" >&2; exit 2; }
  podman image exists "$ref" </dev/null || { echo missing; exit 0; }
done
echo present
"#;

/// Per-app codes a restore gives an app it refused before touching it (`restore::refusals`,
/// `Walk::begin`); `backup_damaged` is not one (it is also a failure part-way).
const REFUSED_APP: [&str; 8] = ["restore_app_not_in_backup", "restore_app_newer", "restore_record_newer", "restore_update_konak_first", "restore_record_not_trusted", "record_newer", "record_unreadable", "unknown_app"];

/// What a restore of the copy of `id` came to. Refused: failed at its check step (except
/// `restore_aside_exists`, an earlier restore's turn that could not be put right), or the app
/// listed as refused (among them a copy whose record cannot be trusted, `restore_record_not_trusted`:
/// no other definition is rendered over the app in its place).
fn copy_restored(id: &str, result: Result<crate::restore::Summary, crate::restore::Failed>) -> Result<(), NotRestored> {
    match result {
        Err(f) if f.step == crate::restore::CHECK && f.error != "restore_aside_exists" => Err(NotRestored::Refused(f.error)),
        Err(f) => Err(NotRestored::Failed(format!("restore failed at {}: {}", f.step, f.error))),
        Ok(s) => {
            if let Some(f) = s.failed.iter().find(|f| f.id == id && REFUSED_APP.contains(&f.error.as_str())) {
                return Err(NotRestored::Refused(f.error.clone()));
            }
            if s.failed.is_empty() && s.restored.iter().any(|r| r.id == id) {
                Ok(())
            } else {
                Err(NotRestored::Failed(format!("the copy was not restored: {}", serde_json::to_string(&s.failed).unwrap_or_default())))
            }
        }
    }
}

impl UpdateTarget for DistroUpdateTarget<'_> {
    fn pull(&self, def: &Manifest) -> Result<(), String> {
        let mut refs = crate::catalog::compose_image_refs(&def.compose);
        refs.sort();
        refs.dedup();
        if refs.is_empty() {
            return Ok(());
        }
        let args: Vec<&str> = refs.iter().map(String::as_str).collect();
        let out = shell::distro_script(&self.0.distro, PULL_SH, &args);
        crate::log(self.0, &format!("update {}: pull of revision {}: {}", def.id, def.revision, shell::tail(&out.text, 2)));
        out.ok.then_some(()).ok_or_else(|| format!("pull of {} revision {} failed: {}", def.id, def.revision, shell::tail(&out.text, 4)))
    }
    fn pause_route(&self, id: &str) {
        self.1.pause_route(id);
        self.1.tick();
    }
    fn resume_route(&self, id: &str) {
        // A web-port re-render skipped the app while its update held it: rendered now, before its
        // route opens again.
        crate::apps::rerender_postponed(self.0, id);
        self.1.resume_route(id);
        self.1.tick();
    }
    fn stop(&self, id: &str) -> Result<(), String> {
        crate::backup::Apps::stop(&crate::backup::DistroApps(self.0), id)
    }
    fn start_old(&self, id: &str) -> Result<(), String> {
        crate::apps::compose_start(self.0, id, "up -d --remove-orphans", "start")
    }
    fn copy(&self, id: &str, dest: &Path) -> Result<(), String> {
        let (Some(dir), Some(name)) = (dest.parent(), dest.file_name()) else { return Err(format!("bad copy path {}", dest.display())) };
        let spec = crate::backup::CopySpec {
            dir: dir.to_path_buf(),
            file_name: name.to_string_lossy().to_string(),
            passphrase: copy_passphrase(self.0)?,
            apps: vec![id.to_string()],
            // The app's state only: its user files stay where they are through an update.
            libraries: vec![],
            content: vec![],
            log_n: crate::backup_format::SCRYPT_LOG_N,
        };
        crate::backup::write(self.0, &CopyHost, &crate::backup::DistroApps(self.0), &spec).map(|_| ()).map_err(|f| copy_error(&f))
    }
    fn render(&self, def: &Manifest, name: &str, claimed: bool) -> Result<(), String> {
        crate::apps::run_install(self.0, def, name, claimed, None, crate::services::render_ports(self.0)?, true)
    }
    fn restore_copy(&self, id: &str, copy: &Path) -> Result<(), NotRestored> {
        let password = copy_password(self.0, copy).map_err(|e| {
            crate::log(self.0, &format!("update {id}: {e}"));
            NotRestored::Refused(NO_KEY.into())
        })?;
        let req = crate::restore::Request {
            path: copy.to_string_lossy().to_string(),
            password,
            apps: vec![id.to_string()],
            replace: vec![id.to_string()],
            for_update: true,
            ..crate::restore::Request::default()
        };
        copy_restored(id, crate::restore::run(self.0, &RollbackHost(&self.1), &crate::restore::DistroTarget(self.0), self.2, &req))
    }
    fn free_windows(&self, dir: &Path) -> Result<u64, String> {
        crate::backup::free_space(dir)
    }
    fn free_distro(&self) -> Result<u64, String> {
        let out = shell::distro_script(&self.0.distro, FREE_SH, &[]);
        let text = out.text.trim();
        if !out.ok {
            return Err(format!("cannot read the distro's free space: {}", shell::tail(text, 2)));
        }
        text.lines().last().and_then(|l| l.trim().parse().ok()).ok_or_else(|| format!("cannot read the distro's free space: {text}"))
    }
    fn app_bytes(&self, id: &str) -> Result<u64, String> {
        let sizes = crate::backup::Apps::sizes(&crate::backup::DistroApps(self.0), &[id])?;
        Ok(sizes.iter().map(|a| a.folder + a.volumes.iter().map(|v| v.bytes).sum::<u64>()).sum())
    }
    fn images_present(&self, def: &Manifest) -> Result<bool, String> {
        let mut refs = crate::catalog::compose_image_refs(&def.compose);
        refs.sort();
        refs.dedup();
        let args: Vec<&str> = refs.iter().map(String::as_str).collect();
        let out = shell::distro_script(&self.0.distro, IMAGES_SH, &args);
        if !out.ok {
            return Err(format!("cannot check the images: {}", shell::tail(&out.text, 3)));
        }
        Ok(out.text.trim().lines().last() == Some("present"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::cell::RefCell;

    /// A target without a distro: records every call; `fail` names the calls that fail
    /// (`pull 2`, `stop`, `copy`, `render 3`, `restore`).
    struct Fake {
        calls: RefCell<Vec<String>>,
        fail: Vec<String>,
        free_windows: u64,
        free_distro: u64,
        app_bytes: u64,
        /// `restore_copy` runs a restore's own `RunMarker` in this home, then records the op the
        /// marker file names afterwards (`marker <op>`).
        nest: Option<Paths>,
        /// `render` of the last step writes a record of a newer format here, so the commit's save fails.
        spoil_record: Option<Paths>,
        /// `images_present` answers false.
        images_missing: bool,
        /// `restore_copy` is refused with this code, nothing changed.
        refuse_restore: Option<&'static str>,
        /// What `free_distro` answers once an image was pulled.
        after_pull_distro: Option<u64>,
        /// `resume_route` first records the phase the operation record in this home holds (`phase <p>`).
        watch_phase: Option<Paths>,
    }

    impl Fake {
        fn new() -> Self {
            Fake { calls: RefCell::new(vec![]), fail: vec![], free_windows: 100 << 30, free_distro: 100 << 30, app_bytes: 1 << 30, nest: None, spoil_record: None, images_missing: false, refuse_restore: None, after_pull_distro: None, watch_phase: None }
        }
        fn failing(what: &[&str]) -> Self {
            Fake { fail: what.iter().map(|s| s.to_string()).collect(), ..Fake::new() }
        }
        fn call(&self, c: String) -> Result<(), String> {
            let failed = self.fail.contains(&c);
            self.calls.borrow_mut().push(c.clone());
            if failed { Err(format!("{c} failed")) } else { Ok(()) }
        }
        fn calls(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
    }

    impl UpdateTarget for Fake {
        fn pull(&self, def: &Manifest) -> Result<(), String> {
            self.call(format!("pull {}", def.revision))
        }
        fn pause_route(&self, id: &str) {
            let _ = self.call(format!("pause {id}"));
        }
        fn resume_route(&self, id: &str) {
            if let Some(p) = &self.watch_phase {
                let phase = std::fs::read(inflight_file(p)).ok().and_then(|b| serde_json::from_slice::<Inflight>(&b).ok()).map_or("none".to_string(), |m| m.phase);
                self.calls.borrow_mut().push(format!("phase {phase}"));
            }
            let _ = self.call(format!("resume {id}"));
        }
        fn stop(&self, _id: &str) -> Result<(), String> {
            self.call("stop".into())
        }
        fn start_old(&self, _id: &str) -> Result<(), String> {
            self.call("start_old".into())
        }
        fn copy(&self, _id: &str, dest: &Path) -> Result<(), String> {
            self.call("copy".into())?;
            std::fs::write(dest, b"copy").map_err(|e| e.to_string())
        }
        fn render(&self, def: &Manifest, name: &str, claimed: bool) -> Result<(), String> {
            assert_eq!((name, claimed), ("films", true));
            if let Some(p) = &self.spoil_record {
                std::fs::write(records::path(p, ID).unwrap(), br#"{"format":99,"definition":{"port":17150,"health_path":"/"}}"#).unwrap();
            }
            self.call(format!("render {}", def.revision))
        }
        fn restore_copy(&self, _id: &str, copy: &Path) -> Result<(), NotRestored> {
            assert!(copy.is_file(), "the copy that was written");
            if let Some(p) = &self.nest {
                drop(crate::backup::RunMarker::new(p, "restore"));
                let op = std::fs::read(p.home.join("op-running.json")).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()).map(|v| v["op"].as_str().unwrap_or_default().to_string());
                self.calls.borrow_mut().push(format!("marker {}", op.unwrap_or_default()));
            }
            if let Some(code) = self.refuse_restore {
                self.calls.borrow_mut().push("restore".into());
                return Err(NotRestored::Refused(code.into()));
            }
            self.call("restore".into()).map_err(NotRestored::Failed)
        }
        fn free_windows(&self, _dir: &Path) -> Result<u64, String> {
            Ok(self.free_windows)
        }
        fn free_distro(&self) -> Result<u64, String> {
            let pulled = self.calls.borrow().iter().any(|c| c.starts_with("pull "));
            Ok(self.after_pull_distro.filter(|_| pulled).unwrap_or(self.free_distro))
        }
        fn app_bytes(&self, _id: &str) -> Result<u64, String> {
            Ok(self.app_bytes)
        }
        fn images_present(&self, _def: &Manifest) -> Result<bool, String> {
            self.calls.borrow_mut().push("images".into());
            Ok(!self.images_missing)
        }
    }

    struct Steps(RefCell<Vec<String>>);

    impl UpdateHost for Steps {
        fn step(&self, _id: &str, step: &str) {
            self.0.borrow_mut().push(step.to_string());
        }
    }

    const ID: &str = "jellyfin";

    fn def(revision: u32, from: Option<u32>, breaking: bool) -> Manifest {
        let mut m = crate::catalog::get(ID).unwrap().clone();
        m.revision = revision;
        m.from = from;
        m.breaking = breaking;
        // A content entry, whose folder an update must keep.
        m.storage.insert("FILES".into(), crate::catalog::Storage::Content { owner: 1000, mode: "0770".into() });
        m
    }

    /// Revisions 1 -> 2 -> 3, with 3 breaking.
    fn chain() -> Vec<Manifest> {
        vec![def(1, None, false), def(2, Some(1), false), def(3, Some(2), true)]
    }

    /// A set-up Konak with the app installed at revision 1 and a backup password.
    fn konak(tag: &str) -> Paths {
        let paths = crate::settings::tests::temp_paths(&format!("update-{tag}"));
        let mut st = State::default();
        st.done = true;
        st.apps = vec![InstalledApp { id: ID.into(), name: "films".into(), installed_unix: 1, claimed: true, stopped: false, last_update: None, skipped_revision: None }];
        st.save(&paths);
        records::save(&paths, &records::from_catalog(&chain()[0])).unwrap();
        settings::set_password(&paths, None, "a long enough secret").unwrap();
        paths
    }

    /// From revision 1, the record `konak` saves.
    fn req(to: u32, accepted: &[u32]) -> UpdateRequest {
        UpdateRequest { id: ID.into(), to, accepted_breaking: accepted.to_vec(), expected_from: Some(1) }
    }

    fn go(paths: &Paths, t: &Fake, r: &UpdateRequest) -> Result<Outcome, Failed> {
        let defs = chain();
        let refs: Vec<&Manifest> = defs.iter().collect();
        let guard = crate::backup::tests::test_guard();
        let host = Steps(RefCell::new(vec![]));
        run_with(paths, &host, t, &guard, r, &refs)
    }

    fn revision(paths: &Paths) -> Option<u32> {
        match records::load(paths, ID).unwrap() {
            Loaded::Known(r) => r.revision,
            other => panic!("{other:?}"),
        }
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// The record an update commits, at once or at the next start, keeps the app's content folders.
    #[test]
    fn an_update_keeps_the_content_folders() {
        let folders: std::collections::BTreeMap<String, String> = [("FILES".to_string(), r"D:\Films".to_string())].into_iter().collect();
        let with_folders = || {
            let mut rec = records::from_catalog(&chain()[0]);
            rec.storage_paths = folders.clone();
            rec
        };
        let paths = konak("keeps-folders");
        records::save(&paths, &with_folders()).unwrap();
        let r = go(&paths, &Fake::new(), &req(3, &[3]));
        let after = records::load(&paths, ID);
        // At the next start, from the operation record's old record (the file may hold either).
        let paths2 = konak("keeps-folders-recover");
        let defs = chain();
        let def_of = |_: &str, rev: u32| defs.iter().find(|d| d.revision == rev).cloned();
        let old = serde_json::to_value(with_folders()).unwrap();
        let m = Inflight { id: ID.into(), from: Some(1), to: 3, steps_done: vec![], phase: "commit".into(), copy: None, old_record: old };
        settings::write_atomic(&inflight_file(&paths2), &serde_json::to_vec(&m).unwrap()).unwrap();
        recover_with(&paths2, &Quiet, &Fake::new(), &def_of);
        let recovered = records::load(&paths2, ID);
        let _ = std::fs::remove_dir_all(&paths.home);
        let _ = std::fs::remove_dir_all(&paths2.home);
        assert!(r.is_ok(), "{r:?}");
        let Ok(Loaded::Known(after)) = after else { panic!("{after:?}") };
        assert_eq!((after.revision, &after.storage_paths), (Some(3), &folders));
        let Ok(Loaded::Known(recovered)) = recovered else { panic!("{recovered:?}") };
        assert_eq!((recovered.revision, &recovered.storage_paths), (Some(3), &folders));
    }

    #[test]
    fn happy_path_order() {
        let paths = konak("happy");
        let t = Fake::new();
        let r = go(&paths, &t, &req(3, &[3]));
        let (rev, inflight) = (revision(&paths), inflight_file(&paths).exists());
        let copy_left = r.as_ref().map(|o| o.copy.is_file()).unwrap_or(false);
        let in_copies = r.as_ref().map(|o| o.copy.starts_with(copies_dir(&paths))).unwrap_or(false);
        let _ = std::fs::remove_dir_all(&paths.home);
        let o = r.unwrap();
        assert_eq!(t.calls(), s(&["pull 2", "pull 3", "pause jellyfin", "stop", "copy", "render 2", "render 3", "resume jellyfin"]));
        assert_eq!((o.id.as_str(), o.from, o.to), (ID, Some(1), 3));
        assert!(copy_left && in_copies, "the copy is kept in update-copies");
        assert!(o.copy.file_name().unwrap().to_string_lossy().starts_with("jellyfin-") && o.copy.to_string_lossy().ends_with(".konakbackup"));
        assert_eq!(rev, Some(3), "the last step's record is saved");
        assert!(!inflight, "the operation record is gone");
    }

    /// The run marks its commit before the record is saved, so a crash between them is finished at
    /// the next start, never rolled back over a saved record.
    #[test]
    fn the_run_marks_its_commit_before_the_route_resumes() {
        let paths = konak("commit-mark");
        let t = Fake { watch_phase: Some(paths.clone()), ..Fake::new() };
        let r = go(&paths, &t, &req(3, &[3]));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(t.calls().iter().rev().take(2).cloned().collect::<Vec<_>>(), s(&["resume jellyfin", "phase commit"]));
    }

    #[test]
    fn pull_failure_never_stops_the_app() {
        let paths = konak("pull");
        let t = Fake::failing(&["pull 3"]);
        let r = go(&paths, &t, &req(3, &[3]));
        let (rev, inflight) = (revision(&paths), inflight_file(&paths).exists());
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.unwrap_err().step, "pull");
        assert_eq!(t.calls(), s(&["pull 2", "pull 3"]), "nothing else touched");
        assert_eq!((rev, inflight), (Some(1), false));
    }

    /// A copy that left out an entry of the app's state that is not a file or folder fails with a
    /// code and that entry; any other copy failure keeps its text.
    #[test]
    fn a_copy_without_every_entry_fails_with_a_code() {
        let f = |error: &str| crate::backup::Failed { step: "app", app: Some("forgejo".into()), error: error.into() };
        let notes = format!("apps/forgejo/data/current{n}; apps/forgejo/run/x.sock{n}", n = crate::backup::NOT_FILE_NOTE);
        assert_eq!(copy_error(&f(&notes)), "update_copy_not_files: apps/forgejo/data/current");
        assert_eq!(copy_error(&f("apps/forgejo (left out: busy)")), "copy failed at app: apps/forgejo (left out: busy)");
    }

    #[test]
    fn copy_failure_restarts_old_app() {
        let paths = konak("copy");
        let t = Fake::failing(&["copy"]);
        let r = go(&paths, &t, &req(3, &[3]));
        let (rev, inflight) = (revision(&paths), inflight_file(&paths).exists());
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.unwrap_err().step, "copy");
        assert_eq!(t.calls(), s(&["pull 2", "pull 3", "pause jellyfin", "stop", "copy", "start_old", "resume jellyfin"]));
        assert_eq!((rev, inflight), (Some(1), false));
    }

    #[test]
    fn health_failure_rolls_back_from_copy() {
        let paths = konak("health");
        let t = Fake::failing(&["render 2"]);
        let r = go(&paths, &t, &req(2, &[]));
        let (rev, inflight) = (revision(&paths), inflight_file(&paths).exists());
        let _ = std::fs::remove_dir_all(&paths.home);
        let f = r.unwrap_err();
        assert!(f.reason.contains("render 2 failed"), "{f:?}");
        assert_eq!(t.calls(), s(&["pull 2", "pause jellyfin", "stop", "copy", "render 2", "restore", "resume jellyfin"]));
        assert_eq!((rev, inflight), (Some(1), false), "the old record, no operation record");
    }

    #[test]
    fn probe_timeout_rolls_back() {
        let paths = konak("probe");
        let mut t = Fake::new();
        // What app-install.sh says when the migration probe never passes.
        t.fail = s(&["render 2"]);
        let r = run_failing_with(&paths, &t, "jellyfin migration probe did not pass within 300 seconds");
        let rev = revision(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.unwrap_err().step, "migrate");
        assert_eq!(t.calls().last().map(String::as_str), Some("resume jellyfin"));
        assert!(t.calls().contains(&"restore".to_string()));
        assert_eq!(rev, Some(1));
    }

    /// A run whose failing render says `why`.
    fn run_failing_with(paths: &Paths, t: &Fake, why: &'static str) -> Result<Outcome, Failed> {
        struct Saying<'a>(&'a Fake, &'static str);
        impl UpdateTarget for Saying<'_> {
            fn pull(&self, d: &Manifest) -> Result<(), String> { self.0.pull(d) }
            fn pause_route(&self, id: &str) { self.0.pause_route(id) }
            fn resume_route(&self, id: &str) { self.0.resume_route(id) }
            fn stop(&self, id: &str) -> Result<(), String> { self.0.stop(id) }
            fn start_old(&self, id: &str) -> Result<(), String> { self.0.start_old(id) }
            fn copy(&self, id: &str, dest: &Path) -> Result<(), String> { self.0.copy(id, dest) }
            fn render(&self, d: &Manifest, n: &str, c: bool) -> Result<(), String> { self.0.render(d, n, c).map_err(|_| self.1.to_string()) }
            fn restore_copy(&self, id: &str, copy: &Path) -> Result<(), NotRestored> { self.0.restore_copy(id, copy) }
            fn free_windows(&self, dir: &Path) -> Result<u64, String> { self.0.free_windows(dir) }
            fn free_distro(&self) -> Result<u64, String> { self.0.free_distro() }
            fn app_bytes(&self, id: &str) -> Result<u64, String> { self.0.app_bytes(id) }
            fn images_present(&self, d: &Manifest) -> Result<bool, String> { self.0.images_present(d) }
        }
        let defs = chain();
        let refs: Vec<&Manifest> = defs.iter().collect();
        let guard = crate::backup::tests::test_guard();
        run_with(paths, &Quiet, &Saying(t, why), &guard, &req(2, &[]), &refs)
    }

    #[test]
    fn chain_failure_at_second_step_rolls_back_whole_chain() {
        let paths = konak("chain");
        let t = Fake::failing(&["render 3"]);
        let r = go(&paths, &t, &req(3, &[3]));
        let (rev, inflight) = (revision(&paths), inflight_file(&paths).exists());
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(r.is_err());
        assert_eq!(t.calls(), s(&["pull 2", "pull 3", "pause jellyfin", "stop", "copy", "render 2", "render 3", "restore", "resume jellyfin"]));
        assert_eq!((rev, inflight), (Some(1), false), "back at revision 1, not 2");
    }

    #[test]
    fn rollback_failure_is_reported_and_the_route_stays_closed() {
        let paths = konak("rollback");
        let t = Fake::failing(&["render 2", "restore"]);
        let r = go(&paths, &t, &req(2, &[]));
        let inflight = inflight_file(&paths).exists();
        let offline = inflight_offline(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(offline, Some(("jellyfin".into(), Offline::Update)), "the copy is kept");
        let f = r.unwrap_err();
        assert_eq!(f.step, "rollback");
        assert!(f.reason.contains("render 2 failed") && f.reason.contains("restore failed"), "{f:?}");
        assert_eq!(t.calls().last().map(String::as_str), Some("restore"), "the route stays closed");
        assert!(!t.calls().contains(&"resume jellyfin".to_string()));
        assert!(inflight, "kept, so the next start tries the rollback again");
    }

    #[test]
    fn a_failed_start_of_the_old_app_keeps_the_route_closed() {
        let paths = konak("start-old-fail");
        let t = Fake::failing(&["copy", "start_old"]);
        let r = go(&paths, &t, &req(2, &[]));
        let inflight = inflight_file(&paths).exists();
        let offline = inflight_offline(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        let f = r.unwrap_err();
        assert_eq!(f.step, "restart_old");
        assert!(f.reason.starts_with("copy failed") && f.reason.contains("starting the old app failed"), "{f:?}");
        assert_eq!(offline, Some(("jellyfin".into(), Offline::NoCopy)));
        assert_eq!(t.calls(), s(&["pull 2", "pause jellyfin", "stop", "copy", "start_old"]));
        assert!(inflight, "the next start tries again");
    }

    #[test]
    fn a_commit_that_fails_and_cannot_roll_back_is_not_finished_later() {
        let paths = konak("commit-fail");
        let t = Fake { fail: s(&["restore"]), spoil_record: Some(paths.clone()), ..Fake::new() };
        let r = go(&paths, &t, &req(2, &[]));
        let phase = std::fs::read(inflight_file(&paths)).ok().and_then(|b| serde_json::from_slice::<Inflight>(&b).ok()).map(|m| m.phase);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.unwrap_err().step, "rollback");
        assert_eq!(phase.as_deref(), Some("rendered"), "the next start rolls it back, never commits it");
    }

    #[test]
    fn the_update_marker_survives_a_rollback() {
        let paths = konak("marker");
        let t = Fake { fail: s(&["render 2"]), nest: Some(paths.clone()), ..Fake::new() };
        let r = go(&paths, &t, &req(2, &[]));
        let after = paths.home.join("op-running.json").exists();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(r.is_err());
        assert!(t.calls().contains(&"marker update".to_string()), "{:?}", t.calls());
        assert!(!after, "gone once the update ends");
    }

    #[test]
    fn breaking_step_not_accepted_is_refused_before_anything() {
        let paths = konak("breaking");
        let t = Fake::new();
        let r = go(&paths, &t, &req(3, &[]));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.unwrap_err(), fail("check", "update_breaking_not_accepted"));
        assert!(t.calls().is_empty());
    }

    #[test]
    fn a_target_the_path_does_not_reach_is_refused() {
        let paths = konak("target");
        let t = Fake::new();
        let r = go(&paths, &t, &req(4, &[3]));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.unwrap_err(), fail("check", "update_target_unknown"));
        assert!(t.calls().is_empty());
    }

    #[test]
    fn a_stopped_app_is_refused() {
        let paths = konak("stopped");
        let mut st = State::load(&paths);
        st.apps[0].stopped = true;
        st.save(&paths);
        let t = Fake::new();
        let r = go(&paths, &t, &req(2, &[]));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.unwrap_err(), fail("check", "update_app_stopped"));
        assert!(t.calls().is_empty());
    }

    /// The record moved since the person confirmed the update (another update, a restore): nothing runs.
    #[test]
    fn a_record_that_changed_since_the_confirmation_is_refused() {
        let paths = konak("changed");
        let t = Fake::new();
        let moved = go(&paths, &t, &UpdateRequest { expected_from: Some(2), ..req(3, &[3]) });
        let unknown = go(&paths, &t, &UpdateRequest { expected_from: None, ..req(3, &[3]) });
        let rev = revision(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(moved.unwrap_err(), fail("check", "update_changed"));
        assert_eq!(unknown.unwrap_err(), fail("check", "update_changed"));
        assert!(t.calls().is_empty());
        assert_eq!(rev, Some(1));
    }

    #[test]
    fn update_refused_while_locked() {
        let guard = crate::backup::tests::test_guard();
        let second = Guard::acquire("update").err();
        drop(guard);
        assert_eq!(second.as_deref(), Some("backup_running"), "the reason the lock is held");
    }

    const GIB: u64 = 1 << 30;
    /// What the rollback's restore keeps free beyond the data (`restore::short_of_space`).
    const RESTORE_MARGIN: u64 = GIB + crate::backup::SPACE_MARGIN;

    /// Before the pull, room for the rollback's restore of the copy (twice the app + 1 GiB in the
    /// distro: `restore::restore_bytes`; on the VHDX's Windows volume twice the app + 1 GiB + 64 MiB),
    /// the copy itself (about the app's size, on
    /// the Konak home's volume, here the same one) and an allowance for the images not pulled yet.
    #[test]
    fn no_space_refused_before_anything() {
        let paths = konak("space");
        let app = GIB;
        let need_distro = 2 * app + IMAGE_ALLOWANCE + GIB;
        let need_windows = 2 * app + IMAGE_ALLOWANCE + RESTORE_MARGIN + app;
        let t = Fake { free_windows: need_windows - 1, ..Fake::new() };
        let win = go(&paths, &t, &req(2, &[]));
        let win_calls = t.calls();
        let t2 = Fake { free_distro: need_distro - 1, ..Fake::new() };
        let distro = go(&paths, &t2, &req(2, &[]));
        let t3 = Fake { free_windows: need_windows, free_distro: need_distro, ..Fake::new() };
        let enough = go(&paths, &t3, &req(2, &[]));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(win.unwrap_err(), fail("preflight", "update_no_space"));
        assert_eq!(distro.unwrap_err(), fail("preflight", "update_no_space"));
        assert!(win_calls.is_empty() && t2.calls().is_empty(), "nothing pulled or stopped");
        assert!(enough.is_ok(), "exactly enough is enough: {enough:?}");
    }

    /// After the pull the images are in: the copy and the rollback's restore must still fit, or the
    /// update stops there, the app still running and nothing marked.
    #[test]
    fn no_space_after_the_pull_is_refused_before_the_stop() {
        let paths = konak("space-after-pull");
        let t = Fake { after_pull_distro: Some(2 * GIB + GIB - 1), ..Fake::new() };
        let r = go(&paths, &t, &req(2, &[]));
        let (rev, inflight) = (revision(&paths), inflight_file(&paths).exists());
        let t2 = Fake { after_pull_distro: Some(2 * GIB + GIB), ..Fake::new() };
        let enough = go(&paths, &t2, &req(2, &[]));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.unwrap_err(), fail("preflight", "update_no_space"));
        assert_eq!(t.calls(), s(&["pull 2"]), "the app was never stopped");
        assert_eq!((rev, inflight), (Some(1), false));
        assert!(enough.is_ok(), "{enough:?}");
    }

    #[test]
    fn no_install_key_refused_before_anything() {
        let paths = konak("no-install-key");
        // A key file that does not unprotect: the copy would carry no own proof. Never replaced.
        std::fs::write(paths.home.join("install-key.dpapi"), b"not a dpapi blob").unwrap();
        let t = Fake::new();
        let r = go(&paths, &t, &req(2, &[]));
        let kept = std::fs::read(paths.home.join("install-key.dpapi")).unwrap();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.unwrap_err(), fail("check", "update_no_install_key"));
        assert!(t.calls().is_empty());
        assert_eq!(kept, b"not a dpapi blob");
    }

    /// A rollback whose restore was refused before it changed anything: the data is in the new
    /// containers, so the route stays closed and the record stays for the next start, and the
    /// refusal's code is the failure's reason (what the panel shows).
    #[test]
    fn a_refused_rollback_keeps_the_route_closed_and_says_why() {
        let paths = konak("rollback-refused");
        let t = Fake { fail: s(&["render 2"]), refuse_restore: Some("restore_no_space"), ..Fake::new() };
        let r = go(&paths, &t, &req(2, &[]));
        let (inflight, offline) = (inflight_file(&paths).exists(), inflight_offline(&paths));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.unwrap_err(), fail("rollback", "restore_no_space"));
        assert!(!t.calls().contains(&"resume jellyfin".to_string()), "{:?}", t.calls());
        assert!(inflight);
        assert_eq!(offline, Some((ID.into(), Offline::Update)));
    }

    #[test]
    fn copy_restored_tells_a_refusal_from_a_failure() {
        use crate::restore::{AppFailure, Failed as RF, Restored, Summary, CHECK};
        let refused = |e: &str| AppFailure { id: ID.into(), error: e.into(), detail: None, log: None };
        let restored = Restored { id: ID.into(), name: "films".into(), renamed_from: None };
        assert_eq!(copy_restored(ID, Err(RF { step: CHECK, error: "restore_no_space".into() })), Err(NotRestored::Refused("restore_no_space".into())));
        // An earlier restore's turn that could not be put right: the app may not be as it was.
        assert!(matches!(copy_restored(ID, Err(RF { step: CHECK, error: "restore_aside_exists".into() })), Err(NotRestored::Failed(_))));
        assert!(matches!(copy_restored(ID, Err(RF { step: "restore_verify", error: "backup_damaged".into() })), Err(NotRestored::Failed(_))));
        let s = |failed: Vec<AppFailure>, restored: Vec<Restored>, notes: Vec<&'static str>| Ok(Summary { failed, restored, notes, ..Summary::default() });
        assert_eq!(copy_restored(ID, s(vec![refused("record_unreadable")], vec![], vec![])), Err(NotRestored::Refused("record_unreadable".into())));
        assert!(matches!(copy_restored(ID, s(vec![refused("restore_app_unhealthy")], vec![], vec![])), Err(NotRestored::Failed(_))));
        assert!(matches!(copy_restored(ID, s(vec![refused("backup_damaged")], vec![], vec![])), Err(NotRestored::Failed(_))));
        // A copy whose record cannot be trusted is refused before the app is touched.
        assert_eq!(copy_restored(ID, s(vec![refused("restore_record_not_trusted")], vec![], vec![])), Err(NotRestored::Refused("restore_record_not_trusted".into())));
        assert_eq!(copy_restored(ID, s(vec![], vec![restored], vec!["restore_volume_missing"])), Ok(()));
    }

    #[test]
    fn no_copy_key_refused_before_anything() {
        let paths = crate::settings::tests::temp_paths("update-nokey");
        let mut st = State::default();
        st.done = true;
        st.apps = vec![InstalledApp { id: ID.into(), name: "films".into(), installed_unix: 1, claimed: true, stopped: false, last_update: None, skipped_revision: None }];
        st.save(&paths);
        records::save(&paths, &records::from_catalog(&chain()[0])).unwrap();
        // No backup password, and a key file that does not unprotect: never replaced.
        std::fs::write(update_key_file(&paths), b"not a dpapi blob").unwrap();
        let t = Fake::new();
        let r = go(&paths, &t, &req(2, &[]));
        let kept = std::fs::read(update_key_file(&paths)).unwrap();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.unwrap_err(), fail("check", "update_no_copy_key"));
        assert!(t.calls().is_empty());
        assert_eq!(kept, b"not a dpapi blob");
    }

    #[test]
    fn the_copy_key_is_always_the_update_key() {
        let paths = crate::settings::tests::temp_paths("update-key");
        let a = copy_passphrase(&paths).unwrap();
        let b = copy_passphrase(&paths).unwrap();
        let blob = std::fs::read(update_key_file(&paths)).unwrap();
        settings::set_password(&paths, None, "a long enough secret").unwrap();
        let c = copy_passphrase(&paths).unwrap();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(a.expose_secret(), b.expose_secret());
        assert_eq!(a.expose_secret().len(), 64);
        assert!(!blob.windows(64).any(|w| w == a.expose_secret().as_bytes()), "kept protected");
        assert_eq!(c.expose_secret(), a.expose_secret(), "never the backup password, so changing it cannot break Undo");
    }

    /// Makers racing for the first update key all end with the one key stored (create-new).
    #[test]
    fn racing_makers_of_the_update_key_get_one_key() {
        let paths = crate::settings::tests::temp_paths("update-key-race");
        std::fs::create_dir_all(&paths.home).unwrap();
        let start = std::sync::Barrier::new(8);
        let keys: Vec<String> = std::thread::scope(|s| {
            let makers: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| {
                        start.wait();
                        copy_passphrase(&paths).unwrap().expose_secret().to_string()
                    })
                })
                .collect();
            makers.into_iter().map(|m| m.join().unwrap()).collect()
        });
        let stored = copy_passphrase(&paths).unwrap().expose_secret().to_string();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(keys.iter().all(|k| *k == stored), "every maker got the stored key");
    }

    fn mark_phase(paths: &Paths, phase: &str, copy: bool) {
        let copy = copy.then(|| {
            std::fs::create_dir_all(copies_dir(paths)).unwrap();
            let p = copies_dir(paths).join("jellyfin-1.konakbackup");
            std::fs::write(&p, b"copy").unwrap();
            p
        });
        let old = serde_json::to_value(records::from_catalog(&chain()[0])).unwrap();
        let m = Inflight { id: ID.into(), from: Some(1), to: 3, steps_done: vec![], phase: phase.into(), copy, old_record: old };
        settings::write_atomic(&inflight_file(paths), &serde_json::to_vec(&m).unwrap()).unwrap();
    }

    /// A record at its commit is not offline (every step passed); before it, an update with a copy,
    /// one without, and an Undo each tell their own cause.
    #[test]
    fn inflight_offline_tells_each_phase() {
        let paths = konak("offline-phases");
        let mut got = vec![];
        for (phase, copy) in [("commit", true), ("commit", false), ("rendered", true), ("pulled", false), ("undoing", true), ("undone", false)] {
            mark_phase(&paths, phase, copy);
            got.push(inflight_offline(&paths));
        }
        let _ = std::fs::remove_dir_all(&paths.home);
        let off = |c| Some((ID.to_string(), c));
        assert_eq!(got, [None, None, off(Offline::Update), off(Offline::NoCopy), off(Offline::Undo), off(Offline::Undo)]);
    }

    /// At start, a commit whose record cannot be saved keeps its operation record (the next start
    /// saves it) and opens the route (every step passed); once the save works it is finished.
    #[test]
    fn a_commit_whose_record_save_fails_at_start_is_retried() {
        let defs = chain();
        let def_of = |_: &str, rev: u32| defs.iter().find(|d| d.revision == rev).cloned();
        let paths = konak("commit-retry");
        mark_phase(&paths, "commit", true);
        let file = records::path(&paths, ID).unwrap();
        let good = std::fs::read(&file).unwrap();
        std::fs::write(&file, br#"{"format":99,"definition":{"port":17150,"health_path":"/"}}"#).unwrap();
        let t = Fake::new();
        recover_with(&paths, &Quiet, &t, &def_of);
        let kept = inflight_file(&paths).exists();
        std::fs::write(&file, &good).unwrap();
        let t2 = Fake::new();
        recover_with(&paths, &Quiet, &t2, &def_of);
        let (left, rev) = (inflight_file(&paths).exists(), revision(&paths));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(kept, "a failed save is tried again at the next start");
        assert_eq!(t.calls(), s(&["resume jellyfin"]));
        assert!(!left);
        assert_eq!(rev, Some(3));
    }

    #[test]
    fn crash_at_each_step_recovers() {
        let defs = chain();
        let def_of = |_: &str, rev: u32| defs.iter().find(|d| d.revision == rev).cloned();
        let cases: [(&str, bool, &[&str], Option<u32>); 5] = [
            ("pulled", false, &["pause jellyfin", "start_old", "resume jellyfin"], Some(1)),
            ("stopped", false, &["pause jellyfin", "start_old", "resume jellyfin"], Some(1)),
            ("copied", true, &["pause jellyfin", "restore", "resume jellyfin"], Some(1)),
            ("rendered", true, &["pause jellyfin", "restore", "resume jellyfin"], Some(1)),
            ("commit", true, &["resume jellyfin"], Some(3)),
        ];
        for (phase, copy, want, rev) in cases {
            let paths = konak(&format!("recover-{phase}"));
            mark_phase(&paths, phase, copy);
            let t = Fake::new();
            let got = recover_with(&paths, &Quiet, &t, &def_of);
            let (left, now_rev) = (inflight_file(&paths).exists(), revision(&paths));
            let _ = std::fs::remove_dir_all(&paths.home);
            assert_eq!(got.as_deref(), Some(ID), "{phase}");
            assert_eq!(t.calls(), s(want), "{phase}");
            assert_eq!(now_rev, rev, "{phase}");
            assert!(!left, "{phase}: the operation record is gone");
        }
        // Nothing to recover.
        let paths = konak("recover-none");
        let t = Fake::new();
        let got = recover_with(&paths, &Quiet, &t, &def_of);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(got, None);
        assert!(t.calls().is_empty());
    }

    #[test]
    fn a_failed_rollback_at_start_keeps_the_record_and_keeps_the_route_closed() {
        let paths = konak("recover-fail");
        mark_phase(&paths, "rendered", true);
        let t = Fake::failing(&["restore"]);
        let got = recover_with(&paths, &Quiet, &t, &|_, _| None);
        let left = inflight_file(&paths).exists();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(got.as_deref(), Some(ID));
        assert_eq!(t.calls(), s(&["pause jellyfin", "restore"]), "the route stays closed until a rollback works");
        assert!(left, "the next start tries again");
        // Before the copy: a start of the old app that fails keeps the route closed too.
        let paths = konak("recover-start-fail");
        mark_phase(&paths, "stopped", false);
        let t = Fake::failing(&["start_old"]);
        recover_with(&paths, &Quiet, &t, &|_, _| None);
        let left = inflight_file(&paths).exists();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(t.calls(), s(&["pause jellyfin", "start_old"]));
        assert!(left);
    }

    #[test]
    fn recover_removes_partial_copies() {
        let paths = konak("partials");
        std::fs::create_dir_all(copies_dir(&paths)).unwrap();
        std::fs::write(copies_dir(&paths).join("jellyfin-5.konakbackup.partial"), b"half").unwrap();
        std::fs::write(copies_dir(&paths).join("jellyfin-4.konakbackup"), b"copy").unwrap();
        recover_with(&paths, &Quiet, &Fake::new(), &|_, _| None);
        let mut left: Vec<String> = std::fs::read_dir(copies_dir(&paths)).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
        left.sort();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(left, ["jellyfin-4.konakbackup"]);
    }

    #[test]
    fn another_apps_unfinished_commit_is_finished_from_the_catalog() {
        let paths = konak("other-commit");
        let other = crate::catalog::get("forgejo").unwrap();
        let old = serde_json::to_value(records::from_catalog(other)).unwrap();
        let m = Inflight { id: "forgejo".into(), from: None, to: other.revision, steps_done: vec![other.revision], phase: "commit".into(), copy: None, old_record: old };
        settings::write_atomic(&inflight_file(&paths), &serde_json::to_vec(&m).unwrap()).unwrap();
        let t = Fake::new();
        let r = go(&paths, &t, &req(2, &[]));
        let saved = records::load(&paths, "forgejo").unwrap();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(t.calls()[0], "resume forgejo");
        assert!(matches!(saved, Loaded::Known(rec) if rec.revision == Some(other.revision)), "the other app's record is saved");
    }

    #[test]
    fn an_unfinished_update_is_recovered_before_a_new_one() {
        let paths = konak("unfinished");
        mark_phase(&paths, "stopped", false);
        let t = Fake::new();
        let r = go(&paths, &t, &req(2, &[]));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(&t.calls()[..3], s(&["pause jellyfin", "start_old", "resume jellyfin"]));
    }

    // ---- Undo, copy retention, skip -----------------------------------------------------------------

    fn old_record() -> InstallRecord {
        records::from_catalog(&chain()[0])
    }

    fn undo_go(paths: &Paths, t: &Fake, now: u64, open: &OpenCopy) -> Result<(), Failed> {
        let guard = crate::backup::tests::test_guard();
        undo_with(paths, &Quiet, t, &guard, ID, now, open)
    }

    fn app_state(paths: &Paths) -> InstalledApp {
        State::load(paths).apps.into_iter().find(|a| a.id == ID).unwrap()
    }

    /// A Konak whose app was updated 1 -> 3; returns the paths and the time of the update.
    fn updated(tag: &str) -> (Paths, u64) {
        let paths = konak(tag);
        go(&paths, &Fake::new(), &req(3, &[3])).unwrap();
        let unix = app_state(&paths).last_update.expect("the update is kept for Undo").unix;
        (paths, unix)
    }

    #[test]
    fn a_commit_keeps_the_copy_for_undo_and_drops_the_previous_one() {
        let paths = konak("last-update");
        std::fs::create_dir_all(copies_dir(&paths)).unwrap();
        let previous = copies_dir(&paths).join("jellyfin-1.konakbackup");
        std::fs::write(&previous, b"old").unwrap();
        crate::apps::update_state(&paths, |s| s.apps[0].last_update = Some(LastUpdate { from: None, to: 1, unix: 1, copy: "jellyfin-1.konakbackup".into() })).unwrap();
        let o = go(&paths, &Fake::new(), &req(3, &[3])).unwrap();
        let last = app_state(&paths).last_update;
        let (old_left, new_left) = (previous.is_file(), o.copy.is_file());
        let _ = std::fs::remove_dir_all(&paths.home);
        let last = last.unwrap();
        assert_eq!((last.from, last.to), (Some(1), 3));
        assert_eq!(Some(last.copy.as_str()), o.copy.file_name().and_then(|n| n.to_str()));
        assert!(!old_left, "an older copy would rewind past this update");
        assert!(new_left);
    }

    #[test]
    fn undo_restores_copy_and_marks_skip() {
        let (paths, unix) = updated("undo");
        let copy = copies_dir(&paths).join(app_state(&paths).last_update.unwrap().copy);
        let t = Fake::new();
        let r = undo_go(&paths, &t, unix + 60, &|_| Ok((old_record(), GIB)));
        let (app, rec, inflight, copy_left) = (app_state(&paths), records::load(&paths, ID).unwrap(), inflight_file(&paths).exists(), copy.exists());
        let _ = std::fs::remove_dir_all(&paths.home);
        r.unwrap();
        assert_eq!(&t.calls()[..], s(&["images", "pause jellyfin", "restore", "resume jellyfin"]));
        assert_eq!(rec, Loaded::Known(old_record()), "the record from before the update");
        assert_eq!((app.skipped_revision, app.last_update), (Some(3), None));
        assert!(!copy_left && !inflight);
    }

    #[test]
    fn undo_refuses_without_copy_or_images() {
        // No update kept for Undo at all.
        let paths = konak("undo-none");
        let t = Fake::new();
        let none = undo_go(&paths, &t, 10, &|_| Ok((old_record(), GIB)));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(none.unwrap_err(), fail("check", "undo_unavailable"));
        assert!(t.calls().is_empty());

        let cases: [(&str, Fake, bool, bool); 3] = [
            ("copy gone", Fake::new(), true, false),
            ("images missing", Fake { images_missing: true, ..Fake::new() }, false, false),
            ("copy unreadable", Fake::new(), false, true),
        ];
        for (what, t, delete_copy, unreadable) in cases {
            let (paths, unix) = updated(&format!("undo-refused-{}", what.replace(' ', "-")));
            let name = app_state(&paths).last_update.unwrap().copy;
            if delete_copy {
                std::fs::remove_file(copies_dir(&paths).join(&name)).unwrap();
            }
            let before = t.calls().len();
            let r = undo_go(&paths, &t, unix + 1, &|_| if unreadable { Err("wrong key".into()) } else { Ok((old_record(), GIB)) });
            let (app, rec, inflight) = (app_state(&paths), records::load(&paths, ID).unwrap(), inflight_file(&paths).exists());
            let _ = std::fs::remove_dir_all(&paths.home);
            assert_eq!(r.unwrap_err(), fail("check", "undo_unavailable"), "{what}");
            let touched: Vec<String> = t.calls()[before..].iter().filter(|c| *c != "images").cloned().collect();
            assert!(touched.is_empty(), "{what}: nothing touched, {touched:?}");
            assert_eq!(t.calls().len() - before, usize::from(what == "images missing"), "{what}: the images are checked only after the copy opens");
            assert!(app.last_update.is_some() && app.skipped_revision.is_none() && !inflight, "{what}");
            assert!(matches!(rec, Loaded::Known(r) if r.revision == Some(3)), "{what}");
        }
    }

    #[test]
    fn undo_after_7_days_unavailable() {
        let (paths, unix) = updated("undo-late");
        let t = Fake::new();
        let late = undo_go(&paths, &t, unix + UNDO_DAYS * DAY + 1, &|_| Ok((old_record(), GIB)));
        assert!(t.calls().is_empty());
        let on_time = undo_go(&paths, &t, unix + UNDO_DAYS * DAY, &|_| Ok((old_record(), GIB)));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(late.unwrap_err(), fail("check", "undo_unavailable"));
        assert!(on_time.is_ok(), "the last second of the window still counts: {on_time:?}");
    }

    #[test]
    fn prune_copies_keeps_recent() {
        let paths = konak("prune");
        let dir = copies_dir(&paths);
        std::fs::create_dir_all(&dir).unwrap();
        let now = 100 * DAY;
        let old_t = now - UNDO_DAYS * DAY - 1;
        let write = |n: &str| std::fs::write(dir.join(n), b"c").unwrap();
        let (tracked_old, tracked_new) = (format!("jellyfin-{old_t}.konakbackup"), format!("jellyfin-{}.konakbackup", now - 60));
        let (orphan_old, orphan_new, pending_old) = (format!("forgejo-{old_t}.konakbackup"), format!("forgejo-{}.konakbackup", now - 60), format!("nextcloud-{old_t}.konakbackup"));
        for n in [&tracked_old, &tracked_new, &orphan_old, &orphan_new, &pending_old] {
            write(n);
        }
        write("notes.txt");
        crate::apps::update_state(&paths, |s| {
            s.apps[0].last_update = Some(LastUpdate { from: Some(1), to: 2, unix: old_t, copy: tracked_old.clone() });
            s.apps.push(InstalledApp { id: "forgejo".into(), name: "git".into(), installed_unix: 1, claimed: true, stopped: false, last_update: Some(LastUpdate { from: None, to: 2, unix: now - 60, copy: tracked_new.clone() }), skipped_revision: None });
        })
        .unwrap();
        // An unfinished operation's copy stays, however old.
        let m = Inflight { id: "nextcloud".into(), from: None, to: 2, steps_done: vec![], phase: "rendered".into(), copy: Some(dir.join(&pending_old)), old_record: serde_json::Value::Null };
        settings::write_atomic(&inflight_file(&paths), &serde_json::to_vec(&m).unwrap()).unwrap();
        let due = copies_to_prune(&paths, now);
        prune_copies(&paths, now);
        // What is left is recent, or named by the unfinished operation: nothing more to do.
        let due_after = copies_to_prune(&paths, now);
        let st = State::load(&paths);
        let exists = |n: &str| dir.join(n).exists();
        let got = (exists(&tracked_old), exists(&tracked_new), exists(&orphan_old), exists(&orphan_new), exists(&pending_old), exists("notes.txt"));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(got, (false, true, false, true, true, true));
        assert_eq!((due, due_after), (true, false));
        assert!(st.apps[0].last_update.is_none(), "cleared with its copy");
        assert!(st.apps[1].last_update.is_some(), "the recent one stays");
    }

    /// Undo checks the room its restore needs before it closes the route: nothing touched.
    #[test]
    fn undo_without_room_is_refused_before_anything() {
        let (paths, unix) = updated("undo-space");
        let t = Fake { free_distro: 2 * GIB + GIB - 1, ..Fake::new() };
        let r = undo_go(&paths, &t, unix + 1, &|_| Ok((old_record(), GIB)));
        let (app, rec, inflight) = (app_state(&paths), records::load(&paths, ID).unwrap(), inflight_file(&paths).exists());
        let t2 = Fake { free_distro: 2 * GIB + GIB, free_windows: 2 * GIB + RESTORE_MARGIN, ..Fake::new() };
        let enough = undo_go(&paths, &t2, unix + 1, &|_| Ok((old_record(), GIB)));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.unwrap_err(), fail("check", "undo_no_space"));
        assert_eq!(t.calls(), s(&["images"]), "the route never closed");
        assert!(app.last_update.is_some() && app.skipped_revision.is_none() && !inflight);
        assert!(matches!(rec, Loaded::Known(r) if r.revision == Some(3)));
        assert!(enough.is_ok(), "exactly enough is enough: {enough:?}");
    }

    /// A restore refused before it changed anything (a per-app refusal, or room that went away):
    /// the app keeps running the new revision, its route opens again, and the code is returned.
    #[test]
    fn a_refused_undo_reopens_the_route_and_leaves_the_app_as_it_is() {
        let (paths, unix) = updated("undo-refused-restore");
        let t = Fake { refuse_restore: Some("record_unreadable"), ..Fake::new() };
        let r = undo_go(&paths, &t, unix + 1, &|_| Ok((old_record(), GIB)));
        let (app, rec, inflight, offline) = (app_state(&paths), records::load(&paths, ID).unwrap(), inflight_file(&paths).exists(), inflight_offline(&paths));
        let t2 = Fake { refuse_restore: Some("restore_no_space"), ..Fake::new() };
        let space = undo_go(&paths, &t2, unix + 1, &|_| Ok((old_record(), GIB)));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.unwrap_err(), fail("undo", "record_unreadable"));
        assert_eq!(t.calls(), s(&["images", "pause jellyfin", "restore", "resume jellyfin"]));
        assert!(!inflight && offline.is_none(), "no unfinished Undo is left");
        assert!(app.last_update.is_some() && app.skipped_revision.is_none(), "still undoable later");
        assert!(matches!(rec, Loaded::Known(r) if r.revision == Some(3)));
        assert_eq!(space.unwrap_err(), fail("undo", "undo_no_space"));
    }

    #[test]
    fn a_failed_undo_keeps_everything_and_the_route_closed() {
        let (paths, unix) = updated("undo-fail");
        let t = Fake::failing(&["restore"]);
        let r = undo_go(&paths, &t, unix + 1, &|_| Ok((old_record(), GIB)));
        let (app, phase) = (app_state(&paths), std::fs::read(inflight_file(&paths)).ok().and_then(|b| serde_json::from_slice::<Inflight>(&b).ok()).map(|m| m.phase));
        let copy_left = copies_dir(&paths).join(app.last_update.as_ref().unwrap().copy.as_str()).is_file();
        let offline = inflight_offline(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.unwrap_err().step, "undo");
        assert_eq!(offline, Some((ID.into(), Offline::Undo)));
        assert_eq!(&t.calls()[..], s(&["images", "pause jellyfin", "restore"]));
        assert_eq!(phase.as_deref(), Some("undoing"), "the next start retries");
        assert!(copy_left && app.skipped_revision.is_none());
    }

    #[test]
    fn a_crash_mid_undo_is_finished_at_start() {
        // Before the restore finished: it is retried, then everything else follows.
        let (paths, _) = updated("undo-crash");
        let last = app_state(&paths).last_update.unwrap();
        let m = Inflight { id: ID.into(), from: Some(1), to: 3, steps_done: vec![], phase: "undoing".into(), copy: Some(copies_dir(&paths).join(&last.copy)), old_record: serde_json::to_value(old_record()).unwrap() };
        settings::write_atomic(&inflight_file(&paths), &serde_json::to_vec(&m).unwrap()).unwrap();
        let t = Fake::new();
        let got = recover_with(&paths, &Quiet, &t, &|_, _| None);
        let (app, rec, left) = (app_state(&paths), records::load(&paths, ID).unwrap(), inflight_file(&paths).exists());
        assert_eq!(got.as_deref(), Some(ID));
        assert_eq!(&t.calls()[..], s(&["pause jellyfin", "restore", "resume jellyfin"]));
        assert_eq!(rec, Loaded::Known(old_record()));
        assert_eq!((app.skipped_revision, app.last_update, left), (Some(3), None, false));
        // After the copy was deleted but before the record was removed: nothing is restored again.
        let undone = Inflight { phase: "undone".into(), ..m.clone() };
        settings::write_atomic(&inflight_file(&paths), &serde_json::to_vec(&undone).unwrap()).unwrap();
        let t = Fake::new();
        recover_with(&paths, &Quiet, &t, &|_, _| None);
        let left = inflight_file(&paths).exists();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(&t.calls()[..], s(&["pause jellyfin", "resume jellyfin"]));
        assert!(!left);
    }

    #[test]
    fn a_failed_undo_survives_the_window_and_never_reopens_the_route() {
        let (paths, unix) = updated("undo-window");
        let name = app_state(&paths).last_update.unwrap().copy;
        let copy = copies_dir(&paths).join(&name);
        let t = Fake::failing(&["restore"]);
        undo_go(&paths, &t, unix + 1, &|_| Ok((old_record(), GIB))).unwrap_err();
        // The window ends while the retry keeps failing: nothing is pruned.
        let late = unix + UNDO_DAYS * DAY + 10;
        prune_copies(&paths, late);
        let t2 = Fake::failing(&["restore"]);
        recover_with(&paths, &Quiet, &t2, &|_, _| None);
        prune_copies(&paths, late + 1);
        let (app, left, copy_left) = (app_state(&paths), inflight_file(&paths).exists(), copy.is_file());
        let t3 = Fake::new();
        recover_with(&paths, &Quiet, &t3, &|_, _| None);
        let done = (inflight_file(&paths).exists(), app_state(&paths).skipped_revision);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(left && copy_left && app.last_update.is_some(), "the pending Undo keeps its copy and record");
        assert_eq!(t2.calls(), s(&["pause jellyfin", "restore"]), "route stays closed");
        assert_eq!(t3.calls(), s(&["pause jellyfin", "restore", "resume jellyfin"]));
        assert_eq!(done, (false, Some(3)));
    }

    #[test]
    fn a_missing_copy_is_not_read_as_restored() {
        let (paths, _) = updated("undo-nocopy");
        let last = app_state(&paths).last_update.unwrap();
        let path = copies_dir(&paths).join(&last.copy);
        let m = Inflight { id: ID.into(), from: Some(1), to: 3, steps_done: vec![], phase: "undoing".into(), copy: Some(path.clone()), old_record: serde_json::to_value(old_record()).unwrap() };
        settings::write_atomic(&inflight_file(&paths), &serde_json::to_vec(&m).unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
        let t = Fake::new();
        recover_with(&paths, &Quiet, &t, &|_, _| None);
        let (left, app) = (inflight_file(&paths).exists(), app_state(&paths));
        // A record without any copy keeps the route closed too.
        let bare = Inflight { copy: None, ..m.clone() };
        settings::write_atomic(&inflight_file(&paths), &serde_json::to_vec(&bare).unwrap()).unwrap();
        let t2 = Fake::new();
        recover_with(&paths, &Quiet, &t2, &|_, _| None);
        let left2 = inflight_file(&paths).exists();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(t.calls(), s(&["pause jellyfin"]));
        assert!(left && app.skipped_revision.is_none() && app.last_update.is_some());
        assert_eq!(t2.calls(), s(&["pause jellyfin"]));
        assert!(left2);
    }

    #[test]
    fn a_failed_state_save_keeps_the_undo_record() {
        let (paths, _) = updated("undo-state");
        let last = app_state(&paths).last_update.unwrap();
        let path = copies_dir(&paths).join(&last.copy);
        let m = Inflight { id: ID.into(), from: Some(1), to: 3, steps_done: vec![], phase: "undone".into(), copy: Some(path.clone()), old_record: serde_json::to_value(old_record()).unwrap() };
        settings::write_atomic(&inflight_file(&paths), &serde_json::to_vec(&m).unwrap()).unwrap();
        // A state.json that cannot be read makes the bookkeeping fail.
        let state_file = paths.home.join("state.json");
        let good = std::fs::read(&state_file).unwrap();
        std::fs::write(&state_file, b"not json").unwrap();
        let t = Fake::new();
        recover_with(&paths, &Quiet, &t, &|_, _| None);
        let (left, copy_left) = (inflight_file(&paths).exists(), path.is_file());
        std::fs::write(&state_file, good).unwrap();
        let t2 = Fake::new();
        recover_with(&paths, &Quiet, &t2, &|_, _| None);
        let (left2, app) = (inflight_file(&paths).exists(), app_state(&paths));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(left && copy_left, "kept for a retry");
        assert_eq!(t.calls(), s(&["pause jellyfin"]));
        assert_eq!(t2.calls(), s(&["pause jellyfin", "resume jellyfin"]), "undone: no second restore");
        assert!(!left2 && app.skipped_revision == Some(3));
    }

    #[test]
    fn an_update_clears_an_older_skip() {
        let paths = konak("skip-clear");
        crate::apps::update_state(&paths, |s| s.apps[0].skipped_revision = Some(2)).unwrap();
        go(&paths, &Fake::new(), &req(3, &[3])).unwrap();
        let skip = app_state(&paths).skipped_revision;
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(skip, None);
    }
}
