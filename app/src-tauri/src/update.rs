//! The update engine: moves one installed app along its chain of catalog definitions
//! (`updates::path`) to a newer revision, with a read-only snapshot of the app's state first, a
//! rewind to that snapshot when any step fails, and a recovery at the next start when Konak ended
//! mid-update.
//!
//! Order of a run (one chain = one snapshot):
//! 1. check: the request against `updates::path` (every breaking step accepted);
//! 2. preflight: room in the distro for the new images;
//! 3. pull: every image of every definition in the chain, while the app keeps running; then the
//!    room is checked again with the images in;
//! 4. the app's route is paused, the app stopped, and its state subvolume snapshotted
//!    (`update-<unix>`; content and library folders are not part of it);
//! 5. each step: rendered from its definition, started, health-checked and its migration probe
//!    passed (app-install.sh, within `health_timeout_s`);
//! 6. commit: the last step's install record is saved, the route resumed, the snapshot kept.
//!
//! A failure after the snapshot rewinds the app to it (`UpdateTarget::rewind`: the state reverted,
//! the old record written back and rendered, its `after_state_rewind` run) and drops the snapshot;
//! a failed snapshot starts the old app again. The route resumes once the app is back, and stays
//! closed (until the next start retries) when that fails.
//! `update-inflight.json` records the phase at each change, so `recover` can finish or undo it.

use std::path::PathBuf;
use std::sync::Arc;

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

/// How long an update can be undone, and how long its snapshot is kept.
pub const UNDO_DAYS: u64 = 7;
const DAY: u64 = 24 * 60 * 60;

/// The new images are not measured before the pull: until it is done, this much room is kept for
/// them in the distro. The check after the pull sees the real free space instead.
const IMAGE_ALLOWANCE: u64 = 2 << 30;

/// What the distro keeps free beyond the images: the new revision writes into the app's state
/// while the snapshot holds the old blocks.
const MARGIN: u64 = 1 << 30;

/// The note a rewind gives when the app's `after_state_rewind` failed; the rewind itself is done.
pub const REWIND_HOOK_FAILED: &str = "update_after_state_rewind_failed";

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
    /// The pre-update snapshot's name, kept for Undo.
    pub snapshot: String,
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
    /// A read-only snapshot `name` of the stopped app's state (`apps::snapshot`).
    fn snapshot(&self, id: &str, name: &str) -> Result<(), String>;
    /// Renders the app from `def`, starts it, waits for its health check and migration probe.
    fn render(&self, def: &Manifest, name: &str, claimed: bool) -> Result<(), String>;
    /// Puts the app back as snapshot `name` holds it: the new containers down, the state reverted
    /// (the snapshot stays), `old` written back as the install record and rendered from its
    /// definition, then its `after_state_rewind`. `Ok(Some(REWIND_HOOK_FAILED))` when that hook
    /// failed: the rewind is done all the same.
    fn rewind(&self, id: &str, name: &str, old: &InstallRecord, app_name: &str, claimed: bool) -> Result<Option<&'static str>, String>;
    /// Deletes snapshot `name`; a failure is logged (the snapshot ages out later).
    fn drop_snapshot(&self, id: &str, name: &str);
    /// Bytes free on the distro's disk (`/var/lib/konak`).
    fn free_distro(&self) -> Result<u64, String>;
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
    /// `pulled` | `stopped` | `snapshotted` | `rendered` | `commit`.
    phase: String,
    /// The name of the pre-update snapshot, once it exists.
    snapshot: Option<String>,
    /// The install record before the update, as the record file held it.
    old_record: serde_json::Value,
}

fn inflight_file(paths: &Paths) -> PathBuf {
    paths.home.join("update-inflight.json")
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

/// Room in the distro for `images` bytes of images not pulled yet and `MARGIN` more. The snapshot
/// shares the app's data, and its rewind needs no new room, so the app's size does not count.
/// Checked before the pull and again after it (with the images in), before the app is stopped.
fn preflight(paths: &Paths, t: &dyn UpdateTarget, images: u64) -> Result<(), Failed> {
    let free = t.free_distro().map_err(|e| fail("preflight", e))?;
    let need = images.saturating_add(MARGIN);
    if free < need {
        crate::log(paths, &format!("update: not enough room in the distro: {free} bytes free, {need} needed ({images} kept for images)"));
        return Err(fail("preflight", "update_no_space"));
    }
    Ok(())
}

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
    host.step(id, "preflight");
    preflight(paths, t, IMAGE_ALLOWANCE)?;

    // The app keeps running while the new images come in; a failure here touches nothing.
    host.step(id, "pull");
    for d in &plan {
        t.pull(d).map_err(|e| fail("pull", e))?;
    }
    // The images took their real room now: the margin must still be free.
    preflight(paths, t, 0)?;
    crate::log(paths, &format!("update {id}: {:?} -> {} starting", old.revision, req.to));
    let mut m = Inflight {
        id: id.to_string(),
        from: old.revision,
        to: req.to,
        steps_done: vec![],
        phase: "pulled".into(),
        snapshot: None,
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

    host.step(id, "snapshot");
    let snapshot = crate::apps::snapshot_name("update", now());
    if let Err(e) = t.snapshot(id, &snapshot) {
        return Err(back_to_old(paths, t, id, fail("snapshot", e)));
    }
    m.phase = "snapshotted".into();
    m.snapshot = Some(snapshot.clone());
    if let Err(e) = mark(paths, &m) {
        t.drop_snapshot(id, &snapshot);
        return Err(back_to_old(paths, t, id, fail("snapshot", e)));
    }

    for d in &plan {
        host.step(id, &format!("render:{}", d.revision));
        if let Err(e) = t.render(d, &app.name, app.claimed) {
            return Err(roll_back(paths, host, t, &m, &app, fail(render_step(&e), e)));
        }
        m.steps_done.push(d.revision);
        m.phase = "rendered".into();
        if let Err(e) = mark(paths, &m) {
            return Err(roll_back(paths, host, t, &m, &app, fail("render", e)));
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
        return Err(roll_back(paths, host, t, &m, &app, fail("commit", e)));
    }
    record_last_update(paths, t, id, old.revision, req.to, &snapshot);
    t.resume_route(id);
    unmark(paths);
    crate::log(paths, &format!("update {id}: {:?} -> {} done; snapshot {snapshot} kept", old.revision, req.to));
    prune_copies(paths, now());
    host.step(id, "done");
    Ok(Outcome { id: id.to_string(), from: old.revision, to: req.to, snapshot })
}

/// Before the snapshot exists: the app's own containers start again and the route resumes. When
/// the start fails the route stays paused and the operation record stays, so the next start tries again.
fn back_to_old(paths: &Paths, t: &dyn UpdateTarget, id: &str, failed: Failed) -> Failed {
    let started = t.start_old(id);
    crate::log(paths, &format!("update {id} failed at {}: {}; the old app was started again: {started:?}", failed.step, failed.reason));
    match started {
        Ok(()) => {
            t.resume_route(id);
            unmark(paths);
            failed
        }
        // A step of its own, so the panel can say the app is offline without a snapshot to come back from.
        Err(e) => Failed { step: "restart_old", reason: format!("{} failed: {}; starting the old app failed: {e}", failed.step, failed.reason) },
    }
}

/// The install record before the update, written back when the record file holds another.
fn put_back_record(paths: &Paths, old: &InstallRecord) -> Result<(), String> {
    if matches!(records::load(paths, &old.definition.id), Ok(Loaded::Known(r)) if r == *old) {
        return Ok(());
    }
    records::save(paths, old).map_err(|e| format!("the old install record could not be written back: {e}"))
}

/// The app's name and whether it is claimed, as `state.json` holds them (for a rewind's render).
fn name_of(paths: &Paths, id: &str) -> Result<(String, bool), String> {
    let state = State::try_load(paths)?;
    state.apps.iter().find(|a| a.id == id).map(|a| (a.name.clone(), a.claimed)).ok_or_else(|| format!("{id} is not in state.json"))
}

/// Rewinds app `m.id` to the operation record's snapshot with the record from before the update
/// (`UpdateTarget::rewind`), and makes sure the record file holds that record. The note of a
/// failed `after_state_rewind`, if any.
fn rewind_to(paths: &Paths, t: &dyn UpdateTarget, m: &Inflight, app_name: &str, claimed: bool) -> Result<Option<&'static str>, String> {
    let id = m.id.as_str();
    let snapshot = m.snapshot.as_deref().ok_or("the operation record names no snapshot")?;
    let old = records::decode(m.old_record.clone()).map_err(|e| format!("the old install record in the operation record is unreadable: {e}"))?;
    let note = t.rewind(id, snapshot, &old, app_name, claimed)?;
    put_back_record(paths, &old)?;
    if let Some(n) = note {
        crate::log(paths, &format!("update {id}: rewound to {snapshot}, but its after_state_rewind failed ({n})"));
    }
    Ok(note)
}

/// After the snapshot: the app is rewound to it (state, record, render, hook), the route resumes
/// and the snapshot goes. A rollback that fails keeps the operation record, the snapshot and the
/// route paused (in memory): the next start tries again and resumes the route once it worked.
fn roll_back(paths: &Paths, host: &dyn UpdateHost, t: &dyn UpdateTarget, m: &Inflight, app: &InstalledApp, failed: Failed) -> Failed {
    let id = m.id.as_str();
    host.step(id, "rollback");
    crate::log(paths, &format!("update {id} failed at {}: {}; rewinding to the snapshot", failed.step, failed.reason));
    match rewind_to(paths, t, m, &app.name, app.claimed) {
        Ok(note) => {
            unmark(paths);
            t.resume_route(id);
            // Only a committed update keeps its snapshot (for Undo).
            if let Some(s) = &m.snapshot {
                t.drop_snapshot(id, s);
            }
            crate::log(paths, &format!("update {id}: rolled back to {:?}", m.from));
            match note {
                Some(n) => Failed { reason: format!("{}; {n}", failed.reason), ..failed },
                None => failed,
            }
        }
        Err(e) => {
            crate::log(paths, &format!("update {id}: ROLLBACK FAILED, the app may be broken; its route stays closed, the snapshot stays and the next start tries again: {e}"));
            Failed { step: "rollback", reason: format!("{}: {}; rollback failed: {e}", failed.step, failed.reason) }
        }
    }
}

// ---- Undo, retention, skip ---------------------------------------------------------------------
// Rebuilt on snapshots in the next step: Undo has no record of the old definition yet in
// production (`undo`), and expired snapshots are not deleted yet (`prune_copies`).

fn unavailable() -> Failed {
    fail("check", "undo_unavailable")
}

fn expired(last: &LastUpdate, now: u64) -> bool {
    now.saturating_sub(last.unix) > UNDO_DAYS * DAY
}

/// Keeps the new snapshot for Undo; the app's previous one goes (its Undo would rewind past this update).
fn record_last_update(paths: &Paths, t: &dyn UpdateTarget, id: &str, from: Option<u32>, to: u32, snapshot: &str) {
    let mut previous = None;
    let saved = crate::apps::update_state(paths, |s| {
        if let Some(a) = s.apps.iter_mut().find(|a| a.id == id) {
            if a.skipped_revision.is_some_and(|r| r <= to) {
                a.skipped_revision = None;
            }
            previous = a.last_update.replace(LastUpdate { from, to, unix: now(), copy: snapshot.to_string() }).map(|l| l.copy);
        }
    });
    match saved {
        Ok(()) => {
            if let Some(old) = previous.filter(|o| o != snapshot) {
                t.drop_snapshot(id, &old);
            }
        }
        Err(e) => crate::log(paths, &format!("update {id}: the snapshot for Undo could not be recorded: {e}")),
    }
}

/// The snapshot the operation record names, if there is one.
fn pending_snapshot(paths: &Paths) -> Option<String> {
    let m = std::fs::read(inflight_file(paths)).ok().and_then(|b| serde_json::from_slice::<Inflight>(&b).ok())?;
    m.snapshot
}

/// Whether `prune_copies` has anything to do: an update older than `UNDO_DAYS` that no unfinished
/// operation names. Reads `state.json` only; an unreadable `state.json` counts (the prune logs it).
pub fn copies_to_prune(paths: &Paths, now: u64) -> bool {
    let Ok(state) = State::try_load(paths) else { return true };
    let pending = pending_snapshot(paths);
    state.apps.iter().filter_map(|a| a.last_update.as_ref()).any(|l| expired(l, now) && pending.as_deref() != Some(l.copy.as_str()))
}

/// Clears the `last_update` of updates older than `UNDO_DAYS`; run at start and after each update.
/// One an unfinished operation still names stays.
pub fn prune_copies(paths: &Paths, now: u64) {
    // The snapshot a pending operation (an Undo to retry) names is never pruned, nor its `last_update`.
    let pending = pending_snapshot(paths);
    let prunable = |l: &LastUpdate| expired(l, now) && pending.as_deref() != Some(l.copy.as_str());
    let cleared = crate::apps::update_state(paths, |s| {
        for a in &mut s.apps {
            if a.last_update.as_ref().is_some_and(prunable) {
                a.last_update = None;
            }
        }
    });
    if let Err(e) = cleared {
        crate::log(paths, &format!("update: expired updates not pruned: {e}"));
    }
}

/// What Undo does after the checks; also what the start retries after a crash. The app is rewound
/// to the snapshot (`rewind_to`), marked skipped for the revision it left, the snapshot is deleted
/// and the route resumes. Needs the route paused. An Err leaves the operation record and the closed
/// route for the next start.
fn finish_undo(paths: &Paths, t: &dyn UpdateTarget, m: &Inflight) -> Result<(), String> {
    let id = m.id.as_str();
    let snapshot = m.snapshot.as_deref().ok_or("an Undo without a snapshot")?;
    // Only a record at `undone` says the app was rewound.
    if m.phase != "undone" {
        let (name, claimed) = name_of(paths, id)?;
        rewind_to(paths, t, m, &name, claimed)?;
        mark(paths, &Inflight { phase: "undone".into(), ..m.clone() })?;
    }
    crate::apps::update_state(paths, |s| {
        if let Some(a) = s.apps.iter_mut().find(|a| a.id == id) {
            a.skipped_revision = Some(m.to);
            a.last_update = None;
        }
    })
    .map_err(|e| format!("the Undo could not be recorded in state.json: {e}"))?;
    t.drop_snapshot(id, snapshot);
    unmark(paths);
    t.resume_route(id);
    crate::log(paths, &format!("update {id}: undone, back at revision {:?}", m.from));
    Ok(())
}

/// Puts the app back as it was before its last update, from that update's snapshot. Refused with
/// `undo_unavailable` (nothing touched) after `UNDO_DAYS`, without the record from before the update,
/// or without the old definition's images in the distro. Goes through the operation record, so a
/// crash part-way is finished at the next start. Rewinds the app's own state only.
pub fn undo(paths: &Paths, host: &dyn UpdateHost, t: &dyn UpdateTarget, guard: &Guard, id: &str) -> Result<(), Failed> {
    // The record from before the update is kept with `last_update` in the next step; until then
    // there is none to rewind with.
    undo_with(paths, host, t, guard, id, now(), &|_| Err("the record from before the update is not kept".into()))
}

/// The install record from before the update that snapshot `name` belongs to.
type OpenRecord<'a> = dyn Fn(&str) -> Result<InstallRecord, String> + 'a;

fn undo_with(paths: &Paths, host: &dyn UpdateHost, t: &dyn UpdateTarget, _guard: &Guard, id: &str, now: u64, open: &OpenRecord) -> Result<(), Failed> {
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
    let old = open(&last.copy).map_err(|e| {
        crate::log(paths, &format!("undo {id}: {e}"));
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
    // `from` is the revision Undo returns to, `to` the one it leaves.
    let m = Inflight { id: id.to_string(), from: last.from, to: last.to, steps_done: vec![], phase: "undoing".into(), snapshot: Some(last.copy), old_record: serde_json::to_value(&old).expect("a record serializes") };
    mark(paths, &m).map_err(|e| fail("check", e))?;
    host.step(id, "undo");
    t.pause_route(id);
    if let Err(e) = finish_undo(paths, t, &m) {
        crate::log(paths, &format!("undo {id}: FAILED, the route stays closed and the next start tries again: {e}"));
        return Err(fail("undo", e));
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
/// start rewinds it over a reinstall or a restore. The caller resumes the app's route.
/// Returns whether there was one.
pub fn cancel_for_removal(paths: &Paths, id: &str) -> bool {
    if inflight_app(paths).as_deref() != Some(id) {
        return false;
    }
    let snapshot = std::fs::read(inflight_file(paths)).ok().and_then(|b| serde_json::from_slice::<Inflight>(&b).ok()).and_then(|m| m.snapshot);
    let kept = snapshot.map_or("it had no snapshot".to_string(), |s| format!("its snapshot {s} is left to the removal"));
    crate::log(paths, &format!("update {id}: the app was removed, so its unfinished update or Undo is cancelled; {kept}"));
    unmark(paths);
    true
}

/// Why an app is offline after an update or Undo that did not finish, for the panel.
#[derive(Serialize, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Offline {
    /// An update whose rollback is pending: the pre-update snapshot is kept.
    Update,
    /// An Undo that did not finish: its snapshot is kept.
    Undo,
    /// The old app did not start again before any snapshot was taken (or the record is unreadable).
    NoCopy,
}

/// The app an unfinished update or Undo left with its route closed, and why. A record at its commit
/// is not one: every step passed and the route was resumed (or is at the next start).
pub fn inflight_offline(paths: &Paths) -> Option<(String, Offline)> {
    let body = std::fs::read(inflight_file(paths)).ok()?;
    let Ok(m) = serde_json::from_slice::<Inflight>(&body) else {
        return inflight_app(paths).map(|id| (id, Offline::NoCopy));
    };
    let cause = match (m.phase.as_str(), &m.snapshot) {
        ("commit", _) => return None,
        ("undoing" | "undone", _) => Offline::Undo,
        (_, Some(_)) => Offline::Update,
        (_, None) => Offline::NoCopy,
    };
    Some((m.id, cause))
}

fn recover_with(paths: &Paths, host: &dyn UpdateHost, t: &dyn UpdateTarget, def_of: &dyn Fn(&str, u32) -> Option<Manifest>) -> Option<String> {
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
    match (m.phase.as_str(), &m.snapshot) {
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
                    if let Some(snapshot) = &m.snapshot {
                        record_last_update(paths, t, &id, m.from, m.to, snapshot);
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
        // An Undo that did not finish: its rewind runs again (or, once it is done, only the
        // bookkeeping is finished).
        ("undoing" | "undone", Some(_)) => {
            t.pause_route(&id);
            match finish_undo(paths, t, &m) {
                Ok(()) => crate::log(paths, &format!("update {id}: an unfinished Undo was finished")),
                Err(e) => crate::log(paths, &format!("update {id}: AN UNFINISHED UNDO FAILED; its route stays closed and the next start tries again: {e}")),
            }
        }
        // No snapshot to rewind to: the app may be half rewound, so the route stays closed and the
        // record stays for a person to look at.
        ("undoing" | "undone", None) => {
            t.pause_route(&id);
            crate::log(paths, &format!("update {id}: an unfinished Undo names no snapshot; its route stays closed"));
        }
        ("snapshotted" | "rendered", Some(snapshot)) => {
            t.pause_route(&id);
            match name_of(paths, &id).and_then(|(name, claimed)| rewind_to(paths, t, &m, &name, claimed)) {
                Ok(_) => {
                    unmark(paths);
                    t.resume_route(&id);
                    t.drop_snapshot(&id, snapshot);
                    crate::log(paths, &format!("update {id}: an unfinished update was rewound to {snapshot}"));
                }
                Err(e) => crate::log(paths, &format!("update {id}: ROLLBACK OF AN UNFINISHED UPDATE FAILED; its route stays closed and the next start tries again: {e}")),
            }
        }
        // Before the snapshot the app's data was never changed: its old containers start again.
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

/// The update's side in Konak's distro: the app's containers and its state snapshots, and the
/// supervisor for the route.
pub struct DistroUpdateTarget<'a>(pub &'a Paths, pub Arc<Supervisor>);

const PULL_SH: &str = r#"set -euo pipefail
for ref in "$@"; do
  [[ "$ref" =~ ^[A-Za-z0-9][A-Za-z0-9._/:@-]*$ ]] || { echo "bad image reference: $ref" >&2; exit 2; }
  podman pull -q "$ref" </dev/null >/dev/null
done
echo pulled
"#;

const FREE_SH: &str = "set -euo pipefail\ndf -B1 --output=avail /var/lib/konak </dev/null | tail -n 1\n";

/// Stops and removes app `$1`'s containers before its rewind, the way app-restore.sh's
/// `remove_containers` does: `down --remove-orphans` from its compose file when there is one (so a
/// service only the new revision has goes too), then whatever still carries the project label. It
/// never needs the app folder: Konak may have ended inside storage.sh revert, between its delete
/// and its rename, and only the revert that follows puts the folder back. KONAK_APPS_DIR only
/// exists so the script can be tested outside the distro.
pub(crate) const DOWN_SH: &str = r#"set -euo pipefail
id="$1"
[[ "$id" =~ ^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$ ]] || { echo "bad app id: $id" >&2; exit 2; }
dir="${KONAK_APPS_DIR:-/var/lib/konak/apps}/$id"
export DOCKER_HOST=unix:///run/podman/podman.sock
unset COMPOSE_FILE COMPOSE_PATH_SEPARATOR
label="label=com.docker.compose.project=$id"
if [ -f "$dir/compose.yml" ]; then
  # Up to a minute per container for a clean database shutdown; what it leaves, the label finds.
  (cd "$dir" && docker-compose -f compose.yml -p "$id" down --remove-orphans -t 60 </dev/null) || echo "compose down of $id failed; removing its containers by label" >&2
fi
for c in $(podman ps -aq --filter "$label" </dev/null); do podman rm -f -t 60 "$c" </dev/null >/dev/null; done
for n in $(podman network ls -q --filter "$label" </dev/null); do podman network rm -f "$n" </dev/null >/dev/null; done
echo down
"#;

const IMAGES_SH: &str = r#"set -euo pipefail
for ref in "$@"; do
  [[ "$ref" =~ ^[A-Za-z0-9][A-Za-z0-9._/:@-]*$ ]] || { echo "bad image reference: $ref" >&2; exit 2; }
  podman image exists "$ref" </dev/null || { echo missing; exit 0; }
done
echo present
"#;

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
    fn snapshot(&self, id: &str, name: &str) -> Result<(), String> {
        crate::apps::snapshot(self.0, id, name)
    }
    fn render(&self, def: &Manifest, name: &str, claimed: bool) -> Result<(), String> {
        crate::apps::run_install(self.0, def, name, claimed, None, crate::services::render_ports(self.0)?, true)
    }
    fn rewind(&self, id: &str, name: &str, old: &InstallRecord, app_name: &str, claimed: bool) -> Result<Option<&'static str>, String> {
        // The new revision's containers go first: none may write into the state while it is swapped.
        let down = shell::distro_script(&self.0.distro, DOWN_SH, &[id]);
        if !down.ok {
            return Err(format!("down of {id} failed: {}", shell::tail(&down.text, 6)));
        }
        crate::apps::revert(self.0, id, name)?;
        // The record first: the render writes the mounts from its definition and `storage_paths`.
        put_back_record(self.0, old)?;
        crate::apps::render_restored(self.0, &old.definition, app_name, claimed, true)?;
        let Some(hook) = old.definition.after_state_rewind.as_deref() else { return Ok(None) };
        match crate::apps::run_hook(self.0, id, hook) {
            Ok(out) => {
                crate::log(self.0, &format!("update {id}: after_state_rewind done: {}", shell::tail(&out, 3)));
                Ok(None)
            }
            // `run_hook` gives redacted text.
            Err(e) => {
                crate::log(self.0, &format!("update {id}: after_state_rewind failed: {e}"));
                Ok(Some(REWIND_HOOK_FAILED))
            }
        }
    }
    fn drop_snapshot(&self, id: &str, name: &str) {
        if let Err(e) = crate::apps::snapshot_delete(self.0, id, name) {
            crate::log(self.0, &format!("update {id}: snapshot {name} not deleted: {e}"));
        }
    }
    fn free_distro(&self) -> Result<u64, String> {
        let out = shell::distro_script(&self.0.distro, FREE_SH, &[]);
        let text = out.text.trim();
        if !out.ok {
            return Err(format!("cannot read the distro's free space: {}", shell::tail(text, 2)));
        }
        text.lines().last().and_then(|l| l.trim().parse().ok()).ok_or_else(|| format!("cannot read the distro's free space: {text}"))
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

    /// A snapshot name as the fake records it: `update-T` for any `update-<unix>` (its time varies).
    fn norm(name: &str) -> String {
        if name.strip_prefix("update-").is_some_and(|t| t.parse::<u64>().is_ok()) {
            "update-T".into()
        } else {
            name.into()
        }
    }

    /// A target without a distro: records every call; `fail` names the calls that fail, by the
    /// whole call (`pull 2`, `render 3`) or its first word (`stop`, `snapshot`, `rewind`, `start_old`).
    struct Fake {
        calls: RefCell<Vec<String>>,
        fail: Vec<String>,
        free_distro: u64,
        /// `render` of the last step writes a record of a newer format here, so the commit's save fails.
        spoil_record: Option<Paths>,
        /// `images_present` answers false.
        images_missing: bool,
        /// What `free_distro` answers once an image was pulled.
        after_pull_distro: Option<u64>,
        /// `resume_route` first records the phase the operation record in this home holds (`phase <p>`).
        watch_phase: Option<Paths>,
        /// The record each `rewind` was given.
        rewound: RefCell<Vec<InstallRecord>>,
        /// `rewind` runs the definition's `after_state_rewind` (recorded as `hook`); it fails with
        /// `hook_fails`.
        hook: bool,
        hook_fails: bool,
    }

    impl Fake {
        fn new() -> Self {
            Fake { calls: RefCell::new(vec![]), fail: vec![], free_distro: 100 << 30, spoil_record: None, images_missing: false, after_pull_distro: None, watch_phase: None, rewound: RefCell::new(vec![]), hook: false, hook_fails: false }
        }
        fn failing(what: &[&str]) -> Self {
            Fake { fail: what.iter().map(|s| s.to_string()).collect(), ..Fake::new() }
        }
        fn call(&self, c: String) -> Result<(), String> {
            let failed = self.fail.iter().any(|f| *f == c || c.split(' ').next() == Some(f.as_str()));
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
        fn snapshot(&self, id: &str, name: &str) -> Result<(), String> {
            assert!(name.starts_with("update-"), "{name}");
            self.call(format!("snapshot {id} {}", norm(name)))
        }
        fn render(&self, def: &Manifest, name: &str, claimed: bool) -> Result<(), String> {
            assert_eq!((name, claimed), ("films", true));
            if let Some(p) = &self.spoil_record {
                std::fs::write(records::path(p, ID).unwrap(), br#"{"format":99,"definition":{"port":17150,"health_path":"/"}}"#).unwrap();
            }
            self.call(format!("render {}", def.revision))
        }
        fn rewind(&self, id: &str, name: &str, old: &InstallRecord, app_name: &str, claimed: bool) -> Result<Option<&'static str>, String> {
            assert_eq!((app_name, claimed), ("films", true));
            self.rewound.borrow_mut().push(old.clone());
            self.call(format!("rewind {id} {}", norm(name)))?;
            if self.hook {
                self.calls.borrow_mut().push("hook".into());
                if self.hook_fails {
                    return Ok(Some(REWIND_HOOK_FAILED));
                }
            }
            Ok(None)
        }
        fn drop_snapshot(&self, id: &str, name: &str) {
            let _ = self.call(format!("drop {id} {}", norm(name)));
        }
        fn free_distro(&self) -> Result<u64, String> {
            let pulled = self.calls.borrow().iter().any(|c| c.starts_with("pull "));
            Ok(self.after_pull_distro.filter(|_| pulled).unwrap_or(self.free_distro))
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

    fn go_with(paths: &Paths, host: &dyn UpdateHost, t: &dyn UpdateTarget, r: &UpdateRequest) -> Result<Outcome, Failed> {
        let defs = chain();
        let refs: Vec<&Manifest> = defs.iter().collect();
        let guard = crate::backup::tests::test_guard();
        run_with(paths, host, t, &guard, r, &refs)
    }

    fn go(paths: &Paths, t: &Fake, r: &UpdateRequest) -> Result<Outcome, Failed> {
        go_with(paths, &Quiet, t, r)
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
        let m = Inflight { id: ID.into(), from: Some(1), to: 3, steps_done: vec![], phase: "commit".into(), snapshot: None, old_record: old };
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

    /// The app is stopped, snapshotted (no copy), rendered step by step, and committed; the
    /// snapshot is kept for Undo.
    #[test]
    fn happy_path_order() {
        let paths = konak("happy");
        let t = Fake::new();
        let host = Steps(RefCell::new(vec![]));
        let r = go_with(&paths, &host, &t, &req(3, &[3]));
        let (rev, inflight, last) = (revision(&paths), inflight_file(&paths).exists(), State::load(&paths).apps[0].last_update.clone());
        let _ = std::fs::remove_dir_all(&paths.home);
        let o = r.unwrap();
        assert_eq!(t.calls(), s(&["pull 2", "pull 3", "pause jellyfin", "stop", "snapshot jellyfin update-T", "render 2", "render 3", "resume jellyfin"]));
        assert_eq!(host.0.borrow().clone(), s(&["check", "preflight", "pull", "stop", "snapshot", "render:2", "render:3", "commit", "done"]));
        assert_eq!((o.id.as_str(), o.from, o.to), (ID, Some(1), 3));
        assert_eq!(norm(&o.snapshot), "update-T");
        assert_eq!(last.map(|l| l.copy), Some(o.snapshot.clone()), "kept for Undo");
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

    #[test]
    fn snapshot_failure_restarts_old_app() {
        let paths = konak("snapshot");
        let t = Fake::failing(&["snapshot"]);
        let r = go(&paths, &t, &req(3, &[3]));
        let (rev, inflight) = (revision(&paths), inflight_file(&paths).exists());
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.unwrap_err().step, "snapshot");
        assert_eq!(t.calls(), s(&["pull 2", "pull 3", "pause jellyfin", "stop", "snapshot jellyfin update-T", "start_old", "resume jellyfin"]));
        assert_eq!((rev, inflight), (Some(1), false));
    }

    /// A failed health check rewinds the app to its snapshot with the record from before the
    /// update, then the route resumes and the snapshot goes (only a committed update keeps one).
    #[test]
    fn health_failure_rewinds_the_snapshot() {
        let paths = konak("health");
        let t = Fake::failing(&["render 2"]);
        let r = go(&paths, &t, &req(2, &[]));
        let (rev, inflight, last) = (revision(&paths), inflight_file(&paths).exists(), State::load(&paths).apps[0].last_update.clone());
        let _ = std::fs::remove_dir_all(&paths.home);
        let f = r.unwrap_err();
        assert!(f.reason.contains("render 2 failed"), "{f:?}");
        assert_eq!(t.calls(), s(&["pull 2", "pause jellyfin", "stop", "snapshot jellyfin update-T", "render 2", "rewind jellyfin update-T", "resume jellyfin", "drop jellyfin update-T"]));
        assert_eq!(*t.rewound.borrow(), [records::from_catalog(&chain()[0])], "the record from before the update");
        assert_eq!((rev, inflight), (Some(1), false), "the old record, no operation record");
        assert!(last.is_none(), "nothing to undo");
    }

    #[test]
    fn a_rewind_runs_the_hook_before_the_route_resumes() {
        let paths = konak("rewind-hook");
        let t = Fake { hook: true, ..Fake::failing(&["render 2"]) };
        let r = go(&paths, &t, &req(2, &[]));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(!r.unwrap_err().reason.contains(REWIND_HOOK_FAILED));
        assert_eq!(t.calls()[4..], s(&["render 2", "rewind jellyfin update-T", "hook", "resume jellyfin", "drop jellyfin update-T"]));
    }

    /// A hook that fails after the rewind is told as a note; the rewind still counts as done, so
    /// the route resumes and the operation record goes.
    #[test]
    fn a_failed_hook_still_resumes_with_a_note() {
        let paths = konak("rewind-hook-fails");
        let t = Fake { hook: true, hook_fails: true, ..Fake::failing(&["render 2"]) };
        let r = go(&paths, &t, &req(2, &[]));
        let (rev, inflight) = (revision(&paths), inflight_file(&paths).exists());
        let _ = std::fs::remove_dir_all(&paths.home);
        let f = r.unwrap_err();
        assert_eq!(f.step, "render");
        assert!(f.reason.starts_with("render 2 failed") && f.reason.ends_with(REWIND_HOOK_FAILED), "{f:?}");
        assert_eq!(t.calls()[5..], s(&["rewind jellyfin update-T", "hook", "resume jellyfin", "drop jellyfin update-T"]));
        assert_eq!((rev, inflight), (Some(1), false));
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
        assert_eq!(t.calls().last().map(String::as_str), Some("drop jellyfin update-T"));
        assert!(t.calls().contains(&"rewind jellyfin update-T".to_string()));
        assert_eq!(rev, Some(1));
    }

    /// The store filled up while the new revision ran: the render fails and the snapshot still
    /// rewinds the app (a revert needs no new room).
    #[test]
    fn a_render_out_of_space_rolls_back() {
        let paths = konak("render-no-space");
        let t = Fake::failing(&["render 2"]);
        let r = run_failing_with(&paths, &t, "jellyfin: write /config/data/library.db: No space left on device");
        let (rev, inflight) = (revision(&paths), inflight_file(&paths).exists());
        let _ = std::fs::remove_dir_all(&paths.home);
        let f = r.unwrap_err();
        assert_eq!(f.step, "render");
        assert!(f.reason.contains("No space left on device"), "{f:?}");
        assert_eq!(t.calls()[4..], s(&["render 2", "rewind jellyfin update-T", "resume jellyfin", "drop jellyfin update-T"]));
        assert_eq!((rev, inflight), (Some(1), false));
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
            fn snapshot(&self, id: &str, name: &str) -> Result<(), String> { self.0.snapshot(id, name) }
            fn render(&self, d: &Manifest, n: &str, c: bool) -> Result<(), String> { self.0.render(d, n, c).map_err(|_| self.1.to_string()) }
            fn rewind(&self, id: &str, name: &str, old: &InstallRecord, n: &str, c: bool) -> Result<Option<&'static str>, String> { self.0.rewind(id, name, old, n, c) }
            fn drop_snapshot(&self, id: &str, name: &str) { self.0.drop_snapshot(id, name) }
            fn free_distro(&self) -> Result<u64, String> { self.0.free_distro() }
            fn images_present(&self, d: &Manifest) -> Result<bool, String> { self.0.images_present(d) }
        }
        go_with(paths, &Quiet, &Saying(t, why), &req(2, &[]))
    }

    #[test]
    fn chain_failure_at_second_step_rolls_back_whole_chain() {
        let paths = konak("chain");
        let t = Fake::failing(&["render 3"]);
        let r = go(&paths, &t, &req(3, &[3]));
        let (rev, inflight) = (revision(&paths), inflight_file(&paths).exists());
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(r.is_err());
        assert_eq!(t.calls(), s(&["pull 2", "pull 3", "pause jellyfin", "stop", "snapshot jellyfin update-T", "render 2", "render 3", "rewind jellyfin update-T", "resume jellyfin", "drop jellyfin update-T"]));
        assert_eq!((rev, inflight), (Some(1), false), "back at revision 1, not 2");
    }

    #[test]
    fn rollback_failure_is_reported_and_the_route_stays_closed() {
        let paths = konak("rollback");
        let t = Fake::failing(&["render 2", "rewind"]);
        let r = go(&paths, &t, &req(2, &[]));
        let inflight = inflight_file(&paths).exists();
        let offline = inflight_offline(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(offline, Some(("jellyfin".into(), Offline::Update)), "the snapshot is kept");
        let f = r.unwrap_err();
        assert_eq!(f.step, "rollback");
        assert!(f.reason.contains("render 2 failed") && f.reason.contains("rewind jellyfin update-T failed"), "{f:?}");
        assert_eq!(t.calls().last().map(String::as_str), Some("rewind jellyfin update-T"), "the route stays closed, the snapshot stays");
        assert!(inflight, "kept, so the next start tries the rollback again");
    }

    #[test]
    fn a_failed_start_of_the_old_app_keeps_the_route_closed() {
        let paths = konak("start-old-fail");
        let t = Fake::failing(&["snapshot", "start_old"]);
        let r = go(&paths, &t, &req(2, &[]));
        let inflight = inflight_file(&paths).exists();
        let offline = inflight_offline(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        let f = r.unwrap_err();
        assert_eq!(f.step, "restart_old");
        assert!(f.reason.starts_with("snapshot failed") && f.reason.contains("starting the old app failed"), "{f:?}");
        assert_eq!(offline, Some(("jellyfin".into(), Offline::NoCopy)));
        assert_eq!(t.calls(), s(&["pull 2", "pause jellyfin", "stop", "snapshot jellyfin update-T", "start_old"]));
        assert!(inflight, "the next start tries again");
    }

    #[test]
    fn a_commit_that_fails_and_cannot_roll_back_is_not_finished_later() {
        let paths = konak("commit-fail");
        let t = Fake { fail: s(&["rewind"]), spoil_record: Some(paths.clone()), ..Fake::new() };
        let r = go(&paths, &t, &req(2, &[]));
        let phase = std::fs::read(inflight_file(&paths)).ok().and_then(|b| serde_json::from_slice::<Inflight>(&b).ok()).map(|m| m.phase);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.unwrap_err().step, "rollback");
        assert_eq!(phase.as_deref(), Some("rendered"), "the next start rolls it back, never commits it");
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

    /// Only the images need room in the distro (a snapshot shares the app's data): however large
    /// the app, `images + MARGIN` free is enough, one byte less is not.
    #[test]
    fn preflight_counts_images_only() {
        let paths = konak("preflight");
        let at = |free: u64| preflight(&paths, &Fake { free_distro: free, ..Fake::new() }, GIB);
        let (three, boundary, short, half) = (at(3 * GIB), at(GIB + MARGIN), at(GIB + MARGIN - 1), at(3 * GIB / 2));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(MARGIN, GIB);
        assert_eq!((three, boundary), (Ok(()), Ok(())));
        assert_eq!(short, Err(fail("preflight", "update_no_space")));
        assert_eq!(half, Err(fail("preflight", "update_no_space")));
    }

    /// Before the pull, room for the images not pulled yet: nothing is pulled or stopped without it.
    #[test]
    fn no_space_refused_before_anything() {
        let paths = konak("space");
        let need = IMAGE_ALLOWANCE + MARGIN;
        let t = Fake { free_distro: need - 1, ..Fake::new() };
        let short = go(&paths, &t, &req(2, &[]));
        let t2 = Fake { free_distro: need, ..Fake::new() };
        let enough = go(&paths, &t2, &req(2, &[]));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(short.unwrap_err(), fail("preflight", "update_no_space"));
        assert!(t.calls().is_empty(), "nothing pulled or stopped");
        assert!(enough.is_ok(), "exactly enough is enough: {enough:?}");
    }

    /// After the pull the images are in: the margin must still be free, or the update stops there,
    /// the app still running and nothing marked.
    #[test]
    fn no_space_after_the_pull_is_refused_before_the_stop() {
        let paths = konak("space-after-pull");
        let t = Fake { after_pull_distro: Some(MARGIN - 1), ..Fake::new() };
        let r = go(&paths, &t, &req(2, &[]));
        let (rev, inflight) = (revision(&paths), inflight_file(&paths).exists());
        let t2 = Fake { after_pull_distro: Some(MARGIN), ..Fake::new() };
        let enough = go(&paths, &t2, &req(2, &[]));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.unwrap_err(), fail("preflight", "update_no_space"));
        assert_eq!(t.calls(), s(&["pull 2"]), "the app was never stopped");
        assert_eq!((rev, inflight), (Some(1), false));
        assert!(enough.is_ok(), "{enough:?}");
    }

    fn mark_phase(paths: &Paths, phase: &str, snapshot: bool) {
        let old = serde_json::to_value(records::from_catalog(&chain()[0])).unwrap();
        let m = Inflight { id: ID.into(), from: Some(1), to: 3, steps_done: vec![], phase: phase.into(), snapshot: snapshot.then(|| "update-1".to_string()), old_record: old };
        settings::write_atomic(&inflight_file(paths), &serde_json::to_vec(&m).unwrap()).unwrap();
    }

    /// A record at its commit is not offline (every step passed); before it, an update with a
    /// snapshot, one without, and an Undo each tell their own cause.
    #[test]
    fn inflight_offline_tells_each_phase() {
        let paths = konak("offline-phases");
        let mut got = vec![];
        for (phase, snapshot) in [("commit", true), ("commit", false), ("rendered", true), ("pulled", false), ("undoing", true), ("undone", false)] {
            mark_phase(&paths, phase, snapshot);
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

    /// Konak ended after the snapshot (or mid-render): the next start rewinds the app to it, with
    /// the record from before the update, then resumes the route and drops the snapshot.
    #[test]
    fn recover_after_snapshot_rewinds() {
        for phase in ["snapshotted", "rendered"] {
            let paths = konak(&format!("recover-{phase}"));
            mark_phase(&paths, phase, true);
            // The record file may already hold a newer revision.
            records::save(&paths, &records::from_catalog(&chain()[2])).unwrap();
            let t = Fake::new();
            let got = recover_with(&paths, &Quiet, &t, &|_, _| None);
            let (left, rev) = (inflight_file(&paths).exists(), revision(&paths));
            let _ = std::fs::remove_dir_all(&paths.home);
            assert_eq!(got.as_deref(), Some(ID), "{phase}");
            assert_eq!(t.calls(), s(&["pause jellyfin", "rewind jellyfin update-T", "resume jellyfin", "drop jellyfin update-T"]), "{phase}");
            assert_eq!(*t.rewound.borrow(), [records::from_catalog(&chain()[0])], "{phase}");
            assert_eq!(rev, Some(1), "{phase}");
            assert!(!left, "{phase}: the operation record is gone");
        }
    }

    /// Before the snapshot the app's data was never changed: its old containers start again, no rewind.
    #[test]
    fn recover_before_snapshot_starts_old() {
        let defs = chain();
        let def_of = |_: &str, rev: u32| defs.iter().find(|d| d.revision == rev).cloned();
        for phase in ["pulled", "stopped"] {
            let paths = konak(&format!("recover-{phase}"));
            mark_phase(&paths, phase, false);
            let t = Fake::new();
            let got = recover_with(&paths, &Quiet, &t, &def_of);
            let (left, rev) = (inflight_file(&paths).exists(), revision(&paths));
            let _ = std::fs::remove_dir_all(&paths.home);
            assert_eq!(got.as_deref(), Some(ID), "{phase}");
            assert_eq!(t.calls(), s(&["pause jellyfin", "start_old", "resume jellyfin"]), "{phase}");
            assert_eq!(rev, Some(1), "{phase}");
            assert!(!left, "{phase}");
        }
        // At its commit: the record of the last step is saved, nothing rewound.
        let paths = konak("recover-commit");
        mark_phase(&paths, "commit", true);
        let t = Fake::new();
        recover_with(&paths, &Quiet, &t, &def_of);
        let (left, rev, last) = (inflight_file(&paths).exists(), revision(&paths), State::load(&paths).apps[0].last_update.clone());
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(t.calls(), s(&["resume jellyfin"]));
        assert_eq!((left, rev), (false, Some(3)));
        assert_eq!(last.map(|l| l.copy).as_deref(), Some("update-1"));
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
        let t = Fake::failing(&["rewind"]);
        let got = recover_with(&paths, &Quiet, &t, &|_, _| None);
        let left = inflight_file(&paths).exists();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(got.as_deref(), Some(ID));
        assert_eq!(t.calls(), s(&["pause jellyfin", "rewind jellyfin update-T"]), "the route stays closed until a rollback works");
        assert!(left, "the next start tries again");
        // Before the snapshot: a start of the old app that fails keeps the route closed too.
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
    fn another_apps_unfinished_commit_is_finished_from_the_catalog() {
        let paths = konak("other-commit");
        let other = crate::catalog::get("forgejo").unwrap();
        let old = serde_json::to_value(records::from_catalog(other)).unwrap();
        let m = Inflight { id: "forgejo".into(), from: None, to: other.revision, steps_done: vec![other.revision], phase: "commit".into(), snapshot: None, old_record: old };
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

    // ---- Undo, retention, skip (rebuilt on snapshots in the next step) ----------------------------

    fn old_record() -> InstallRecord {
        records::from_catalog(&chain()[0])
    }

    fn undo_go(paths: &Paths, t: &Fake, now: u64, open: &OpenRecord) -> Result<(), Failed> {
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
    fn a_commit_keeps_the_snapshot_for_undo_and_drops_the_previous_one() {
        let paths = konak("last-update");
        crate::apps::update_state(&paths, |s| s.apps[0].last_update = Some(LastUpdate { from: None, to: 1, unix: 1, copy: "update-1".into() })).unwrap();
        let t = Fake::new();
        let o = go(&paths, &t, &req(3, &[3])).unwrap();
        let last = app_state(&paths).last_update;
        let _ = std::fs::remove_dir_all(&paths.home);
        let last = last.unwrap();
        assert_eq!((last.from, last.to), (Some(1), 3));
        assert_eq!(last.copy, o.snapshot);
        assert_ne!(last.copy, "update-1");
        assert!(t.calls().contains(&"drop jellyfin update-T".to_string()), "an older snapshot would rewind past this update: {:?}", t.calls());
    }

    #[test]
    fn undo_rewinds_the_snapshot_and_marks_skip() {
        let (paths, unix) = updated("undo");
        let t = Fake::new();
        let r = undo_go(&paths, &t, unix + 60, &|_| Ok(old_record()));
        let (app, rec, inflight) = (app_state(&paths), records::load(&paths, ID).unwrap(), inflight_file(&paths).exists());
        let _ = std::fs::remove_dir_all(&paths.home);
        r.unwrap();
        assert_eq!(&t.calls()[..], s(&["images", "pause jellyfin", "rewind jellyfin update-T", "drop jellyfin update-T", "resume jellyfin"]));
        assert_eq!(*t.rewound.borrow(), [old_record()]);
        assert_eq!(rec, Loaded::Known(old_record()), "the record from before the update");
        assert_eq!((app.skipped_revision, app.last_update), (Some(3), None));
        assert!(!inflight);
    }

    #[test]
    fn undo_refuses_without_its_record_or_images() {
        // No update kept for Undo at all.
        let paths = konak("undo-none");
        let t = Fake::new();
        let none = undo_go(&paths, &t, 10, &|_| Ok(old_record()));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(none.unwrap_err(), fail("check", "undo_unavailable"));
        assert!(t.calls().is_empty());

        let cases: [(&str, Fake, bool); 2] = [("images missing", Fake { images_missing: true, ..Fake::new() }, false), ("record unreadable", Fake::new(), true)];
        for (what, t, unreadable) in cases {
            let (paths, unix) = updated(&format!("undo-refused-{}", what.replace(' ', "-")));
            let r = undo_go(&paths, &t, unix + 1, &|_| if unreadable { Err("no record".into()) } else { Ok(old_record()) });
            let (app, rec, inflight) = (app_state(&paths), records::load(&paths, ID).unwrap(), inflight_file(&paths).exists());
            let _ = std::fs::remove_dir_all(&paths.home);
            assert_eq!(r.unwrap_err(), fail("check", "undo_unavailable"), "{what}");
            assert_eq!(t.calls(), if unreadable { vec![] } else { s(&["images"]) }, "{what}: nothing touched");
            assert!(app.last_update.is_some() && app.skipped_revision.is_none() && !inflight, "{what}");
            assert!(matches!(rec, Loaded::Known(r) if r.revision == Some(3)), "{what}");
        }
    }

    #[test]
    fn undo_after_7_days_unavailable() {
        let (paths, unix) = updated("undo-late");
        let t = Fake::new();
        let late = undo_go(&paths, &t, unix + UNDO_DAYS * DAY + 1, &|_| Ok(old_record()));
        assert!(t.calls().is_empty());
        let on_time = undo_go(&paths, &t, unix + UNDO_DAYS * DAY, &|_| Ok(old_record()));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(late.unwrap_err(), fail("check", "undo_unavailable"));
        assert!(on_time.is_ok(), "the last second of the window still counts: {on_time:?}");
    }

    #[test]
    fn prune_clears_expired_updates_and_keeps_a_pending_one() {
        let paths = konak("prune");
        let now = 100 * DAY;
        let old_t = now - UNDO_DAYS * DAY - 1;
        crate::apps::update_state(&paths, |s| {
            s.apps[0].last_update = Some(LastUpdate { from: Some(1), to: 2, unix: old_t, copy: format!("update-{old_t}") });
            s.apps.push(InstalledApp { id: "forgejo".into(), name: "git".into(), installed_unix: 1, claimed: true, stopped: false, last_update: Some(LastUpdate { from: None, to: 2, unix: now - 60, copy: format!("update-{}", now - 60) }), skipped_revision: None });
            s.apps.push(InstalledApp { id: "nextcloud".into(), name: "cloud".into(), installed_unix: 1, claimed: true, stopped: false, last_update: Some(LastUpdate { from: None, to: 2, unix: old_t, copy: "update-5".into() }), skipped_revision: None });
        })
        .unwrap();
        // An unfinished operation's snapshot stays, however old.
        let m = Inflight { id: "nextcloud".into(), from: None, to: 2, steps_done: vec![], phase: "undoing".into(), snapshot: Some("update-5".into()), old_record: serde_json::Value::Null };
        settings::write_atomic(&inflight_file(&paths), &serde_json::to_vec(&m).unwrap()).unwrap();
        let due = copies_to_prune(&paths, now);
        prune_copies(&paths, now);
        let due_after = copies_to_prune(&paths, now);
        let st = State::load(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!((due, due_after), (true, false));
        assert!(st.apps[0].last_update.is_none(), "expired");
        assert!(st.apps[1].last_update.is_some(), "the recent one stays");
        assert!(st.apps[2].last_update.is_some(), "the pending one stays");
    }

    #[test]
    fn a_failed_undo_keeps_everything_and_the_route_closed() {
        let (paths, unix) = updated("undo-fail");
        let t = Fake::failing(&["rewind"]);
        let r = undo_go(&paths, &t, unix + 1, &|_| Ok(old_record()));
        let (app, phase) = (app_state(&paths), std::fs::read(inflight_file(&paths)).ok().and_then(|b| serde_json::from_slice::<Inflight>(&b).ok()).map(|m| m.phase));
        let offline = inflight_offline(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.unwrap_err().step, "undo");
        assert_eq!(offline, Some((ID.into(), Offline::Undo)));
        assert_eq!(&t.calls()[..], s(&["images", "pause jellyfin", "rewind jellyfin update-T"]));
        assert_eq!(phase.as_deref(), Some("undoing"), "the next start retries");
        assert!(app.last_update.is_some() && app.skipped_revision.is_none());
    }

    #[test]
    fn a_crash_mid_undo_is_finished_at_start() {
        // Before the rewind finished: it is retried, then everything else follows.
        let (paths, _) = updated("undo-crash");
        let last = app_state(&paths).last_update.unwrap();
        let m = Inflight { id: ID.into(), from: Some(1), to: 3, steps_done: vec![], phase: "undoing".into(), snapshot: Some(last.copy.clone()), old_record: serde_json::to_value(old_record()).unwrap() };
        settings::write_atomic(&inflight_file(&paths), &serde_json::to_vec(&m).unwrap()).unwrap();
        let t = Fake::new();
        let got = recover_with(&paths, &Quiet, &t, &|_, _| None);
        let (app, rec, left) = (app_state(&paths), records::load(&paths, ID).unwrap(), inflight_file(&paths).exists());
        assert_eq!(got.as_deref(), Some(ID));
        assert_eq!(&t.calls()[..], s(&["pause jellyfin", "rewind jellyfin update-T", "drop jellyfin update-T", "resume jellyfin"]));
        assert_eq!(rec, Loaded::Known(old_record()));
        assert_eq!((app.skipped_revision, app.last_update, left), (Some(3), None, false));
        // After the rewind but before the record was removed: nothing is rewound again.
        let undone = Inflight { phase: "undone".into(), ..m.clone() };
        settings::write_atomic(&inflight_file(&paths), &serde_json::to_vec(&undone).unwrap()).unwrap();
        let t = Fake::new();
        recover_with(&paths, &Quiet, &t, &|_, _| None);
        let left = inflight_file(&paths).exists();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(&t.calls()[..], s(&["pause jellyfin", "drop jellyfin update-T", "resume jellyfin"]));
        assert!(!left);
    }

    #[test]
    fn a_failed_undo_survives_the_window_and_never_reopens_the_route() {
        let (paths, unix) = updated("undo-window");
        let t = Fake::failing(&["rewind"]);
        undo_go(&paths, &t, unix + 1, &|_| Ok(old_record())).unwrap_err();
        // The window ends while the retry keeps failing: nothing is pruned.
        let late = unix + UNDO_DAYS * DAY + 10;
        prune_copies(&paths, late);
        let t2 = Fake::failing(&["rewind"]);
        recover_with(&paths, &Quiet, &t2, &|_, _| None);
        prune_copies(&paths, late + 1);
        let (app, left) = (app_state(&paths), inflight_file(&paths).exists());
        let t3 = Fake::new();
        recover_with(&paths, &Quiet, &t3, &|_, _| None);
        let done = (inflight_file(&paths).exists(), app_state(&paths).skipped_revision);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(left && app.last_update.is_some(), "the pending Undo keeps its record");
        assert_eq!(t2.calls(), s(&["pause jellyfin", "rewind jellyfin update-T"]), "route stays closed");
        assert_eq!(t3.calls(), s(&["pause jellyfin", "rewind jellyfin update-T", "drop jellyfin update-T", "resume jellyfin"]));
        assert_eq!(done, (false, Some(3)));
    }

    /// An unfinished Undo that names no snapshot keeps the route closed for a person to look at.
    #[test]
    fn an_undo_without_a_snapshot_keeps_the_route_closed() {
        let (paths, _) = updated("undo-nosnapshot");
        let m = Inflight { id: ID.into(), from: Some(1), to: 3, steps_done: vec![], phase: "undoing".into(), snapshot: None, old_record: serde_json::to_value(old_record()).unwrap() };
        settings::write_atomic(&inflight_file(&paths), &serde_json::to_vec(&m).unwrap()).unwrap();
        let t = Fake::new();
        recover_with(&paths, &Quiet, &t, &|_, _| None);
        let (left, app) = (inflight_file(&paths).exists(), app_state(&paths));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(t.calls(), s(&["pause jellyfin"]));
        assert!(left && app.skipped_revision.is_none() && app.last_update.is_some());
    }

    #[test]
    fn a_failed_state_save_keeps_the_undo_record() {
        let (paths, _) = updated("undo-state");
        let last = app_state(&paths).last_update.unwrap();
        let m = Inflight { id: ID.into(), from: Some(1), to: 3, steps_done: vec![], phase: "undone".into(), snapshot: Some(last.copy.clone()), old_record: serde_json::to_value(old_record()).unwrap() };
        settings::write_atomic(&inflight_file(&paths), &serde_json::to_vec(&m).unwrap()).unwrap();
        // A state.json that cannot be read makes the bookkeeping fail.
        let state_file = paths.home.join("state.json");
        let good = std::fs::read(&state_file).unwrap();
        std::fs::write(&state_file, b"not json").unwrap();
        let t = Fake::new();
        recover_with(&paths, &Quiet, &t, &|_, _| None);
        let left = inflight_file(&paths).exists();
        std::fs::write(&state_file, good).unwrap();
        let t2 = Fake::new();
        recover_with(&paths, &Quiet, &t2, &|_, _| None);
        let (left2, app) = (inflight_file(&paths).exists(), app_state(&paths));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(left, "kept for a retry");
        assert_eq!(t.calls(), s(&["pause jellyfin"]), "the snapshot stays");
        assert_eq!(t2.calls(), s(&["pause jellyfin", "drop jellyfin update-T", "resume jellyfin"]), "undone: no second rewind");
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
