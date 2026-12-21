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
use crate::catalog::{AppDefinition, Manifest, Moment};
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
pub const IMAGE_ALLOWANCE: u64 = 2 << 30;

/// What the distro keeps free beyond the images and the app's state (`preflight`).
const MARGIN: u64 = 1 << 30;

/// The free room an update of an app whose state holds `state` bytes needs before its pull, as the
/// panel and MCP show it: what `preflight` needs on the Windows volume of the distro's VHDX
/// (`restore::short_of_space`). The distro's own disk needs the same without
/// `backup::SPACE_MARGIN`.
pub fn disk_needed(state: u64) -> u64 {
    crate::restore::restore_bytes(IMAGE_ALLOWANCE.saturating_add(state).saturating_add(MARGIN)).saturating_add(crate::backup::SPACE_MARGIN)
}

/// Bytes app `id`'s state (its subvolume) holds (`du -sxb` in the distro).
pub fn state_bytes(paths: &Paths, id: &str) -> Result<u64, String> {
    let out = shell::distro_script(&paths.distro, STATE_SIZE_SH, &[id]);
    let text = out.text.trim();
    if !out.ok {
        return Err(format!("cannot read the size of {id}'s state: {}", shell::tail(text, 2)));
    }
    text.lines().last().and_then(|l| l.trim().parse().ok()).ok_or_else(|| format!("cannot read the size of {id}'s state: {text}"))
}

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
/// `note` is a code told next to it: `REWIND_HOOK_FAILED` when the rollback itself worked but the
/// app's check after it did not (`text` joins them for the panel and the MCP reply).
#[derive(Debug, PartialEq)]
pub struct Failed {
    pub step: &'static str,
    pub reason: String,
    pub note: Option<&'static str>,
}

impl Failed {
    /// `<reason>; <note>`, the form the panel reads (`errorText`); `redact` applies to the reason.
    pub fn text(&self, redact: impl Fn(&str) -> String) -> String {
        match self.note {
            Some(n) => format!("{}; {n}", redact(&self.reason)),
            None => redact(&self.reason),
        }
    }
}

fn fail(step: &'static str, reason: impl Into<String>) -> Failed {
    Failed { step, reason: reason.into(), note: None }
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
    /// `resume_route` without the re-render a web-port change postponed: for an app whose record
    /// on disk is not (yet) the one its containers run.
    fn open_route(&self, id: &str);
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
    /// failed: the rewind is done all the same. Without `up` (an app the user stopped) the app is
    /// rendered but not started, and the hook is not run.
    fn rewind(&self, id: &str, name: &str, old: &InstallRecord, app_name: &str, claimed: bool, up: bool) -> Result<Option<&'static str>, String>;
    /// Deletes snapshot `name`; a failure is logged (the snapshot ages out later).
    fn drop_snapshot(&self, id: &str, name: &str);
    /// The names of the app's snapshots (`apps::snapshots`).
    fn snapshots(&self, id: &str) -> Result<Vec<String>, String>;
    /// Bytes free on the distro's disk (`/var/lib/konak`).
    fn free_distro(&self) -> Result<u64, String>;
    /// Bytes the app's state (its subvolume) holds.
    fn state_bytes(&self, id: &str) -> Result<u64, String>;
    /// Bytes free for this user on the Windows volume that holds `dir` (or would: the nearest
    /// folder that exists on the way).
    fn free_windows(&self, dir: &std::path::Path) -> Result<u64, String> {
        let existing = dir.ancestors().find(|a| a.is_dir()).ok_or_else(|| format!("no folder on the way to {}", dir.display()))?;
        crate::backup::free_space(existing)
    }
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
    /// `pulled` | `stopped` | `snapshotted` | `rendered` | `commit`; `undoing` | `undone` for an
    /// Undo; `snapshot_gone` once a rollback or Undo found its snapshot missing (`SNAPSHOT_GONE`).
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

/// Removes the operation record; false (logged) when it is still there.
fn unmark(paths: &Paths) -> bool {
    match std::fs::remove_file(inflight_file(paths)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            crate::log(paths, &format!("update: cannot remove {}: {e}", inflight_file(paths).display()));
            false
        }
        _ => true,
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
    // Its rollback at the next start would replace the updated state (and leave the new record).
    if crate::restore::inflight_app(paths).as_deref() == Some(req.id.as_str()) {
        return Err(refuse("restore_unfinished"));
    }
    let state = State::try_load(paths).map_err(|e| fail("check", e))?;
    let app = state.apps.iter().find(|a| a.id == req.id).cloned().ok_or_else(|| refuse("update_not_installed"))?;
    // A user-stopped app is not updated: each step must start it to prove it healthy.
    if app.stopped {
        return Err(refuse("update_app_stopped"));
    }
    let rec = match records::load(paths, &req.id) {
        Ok(Loaded::Known(r)) => r,
        Ok(Loaded::Newer { .. }) => return Err(refuse("update_record_newer")),
        Ok(Loaded::Legacy { .. }) => return Err(refuse("record_legacy")),
        Ok(Loaded::Missing) => return Err(refuse("update_no_record")),
        Err(e) => return Err(refuse(&e)),
    };
    if rec.revision != req.expected_from {
        return Err(refuse("update_changed"));
    }
    // `to` may stop part-way along the chain; every breaking step up to it is still checked.
    let steps = updates::chain(rec.revision, defs, req.to, &req.accepted_breaking).map_err(refuse)?;
    let plan = steps.iter().map(|s| defs.iter().find(|d| d.revision() == s.to).copied()).collect::<Option<Vec<_>>>().ok_or_else(|| refuse("update_target_unknown"))?;
    Ok((plan, rec, app))
}

/// Room for `images` bytes of images not pulled yet, the app's `state` bytes and `MARGIN` more, in
/// the distro and on the Windows volume of its VHDX, with the margins a restore keeps
/// (`restore::short_of_space`): a full volume under the VHDX stops every app's database (btrfs
/// turns the store read-only). The snapshot shares the app's data, but the new revision's
/// migration may rewrite every block of it while the snapshot pins the old ones, so the state's
/// size counts as the worst case. Checked before the pull and again after it (with the images
/// in), before the app is stopped.
fn preflight(paths: &Paths, t: &dyn UpdateTarget, images: u64, state: u64) -> Result<(), Failed> {
    let writes = images.saturating_add(state).saturating_add(MARGIN);
    match crate::restore::short_of_space(paths, writes, &[], &|| t.free_distro(), &|d| t.free_windows(d)) {
        Ok(None) => Ok(()),
        Ok(Some(why)) => {
            crate::log(paths, &format!("update: not enough room: {why} ({images} kept for images, {state} for the app's state)"));
            Err(fail("preflight", "update_no_space"))
        }
        Err(e) => Err(fail("preflight", e)),
    }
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
        recover_with(paths, host, t, &|i, rev| defs.iter().find(|d| d.id() == i && d.revision() == rev).map(|d| (*d).clone()).or_else(|| crate::catalog::definition(i, rev).cloned()));
        if inflight_file(paths).is_file() {
            return Err(fail("check", "update_unfinished"));
        }
    }
    host.step(id, "check");
    let (plan, old, app) = check(paths, req, defs)?;
    // The catalog's definitions have no port: every step renders on the app's own, and the record
    // the update commits keeps it.
    let plan: Vec<Manifest> = plan.iter().map(|d| d.with_port(old.definition.port())).collect();
    host.step(id, "preflight");
    let state = t.state_bytes(id).map_err(|e| fail("preflight", e))?;
    preflight(paths, t, IMAGE_ALLOWANCE, state)?;

    // The app keeps running while the new images come in; a failure here touches nothing.
    host.step(id, "pull");
    for d in &plan {
        t.pull(d).map_err(|e| fail("pull", e))?;
    }
    // The images took their real room now: the margin must still be free.
    preflight(paths, t, 0, state)?;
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
        host.step(id, &format!("render:{}", d.revision()));
        if let Err(e) = t.render(d, &app.name, app.claimed) {
            return Err(roll_back(paths, host, t, &m, &app, fail(render_step(&e), e)));
        }
        m.steps_done.push(d.revision());
        m.phase = "rendered".into();
        if let Err(e) = mark(paths, &m) {
            return Err(roll_back(paths, host, t, &m, &app, fail("render", e)));
        }
        crate::log(paths, &format!("update {id}: revision {} is up and healthy", d.revision()));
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
    record_last_update(paths, &|i, n| t.drop_snapshot(i, n), id, old.revision, req.to, &snapshot, &m.old_record, now());
    t.resume_route(id);
    unmark(paths);
    crate::log(paths, &format!("update {id}: {:?} -> {} done; snapshot {snapshot} kept", old.revision, req.to));
    if snapshots_to_prune(paths, now()) {
        prune_snapshots(paths, t, now());
    }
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
        Err(e) => fail("restart_old", format!("{} failed: {}; starting the old app failed: {e}", failed.step, failed.reason)),
    }
}

/// The install record before the update, written back when the record file holds another.
fn put_back_record(paths: &Paths, old: &InstallRecord) -> Result<(), String> {
    if matches!(records::load(paths, old.definition.id()), Ok(Loaded::Known(r)) if r == *old) {
        return Ok(());
    }
    records::save(paths, old).map_err(|e| format!("the old install record could not be written back: {e}"))
}

/// The app as `state.json` holds it: its name, claim and whether the user stopped it (for a rewind).
fn app_of(paths: &Paths, id: &str) -> Result<InstalledApp, String> {
    let state = State::try_load(paths)?;
    state.apps.into_iter().find(|a| a.id == id).ok_or_else(|| format!("{id} is not in state.json"))
}

/// Rewinds app `m.id` to the operation record's snapshot with the record from before the update
/// (`UpdateTarget::rewind`), and makes sure the record file holds that record. An app the user
/// stopped stays stopped. Its `after_state_rewind`, when it was not run (the app is stopped) or
/// failed, is listed in `rewind` for the app's next start. The note of a failed hook, if any.
fn rewind_to(paths: &Paths, t: &dyn UpdateTarget, m: &Inflight, app: &InstalledApp) -> Result<Option<&'static str>, String> {
    let id = m.id.as_str();
    let snapshot = m.snapshot.as_deref().ok_or("the operation record names no snapshot")?;
    let old = records::decode(m.old_record.clone()).map_err(|e| format!("the old install record in the operation record is unreadable: {e}"))?;
    let note = t.rewind(id, snapshot, &old, &app.name, app.claimed, !app.stopped)?;
    put_back_record(paths, &old)?;
    if let Some(n) = note {
        crate::log(paths, &format!("update {id}: rewound to {snapshot}, but its after_state_rewind failed ({n}); tried again at its next start"));
    }
    let pending = note.is_some() || (app.stopped && old.definition.hook(Moment::AfterRewind).is_some());
    if pending {
        let listed = crate::apps::update_state(paths, |s| {
            if !s.rewind.iter().any(|r| r == id) {
                s.rewind.push(id.to_string());
            }
        });
        if let Err(e) = listed {
            crate::log(paths, &format!("update {id}: its after_state_rewind could not be listed for its next start: {e}"));
        }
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
    match rewind_to(paths, t, m, app) {
        Ok(note) => {
            let unmarked = unmark(paths);
            t.resume_route(id);
            // Only a committed update keeps its snapshot (for Undo). While the record stays, so
            // does its snapshot: the next start rewinds again instead of finding it gone.
            if let Some(s) = m.snapshot.as_ref().filter(|_| unmarked) {
                t.drop_snapshot(id, s);
            }
            crate::log(paths, &format!("update {id}: rolled back to {:?}", m.from));
            Failed { note, ..failed }
        }
        Err(e) => {
            crate::log(paths, &format!("update {id}: ROLLBACK FAILED, the app may be broken; its route stays closed, the snapshot stays and the next start tries again: {e}"));
            fail("rollback", format!("{}: {}; rollback failed: {e}", failed.step, failed.reason))
        }
    }
}

// ---- Undo, retention, skip ---------------------------------------------------------------------

fn unavailable() -> Failed {
    fail("check", "undo_unavailable")
}

fn expired(last: &LastUpdate, now: u64) -> bool {
    now.saturating_sub(last.unix) > UNDO_DAYS * DAY
}

/// The time in an update snapshot's name (`update-<unix>`); None for any other name.
pub(crate) fn update_snapshot_unix(name: &str) -> Option<u64> {
    let digits = name.strip_prefix("update-")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Keeps the new snapshot and the record from before the update for Undo; the app's previous
/// snapshot goes (its Undo would rewind past this update). `unix`: when the update committed,
/// where the Undo window starts.
#[allow(clippy::too_many_arguments)]
fn record_last_update(paths: &Paths, drop_snapshot: &dyn Fn(&str, &str), id: &str, from: Option<u32>, to: u32, snapshot: &str, old_record: &serde_json::Value, unix: u64) {
    let mut previous = None;
    let saved = crate::apps::update_state(paths, |s| {
        if let Some(a) = s.apps.iter_mut().find(|a| a.id == id) {
            if a.skipped_revision.is_some_and(|r| r <= to) {
                a.skipped_revision = None;
            }
            let last = LastUpdate { from, to, unix, snapshot: snapshot.to_string(), old_record: old_record.clone() };
            previous = a.last_update.replace(last).map(|l| l.snapshot);
        }
    });
    match saved {
        Ok(()) => {
            if let Some(old) = previous.filter(|o| o != snapshot) {
                drop_snapshot(id, &old);
            }
        }
        Err(e) => crate::log(paths, &format!("update {id}: the snapshot for Undo could not be recorded: {e}")),
    }
}

/// The app and snapshot the operation record names, if it names one.
fn pending_snapshot(paths: &Paths) -> Option<(String, String)> {
    let m = std::fs::read(inflight_file(paths)).ok().and_then(|b| serde_json::from_slice::<Inflight>(&b).ok())?;
    Some((m.id, m.snapshot?))
}

/// Whether `prune_snapshots` has anything to do: an update older than `UNDO_DAYS` that no unfinished
/// operation names, or no listing of the apps' snapshots for a day (one no `last_update` names
/// ages out by its name). Reads `state.json` only; an unreadable one counts (the prune logs it).
pub fn snapshots_to_prune(paths: &Paths, now: u64) -> bool {
    let Ok(state) = State::try_load(paths) else { return true };
    let pending = pending_snapshot(paths);
    let named = |id: &str, l: &LastUpdate| pending.as_ref().is_some_and(|(i, s)| i == id && *s == l.snapshot);
    now.saturating_sub(state.snapshots_listed_unix) > DAY || state.apps.iter().any(|a| a.last_update.as_ref().is_some_and(|l| expired(l, now) && !named(&a.id, l)))
}

/// Whether the supervisor's tick should prune now (`snapshots_to_prune`), asked at most once an
/// hour (`last_try`, the time of the last yes): a listing that keeps failing is retried hourly,
/// not every tick. Konak stays up for weeks, and an expired snapshot keeps the app's old blocks.
pub fn tick_prune_due(paths: &Paths, now: u64, last_try: &std::sync::atomic::AtomicU64) -> bool {
    use std::sync::atomic::Ordering;
    if now.saturating_sub(last_try.load(Ordering::SeqCst)) < 60 * 60 || !snapshots_to_prune(paths, now) {
        return false;
    }
    last_try.store(now, Ordering::SeqCst);
    true
}

/// Run under the run guard: at start, once a day while Konak runs, and after an update when due.
/// Clears the `last_update` of updates older than `UNDO_DAYS`, then lists the snapshots of every
/// app with state in the distro (installed, or removed with its data kept, in the catalog or not)
/// and deletes each `update-<unix>` older than `UNDO_DAYS`, or dated more than a day ahead, that no
/// `last_update` and no unfinished operation names. What an unfinished operation names stays,
/// however old. A backup snapshot is a leftover (no backup runs under the guard) and goes too.
pub fn prune_snapshots(paths: &Paths, t: &dyn UpdateTarget, now: u64) {
    let pending = pending_snapshot(paths);
    let is_pending = |id: &str, name: &str| pending.as_ref().is_some_and(|(i, s)| i == id && s == name);
    let mut kept: Vec<(String, String)> = vec![];
    let cleared = crate::apps::update_state(paths, |s| {
        for a in &mut s.apps {
            if a.last_update.as_ref().is_some_and(|l| expired(l, now) && !is_pending(&a.id, &l.snapshot)) {
                a.last_update = None;
            }
            if let Some(l) = &a.last_update {
                kept.push((a.id.clone(), l.snapshot.clone()));
            }
        }
    });
    if let Err(e) = cleared {
        crate::log(paths, &format!("update: expired updates not pruned: {e}"));
        return;
    }
    // A removal that kept the data keeps the install record, and the state with its snapshots.
    let ids: Vec<String> = records::apps_with_folders(paths).into_iter().filter(|id| crate::catalog::valid_label(id)).collect();
    let mut listed = true;
    for id in &ids {
        let names = match t.snapshots(id) {
            Ok(n) => n,
            Err(e) => {
                crate::log(paths, &format!("update: the snapshots of {id} could not be listed: {e}"));
                listed = false;
                continue;
            }
        };
        for name in names {
            if name.starts_with("backup-") {
                crate::log(paths, &format!("update {id}: backup snapshot {name} was left by a backup run; deleted"));
                t.drop_snapshot(id, &name);
                continue;
            }
            let old = update_snapshot_unix(&name).is_some_and(|at| at > now + DAY || now.saturating_sub(at) > UNDO_DAYS * DAY);
            if old && !is_pending(id, &name) && !kept.iter().any(|(i, s)| i == id && *s == name) {
                crate::log(paths, &format!("update {id}: snapshot {name} is older than {UNDO_DAYS} days; deleted"));
                t.drop_snapshot(id, &name);
            }
        }
    }
    if listed {
        if let Err(e) = crate::apps::update_state(paths, |s| s.snapshots_listed_unix = now) {
            crate::log(paths, &format!("update: the time of the snapshot listing was not recorded: {e}"));
        }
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
        rewind_to(paths, t, m, &app_of(paths, id)?)?;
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

/// Puts the app back as it was before its last update: rewound to that update's snapshot with the
/// install record kept with it. Refused with `undo_unavailable` (nothing touched) after
/// `UNDO_DAYS`, when the install record is not at the revision that update ended at, when the snapshot is not in the distro any more, when the kept record is
/// unreadable, or without the old definition's images in the distro. Goes through the operation
/// record, so a crash part-way is finished at the next start. Rewinds the app's own state only.
pub fn undo(paths: &Paths, host: &dyn UpdateHost, t: &dyn UpdateTarget, guard: &Guard, id: &str) -> Result<(), Failed> {
    undo_with(paths, host, t, guard, id, now())
}

fn undo_with(paths: &Paths, host: &dyn UpdateHost, t: &dyn UpdateTarget, _guard: &Guard, id: &str, now: u64) -> Result<(), Failed> {
    let _marker = crate::backup::RunMarker::new(paths, "update");
    if inflight_file(paths).is_file() {
        recover_with(paths, host, t, &|i, rev| crate::catalog::definition(i, rev).cloned());
        if inflight_file(paths).is_file() {
            return Err(fail("check", "update_unfinished"));
        }
    }
    host.step(id, "check");
    if crate::restore::inflight_app(paths).as_deref() == Some(id) {
        return Err(fail("check", "restore_unfinished"));
    }
    let state = State::try_load(paths).map_err(|e| fail("check", e))?;
    let app = state.apps.iter().find(|a| a.id == id).ok_or_else(|| fail("check", "update_not_installed"))?;
    let last = app.last_update.clone().filter(|l| !expired(l, now)).ok_or_else(unavailable)?;
    let refuse = |why: String| {
        crate::log(paths, &format!("undo {id}: {why}"));
        unavailable()
    };
    // A newer update whose `last_update` could not be saved leaves this one behind: its snapshot
    // would rewind past the newer update. Only the update the record is at can be undone.
    match records::load(paths, id) {
        Ok(Loaded::Known(r)) if r.revision == Some(last.to) => {}
        Ok(Loaded::Known(r)) => return Err(refuse(format!("the record is at revision {:?}, not {} the kept update ended at", r.revision, last.to))),
        _ => return Err(refuse("the install record is missing, unreadable or of another format".into())),
    }
    match t.snapshots(id) {
        Ok(names) if names.contains(&last.snapshot) => {}
        Ok(_) => return Err(refuse(format!("snapshot {} is not in the distro", last.snapshot))),
        // Most likely passing (the distro busy): its own code, so the panel says to try again.
        Err(e) => {
            crate::log(paths, &format!("undo {id}: the snapshots could not be listed: {e}"));
            return Err(fail("check", "undo_check_failed"));
        }
    }
    let old = records::decode(last.old_record.clone()).map_err(|e| refuse(format!("the record from before the update is unreadable: {e}")))?;
    match t.images_present(&old.definition) {
        Ok(true) => {}
        Ok(false) => return Err(refuse(format!("the images of revision {:?} are not all in the distro", old.revision))),
        Err(e) => return Err(refuse(format!("the images of revision {:?} could not be checked: {e}", old.revision))),
    }
    // `from` is the revision Undo returns to, `to` the one it leaves.
    let m = Inflight { id: id.to_string(), from: last.from, to: last.to, steps_done: vec![], phase: "undoing".into(), snapshot: Some(last.snapshot), old_record: last.old_record };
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

/// An earlier Konak (phase B) kept a full copy of an app's folder before each update in
/// `<home>\update-copies`; nothing uses them now (their Undo is dropped on load,
/// `installer::last_update_or_none`), and each can be as large as a whole database. Deleted at
/// start with a log line, unless an unfinished update of that Konak still names a copy there (its
/// recovery's log names it for a person to look at).
pub fn remove_phase_b_copies(paths: &Paths) {
    let dir = paths.home.join("update-copies");
    if !dir.exists() {
        return;
    }
    let named = std::fs::read(inflight_file(paths)).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()).is_some_and(|v| v["copy"].is_string());
    if named {
        return crate::log(paths, &format!("update: {} is kept: an unfinished update of an earlier Konak names a copy in it", dir.display()));
    }
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => crate::log(paths, &format!("update: deleted {}, the update copies of an earlier Konak", dir.display())),
        Err(e) => crate::log(paths, &format!("update: the update copies of an earlier Konak in {} were not deleted: {e}", dir.display())),
    }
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
    // Deleted with the data, or kept with it until it ages out (`prune_snapshots`).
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
    NoSnapshot,
    /// Konak cannot finish or roll back the update by itself: the snapshot a rollback or Undo needs is
    /// gone, or the definition of the revision it committed to is not in this catalog. Only a
    /// removal with the data deleted (and a restore) or, for a missing definition, a newer Konak ends it.
    Stuck,
}

/// The phase a rollback or Undo is left at when the snapshot it needs is gone: never retried.
const SNAPSHOT_GONE: &str = "snapshot_gone";

/// The app an unfinished update or Undo left with its route closed, and why. A record at its commit
/// is not one: every step passed and the route was resumed (or is at the next start).
pub fn inflight_offline(paths: &Paths) -> Option<(String, Offline)> {
    inflight_offline_with(paths, &|id, rev| crate::catalog::definition(id, rev).is_some())
}

fn inflight_offline_with(paths: &Paths, known: &dyn Fn(&str, u32) -> bool) -> Option<(String, Offline)> {
    let body = std::fs::read(inflight_file(paths)).ok()?;
    let Ok(m) = serde_json::from_slice::<Inflight>(&body) else {
        return inflight_app(paths).map(|id| (id, Offline::NoSnapshot));
    };
    let cause = match (m.phase.as_str(), &m.snapshot) {
        (SNAPSHOT_GONE, _) => Offline::Stuck,
        ("commit", _) if !known(&m.id, m.to) => Offline::Stuck,
        ("commit", _) => return None,
        ("undoing" | "undone", _) => Offline::Undo,
        (_, Some(_)) => Offline::Update,
        (_, None) => Offline::NoSnapshot,
    };
    Some((m.id, cause))
}

/// While Konak runs, before an operation on app `id` is refused with `update_unfinished`: an update
/// of it that reached its commit, but whose record could not be saved at start, saves it now and is
/// finished. Its route is open already (`open_route`); a re-render a web-port change postponed
/// stays listed for the next start. Any other phase waits for the next start. Not while a run holds
/// the run guard: another app's update may be finishing this one. Whether it finished.
pub fn retry_commit(paths: &Paths, id: &str) -> bool {
    let Ok(_guard) = crate::backup::Guard::acquire(crate::backup::RECOVER_OP) else { return false };
    let drop = |i: &str, name: &str| {
        if let Err(e) = crate::apps::snapshot_delete(paths, i, name) {
            crate::log(paths, &format!("update {i}: snapshot {name} not deleted: {e}"));
        }
    };
    retry_commit_with(paths, id, &|i, rev| crate::catalog::definition(i, rev).cloned(), &drop)
}

fn retry_commit_with(paths: &Paths, id: &str, def_of: &dyn Fn(&str, u32) -> Option<Manifest>, drop: &dyn Fn(&str, &str)) -> bool {
    let Some(m) = std::fs::read(inflight_file(paths)).ok().and_then(|b| serde_json::from_slice::<Inflight>(&b).ok()) else { return false };
    if m.id != id || m.phase != "commit" {
        return false;
    }
    let old_port = records::decode(m.old_record.clone()).ok().map(|r| r.definition.port());
    let def = def_of(id, m.to).map(|d| match old_port {
        Some(p) => d.with_port(p),
        None => d,
    });
    if let Err(e) = save_commit(paths, &m, def) {
        crate::log(paths, &format!("update {id}: the record of revision {} could not be saved again: {e}", m.to));
        return false;
    }
    if let Some(snapshot) = &m.snapshot {
        let unix = update_snapshot_unix(snapshot).unwrap_or_else(now);
        record_last_update(paths, drop, id, m.from, m.to, snapshot, &m.old_record, unix);
    }
    crate::log(paths, &format!("update {id}: an update had reached its commit; the record of revision {} is saved now", m.to));
    unmark(paths);
    true
}

/// The record of revision `m.to` (`def`) saved for an update at its commit, keeping the content
/// folders of the record from before it.
fn save_commit(paths: &Paths, m: &Inflight, def: Option<Manifest>) -> Result<(), String> {
    let id = &m.id;
    let d = def.ok_or_else(|| format!("revision {} is not in this catalog", m.to))?;
    let rec = records::from_catalog(&d);
    let (rec, _lease) = match records::decode(m.old_record.clone()) {
        Ok(old) => (rec.keeping(paths, &old), None),
        Err(e) => {
            crate::log(paths, &format!("update {id}: the old install record in the operation record is unreadable ({e}); the content folders start from the defaults"));
            // The record file still holds the app's record from before the update, whose
            // port `port_for` keeps.
            let lease = crate::apps::port_for(paths, id, None)?;
            (records::InstallRecord { definition: rec.definition.with_port(lease.port), ..rec }, Some(lease))
        }
    };
    records::save(paths, &rec)
}

/// `def_of`: a catalog definition by app and revision; it is given the port of the operation
/// record's old record here (the catalog's have none).
fn recover_with(paths: &Paths, host: &dyn UpdateHost, t: &dyn UpdateTarget, def_of: &dyn Fn(&str, u32) -> Option<Manifest>) -> Option<String> {
    let body = std::fs::read(inflight_file(paths)).ok()?;
    let Ok(m) = serde_json::from_slice::<Inflight>(&body) else {
        // Without the phase and the snapshot nothing tells whether the app's state was migrated half
        // way: the app stays offline with the record kept (the panel's `no_snapshot` notice says to
        // remove it with its data and restore it). A record that does not even name its app is removed.
        let Some(id) = inflight_app(paths) else {
            crate::log(paths, "update: the record of an unfinished update is unreadable and names no app; removed");
            unmark(paths);
            return None;
        };
        t.pause_route(&id);
        crate::log(paths, &format!("update {id}: THE RECORD OF ITS UNFINISHED UPDATE IS UNREADABLE; the app stays offline. Remove it with its data deleted, then restore it from a backup"));
        return Some(id);
    };
    let id = m.id.clone();
    let old_port = records::decode(m.old_record.clone()).ok().map(|r| r.definition.port());
    let def_of = |i: &str, rev: u32| def_of(i, rev).map(|d| match old_port {
        Some(port) if i == id => d.with_port(port),
        _ => d,
    });
    host.step(&id, "recover");
    // A record of an earlier Konak (phase B) names the copy it took instead of a snapshot.
    let copy = serde_json::from_slice::<serde_json::Value>(&body).ok().and_then(|v| v["copy"].as_str().map(String::from)).unwrap_or_else(|| "none".into());
    // A rollback or Undo whose snapshot is gone can never rewind: its containers are not taken down
    // at every start for a revert that fails. A listing that fails says nothing; the rewind is tried.
    let needs_snapshot = matches!(m.phase.as_str(), "snapshotted" | "rendered" | "undoing");
    if let (true, Some(snapshot)) = (needs_snapshot, &m.snapshot) {
        if t.snapshots(&id).is_ok_and(|names| !names.contains(snapshot)) {
            t.pause_route(&id);
            crate::log(paths, &format!("update {id}: THE SNAPSHOT {snapshot} THAT THE UNFINISHED {} NEEDS IS GONE; the app stays offline and is not tried again. Remove it with its data deleted, then restore it from a backup", if m.phase == "undoing" { "UNDO" } else { "UPDATE" }));
            if let Err(e) = mark(paths, &Inflight { phase: SNAPSHOT_GONE.into(), ..m.clone() }) {
                crate::log(paths, &format!("update {id}: the missing snapshot could not be recorded: {e}"));
            }
            return Some(id);
        }
    }
    match (m.phase.as_str(), &m.snapshot) {
        (SNAPSHOT_GONE, _) => {
            t.pause_route(&id);
            crate::log(paths, &format!("update {id}: offline: the snapshot its unfinished update or Undo needs is gone; remove the app with its data deleted, then restore it from a backup"));
        }
        // Every step passed but this catalog lacks the revision the app's state was migrated to:
        // saving no record would leave the old revision's record on the new state. The app stays
        // offline with the operation record kept, which a Konak with that revision finishes.
        ("commit", _) if def_of(&id, m.to).is_none() => {
            t.pause_route(&id);
            crate::log(paths, &format!("update {id}: AN UPDATE HAD REACHED ITS COMMIT, BUT REVISION {} IS NOT IN THIS CATALOG; the app stays offline until a Konak that has it starts, or it is removed with its data deleted", m.to));
        }
        ("commit", _) => {
            // Every step passed: only the record of the last one may be missing.
            let saved = save_commit(paths, &m, def_of(&id, m.to));
            match &saved {
                Ok(()) => {
                    if let Some(snapshot) = &m.snapshot {
                        // The update committed before this start: the window runs from its snapshot.
                        let unix = update_snapshot_unix(snapshot).unwrap_or_else(now);
                        record_last_update(paths, &|i, n| t.drop_snapshot(i, n), &id, m.from, m.to, snapshot, &m.old_record, unix);
                    }
                    crate::log(paths, &format!("update {id}: an update had reached its commit; the record of revision {} is saved now", m.to));
                }
                Err(e) => crate::log(paths, &format!("update {id}: the record of revision {} could not be saved at start: {e}", m.to)),
            }
            // A save that failed is tried again at the next start. Until then the record on disk
            // is the old revision's: a re-render a web-port change postponed would render it over
            // the migrated state, so it waits for the save (the app stays listed for it).
            if saved.is_ok() {
                t.resume_route(&id);
                unmark(paths);
            } else {
                t.open_route(&id);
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
        // An earlier Konak's Undo (phase B, from its copy): no snapshot to rewind to, and nothing
        // here can finish it. Logged and cleared, so it never blocks every app's update and Undo.
        ("undoing" | "undone", None) => {
            crate::log(paths, &format!("update {id}: AN UNFINISHED UNDO NAMES NO SNAPSHOT (an earlier Konak's; its copy: {copy}); it is cleared and the app is left as it is"));
            unmark(paths);
            t.resume_route(&id);
        }
        // An earlier Konak's update (phase B) after its copy: the compose on disk is the new
        // revision's and the state may be migrated, under the old record. Never started as it is:
        // the route stays closed (no snapshot) and the record stays.
        ("copied" | "rendered" | "snapshotted", None) => {
            t.pause_route(&id);
            crate::log(paths, &format!("update {id}: AN UNFINISHED UPDATE (phase {}) HAS NO SNAPSHOT; its route stays closed. The copy an earlier Konak took before it: {copy}", m.phase));
        }
        ("snapshotted" | "rendered", Some(snapshot)) => {
            t.pause_route(&id);
            match app_of(paths, &id).and_then(|app| rewind_to(paths, t, &m, &app)) {
                Ok(_) => {
                    let unmarked = unmark(paths);
                    t.resume_route(&id);
                    // While the record stays, so does its snapshot (see `roll_back`).
                    if unmarked {
                        t.drop_snapshot(&id, snapshot);
                    }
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

/// The bytes app `$1`'s state holds (its subvolume; nothing mounted below it is counted).
const STATE_SIZE_SH: &str = r#"set -euo pipefail
id="$1"
[[ "$id" =~ ^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$ ]] || { echo "bad app id: $id" >&2; exit 2; }
du -sxb "/var/lib/konak/apps/$id" </dev/null | cut -f1
"#;

/// Stops and removes app `$1`'s containers before its rewind, the way app-restore.sh's
/// `remove_containers` does: `down --remove-orphans` from its compose file when there is one (so a
/// service only the new revision has goes too), then whatever still carries the project label. It
/// never needs the app folder: Konak may have ended inside storage.sh revert, between its delete
/// and its rename, and only the revert that follows puts the folder back. A render of the app that
/// outlived Konak's wsl.exe (it holds the app's lock, app-lock.sh) is ended first, and the lock is
/// held while the containers go. KONAK_APPS_DIR only exists so the script can be tested outside the
/// distro.
pub(crate) const DOWN_SH: &str = concat!(
    include_str!("../scripts/app-lock.sh"),
    r#"set -euo pipefail
id="$1"
[[ "$id" =~ ^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$ ]] || { echo "bad app id: $id" >&2; exit 2; }
stop_running
dir="${KONAK_APPS_DIR:-/var/lib/konak/apps}/$id"
export DOCKER_HOST=unix:///run/podman/podman.sock
unset COMPOSE_FILE COMPOSE_PATH_SEPARATOR
label="label=com.docker.compose.project=$id"
if [ -f "$dir/compose.yml" ]; then
  # Up to a minute per container for a clean database shutdown; what it leaves, the label finds.
  (cd "$dir" && docker-compose -f compose.yml -p "$id" down --remove-orphans -t 60 </dev/null) || echo "compose down of $id failed; removing its containers by label" >&2
fi
# A listing that fails is an error (set -e), never an empty list.
cs=$(podman ps -aq --filter "$label" </dev/null)
for c in $cs; do podman rm -f -t 60 "$c" </dev/null >/dev/null; done
for n in $(podman network ls -q --filter "$label" </dev/null); do podman network rm -f "$n" </dev/null >/dev/null; done
echo down
"#
);

const IMAGES_SH: &str = r#"set -euo pipefail
for ref in "$@"; do
  [[ "$ref" =~ ^[A-Za-z0-9][A-Za-z0-9._/:@-]*$ ]] || { echo "bad image reference: $ref" >&2; exit 2; }
  podman image exists "$ref" </dev/null || { echo missing; exit 0; }
done
echo present
"#;

/// Logs a pull's tail and turns it into the pull's result; `r` masks what the registry or podman
/// printed (a URL with credentials, an app's secret) before it reaches the log or the panel.
fn pull_outcome(paths: &Paths, def: &Manifest, out: &shell::Out, r: &crate::redact::Redactor) -> Result<(), String> {
    crate::log(paths, &format!("update {}: pull of revision {}: {}", def.id(), def.revision(), r.apply(&shell::tail(&out.text, 2))));
    out.ok.then_some(()).ok_or_else(|| format!("pull of {} revision {} failed: {}", def.id(), def.revision(), r.apply(&shell::tail(&out.text, 4))))
}

impl UpdateTarget for DistroUpdateTarget<'_> {
    fn pull(&self, def: &Manifest) -> Result<(), String> {
        let mut refs = crate::catalog::compose_image_refs(def.compose());
        refs.sort();
        refs.dedup();
        if refs.is_empty() {
            return Ok(());
        }
        let args: Vec<&str> = refs.iter().map(String::as_str).collect();
        let out = shell::distro_script(&self.0.distro, PULL_SH, &args);
        pull_outcome(self.0, def, &out, &crate::redact::Redactor::load(self.0))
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
    fn open_route(&self, id: &str) {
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
    fn rewind(&self, id: &str, name: &str, old: &InstallRecord, app_name: &str, claimed: bool, up: bool) -> Result<Option<&'static str>, String> {
        // The new revision's containers go first: none may write into the state while it is swapped.
        let down = shell::distro_script(&self.0.distro, DOWN_SH, &[id]);
        if !down.ok {
            return Err(format!("down of {id} failed: {}", shell::tail(&down.text, 6)));
        }
        crate::apps::revert(self.0, id, name)?;
        // The record first: the render writes the mounts from its definition and `storage_paths`.
        put_back_record(self.0, old)?;
        // `post_rename` runs here on every rewind, even with the name unchanged: the state put back
        // may hold the address from before a later rename, and the hook is safe to run again.
        crate::apps::render_restored(self.0, &old.definition, app_name, claimed, up, &std::collections::BTreeMap::new())?;
        // A stopped app's hook waits for its start (`rewind_to` lists it).
        let Some(hook) = old.definition.hook(Moment::AfterRewind).filter(|_| up) else { return Ok(None) };
        match crate::apps::run_hook(self.0, &old.definition, hook) {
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
    fn snapshots(&self, id: &str) -> Result<Vec<String>, String> {
        crate::apps::snapshots(self.0, id)
    }
    fn free_distro(&self) -> Result<u64, String> {
        let out = shell::distro_script(&self.0.distro, FREE_SH, &[]);
        let text = out.text.trim();
        if !out.ok {
            return Err(format!("cannot read the distro's free space: {}", shell::tail(text, 2)));
        }
        text.lines().last().and_then(|l| l.trim().parse().ok()).ok_or_else(|| format!("cannot read the distro's free space: {text}"))
    }
    fn state_bytes(&self, id: &str) -> Result<u64, String> {
        state_bytes(self.0, id)
    }
    fn images_present(&self, def: &Manifest) -> Result<bool, String> {
        let mut refs = crate::catalog::compose_image_refs(def.compose());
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
        /// What `free_windows` answers; every folder it was asked about.
        free_windows: u64,
        windows_dirs: RefCell<Vec<std::path::PathBuf>>,
        /// `render` of the last step writes a record of a newer format here, so the commit's save fails.
        spoil_record: Option<Paths>,
        /// `render` makes `state.json` in this home unreadable, so the commit's `last_update` save fails.
        spoil_state: Option<Paths>,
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
        /// What `snapshots` lists, as (app, name); `list_fails` makes it fail.
        listed: Vec<(String, String)>,
        list_fails: bool,
        /// Every `drop_snapshot` as `<id> <name>`, the name as given.
        dropped: RefCell<Vec<String>>,
        /// What `state_bytes` answers.
        state_bytes: u64,
        /// The port of every definition `render` was given.
        ports: RefCell<Vec<u16>>,
    }

    impl Fake {
        fn new() -> Self {
            Fake { calls: RefCell::new(vec![]), fail: vec![], free_distro: 100 << 30, free_windows: 100 << 30, windows_dirs: RefCell::new(vec![]), spoil_record: None, spoil_state: None, images_missing: false, after_pull_distro: None, watch_phase: None, rewound: RefCell::new(vec![]), hook: false, hook_fails: false, listed: vec![], list_fails: false, dropped: RefCell::new(vec![]), state_bytes: 0, ports: RefCell::new(vec![]) }
        }
        /// A fake whose `snapshots` lists `names` of the test app.
        fn holding(names: &[&str]) -> Self {
            Fake { listed: names.iter().map(|n| (ID.to_string(), n.to_string())).collect(), ..Fake::new() }
        }
        fn dropped(&self) -> Vec<String> {
            self.dropped.borrow().clone()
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
            self.call(format!("pull {}", def.revision()))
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
        fn open_route(&self, id: &str) {
            let _ = self.call(format!("open {id}"));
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
            if let Some(p) = &self.spoil_state {
                std::fs::write(p.state_file(), b"not json").unwrap();
            }
            if let Some(p) = &self.spoil_record {
                std::fs::write(records::path(p, ID).unwrap(), br#"{"format":99,"definition":{"port":17150,"health_path":"/"}}"#).unwrap();
            }
            self.ports.borrow_mut().push(def.port());
            self.call(format!("render {}", def.revision()))
        }
        fn rewind(&self, id: &str, name: &str, old: &InstallRecord, app_name: &str, claimed: bool, up: bool) -> Result<Option<&'static str>, String> {
            assert_eq!((app_name, claimed), ("films", true));
            self.rewound.borrow_mut().push(old.clone());
            self.call(format!("rewind {id} {}{}", norm(name), if up { "" } else { " stopped" }))?;
            if self.hook && up {
                self.calls.borrow_mut().push("hook".into());
                if self.hook_fails {
                    return Ok(Some(REWIND_HOOK_FAILED));
                }
            }
            Ok(None)
        }
        fn drop_snapshot(&self, id: &str, name: &str) {
            self.dropped.borrow_mut().push(format!("{id} {name}"));
            let _ = self.call(format!("drop {id} {}", norm(name)));
        }
        fn snapshots(&self, id: &str) -> Result<Vec<String>, String> {
            if self.list_fails {
                return Err("snapshots failed".into());
            }
            Ok(self.listed.iter().filter(|(i, _)| i == id).map(|(_, n)| n.clone()).collect())
        }
        fn free_distro(&self) -> Result<u64, String> {
            let pulled = self.calls.borrow().iter().any(|c| c.starts_with("pull "));
            Ok(self.after_pull_distro.filter(|_| pulled).unwrap_or(self.free_distro))
        }
        fn state_bytes(&self, _: &str) -> Result<u64, String> {
            Ok(self.state_bytes)
        }
        fn free_windows(&self, dir: &std::path::Path) -> Result<u64, String> {
            self.windows_dirs.borrow_mut().push(dir.to_path_buf());
            Ok(self.free_windows)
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
    /// The port the app got at install; the catalog's definitions (`chain`) have none.
    const PORT: u16 = 17150;

    fn def(revision: u32, from: Option<u32>, breaking: bool) -> Manifest {
        let mut m = crate::catalog::get(ID).unwrap().clone();
        m.definition_mut().revision = revision;
        m.definition_mut().from = from;
        m.definition_mut().breaking = breaking;
        // A content entry, whose folder an update must keep.
        m.definition_mut().storage.insert("FILES".into(), crate::catalog::Storage::Content { owner: 1000, mode: "0770".into() });
        m
    }

    /// Revisions 1 -> 2 -> 3, with 3 breaking.
    fn chain() -> Vec<Manifest> {
        vec![def(1, None, false), def(2, Some(1), false), def(3, Some(2), true)]
    }

    /// A set-up Konak with the app installed at revision 1 and a backup password.
    fn konak(tag: &str) -> Paths {
        let paths = crate::settings::tests::temp_paths(&format!("update-{tag}"));
        let st = State { done: true, apps: vec![InstalledApp { id: ID.into(), name: "films".into(), installed_unix: 1, claimed: true, stopped: false, last_update: None, skipped_revision: None }], ..State::default() };
        st.save(&paths);
        records::save(&paths, &records::from_catalog(&chain()[0].with_port(PORT))).unwrap();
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
            let mut rec = records::from_catalog(&chain()[0].with_port(PORT));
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
        let def_of = |_: &str, rev: u32| defs.iter().find(|d| d.revision() == rev).cloned();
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

    /// The port is the app's, not the catalog's: every step renders on the record's port, and the
    /// record the update commits keeps it.
    #[test]
    fn an_update_keeps_the_apps_port() {
        let paths = konak("keeps-port");
        let t = Fake::new();
        let r = go(&paths, &t, &req(3, &[3]));
        let after = records::load(&paths, ID);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(r.is_ok(), "{r:?}");
        assert!(chain().iter().all(|d| d.port() == 0), "the catalog's definitions have no port");
        assert_eq!(*t.ports.borrow(), [PORT, PORT], "every step");
        let Ok(Loaded::Known(after)) = after else { panic!("{after:?}") };
        assert_eq!((after.revision, after.definition.port()), (Some(3), PORT));
    }

    /// An app installed before 2026-11-27 holds a port of the old block: an update and a rollback
    /// keep it (the real render's `port_of` accepts it: `apps::a_record_on_an_old_block_port_is_rendered_on_it`).
    #[test]
    fn an_update_and_a_rollback_keep_an_old_block_port() {
        let old_block = |tag: &str| {
            let paths = konak(tag);
            records::save(&paths, &records::from_catalog(&chain()[0].with_port(47101))).unwrap();
            paths
        };
        let (paths, paths2) = (old_block("old-block-update"), old_block("old-block-rollback"));
        let (t, t2) = (Fake::new(), Fake::failing(&["render 3"]));
        let (r, r2) = (go(&paths, &t, &req(3, &[3])), go(&paths2, &t2, &req(3, &[3])));
        let (after, after2) = (records::load(&paths, ID), records::load(&paths2, ID));
        let _ = std::fs::remove_dir_all(&paths.home);
        let _ = std::fs::remove_dir_all(&paths2.home);
        assert!(r.is_ok() && r2.is_err(), "{r:?}");
        assert_eq!(*t.ports.borrow(), [47101, 47101]);
        assert!(matches!(after, Ok(Loaded::Known(r)) if r.definition.port() == 47101 && r.revision == Some(3)));
        assert_eq!(t2.rewound.borrow().iter().map(|r| r.definition.port()).collect::<Vec<_>>(), [47101]);
        assert!(matches!(after2, Ok(Loaded::Known(r)) if r.definition.port() == 47101 && r.revision == Some(1)));
    }

    /// A failed step rolls back to the record from before the update, rendered on its port.
    #[test]
    fn a_rollback_renders_the_old_port() {
        let paths = konak("rollback-port");
        let t = Fake::failing(&["render 3"]);
        let r = go(&paths, &t, &req(3, &[3]));
        let after = records::load(&paths, ID);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(r.is_err());
        assert_eq!(*t.ports.borrow(), [PORT, PORT]);
        assert_eq!(t.rewound.borrow().iter().map(|r| r.definition.port()).collect::<Vec<_>>(), [PORT]);
        assert!(matches!(after, Ok(Loaded::Known(r)) if r.definition.port() == PORT && r.revision == Some(1)));
    }

    /// At start, an update that reached its commit is saved on the port of the operation record's
    /// old record; when that one cannot be read, on the port of the record still on disk.
    #[test]
    fn recovery_gives_the_definition_the_old_records_port() {
        let defs = chain();
        let def_of = |_: &str, rev: u32| defs.iter().find(|d| d.revision() == rev).cloned();
        let commit = |paths: &Paths, old: serde_json::Value| {
            let m = Inflight { id: ID.into(), from: Some(1), to: 3, steps_done: vec![2, 3], phase: "commit".into(), snapshot: None, old_record: old };
            settings::write_atomic(&inflight_file(paths), &serde_json::to_vec(&m).unwrap()).unwrap();
            recover_with(paths, &Quiet, &Fake::new(), &def_of);
            match records::load(paths, ID) {
                Ok(Loaded::Known(r)) => (r.revision, r.definition.port()),
                other => panic!("{other:?}"),
            }
        };
        let paths = konak("recover-port");
        let from_marker = commit(&paths, serde_json::to_value(records::from_catalog(&chain()[0].with_port(17111))).unwrap());
        let paths2 = konak("recover-port-unreadable");
        let from_disk = commit(&paths2, serde_json::json!({"format": 3, "oops": true}));
        let _ = std::fs::remove_dir_all(&paths.home);
        let _ = std::fs::remove_dir_all(&paths2.home);
        assert_eq!(from_marker, (Some(3), 17111));
        assert_eq!(from_disk, (Some(3), PORT));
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
        assert_eq!(last.map(|l| l.snapshot), Some(o.snapshot.clone()), "kept for Undo");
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
        assert_eq!(*t.rewound.borrow(), [records::from_catalog(&chain()[0].with_port(PORT))], "the record from before the update");
        assert_eq!((rev, inflight), (Some(1), false), "the old record, no operation record");
        assert!(last.is_none(), "nothing to undo");
    }

    #[test]
    fn a_rewind_runs_the_hook_before_the_route_resumes() {
        let paths = konak("rewind-hook");
        let t = Fake { hook: true, ..Fake::failing(&["render 2"]) };
        let r = go(&paths, &t, &req(2, &[]));
        let listed = State::load(&paths).rewind;
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(!r.unwrap_err().reason.contains(REWIND_HOOK_FAILED));
        assert!(listed.is_empty(), "{listed:?}");
        assert_eq!(t.calls()[4..], s(&["render 2", "rewind jellyfin update-T", "hook", "resume jellyfin", "drop jellyfin update-T"]));
    }

    /// A hook that fails after the rewind is told as a note; the rewind still counts as done, so
    /// the route resumes and the operation record goes.
    #[test]
    fn a_failed_hook_still_resumes_with_a_note() {
        let paths = konak("rewind-hook-fails");
        let t = Fake { hook: true, hook_fails: true, ..Fake::failing(&["render 2"]) };
        let r = go(&paths, &t, &req(2, &[]));
        let (rev, inflight, listed) = (revision(&paths), inflight_file(&paths).exists(), State::load(&paths).rewind);
        let _ = std::fs::remove_dir_all(&paths.home);
        let f = r.unwrap_err();
        assert_eq!(f.step, "render");
        assert!(f.reason.starts_with("render 2 failed") && !f.reason.contains(REWIND_HOOK_FAILED), "{f:?}");
        assert_eq!(f.note, Some(REWIND_HOOK_FAILED));
        assert_eq!(f.text(str::to_string), format!("{}; {REWIND_HOOK_FAILED}", f.reason), "the panel's form");
        assert_eq!(t.calls()[5..], s(&["rewind jellyfin update-T", "hook", "resume jellyfin", "drop jellyfin update-T"]));
        assert_eq!((rev, inflight), (Some(1), false));
        assert_eq!(listed, [ID], "the hook is tried again at the app's next start");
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
            fn open_route(&self, id: &str) { self.0.open_route(id) }
            fn stop(&self, id: &str) -> Result<(), String> { self.0.stop(id) }
            fn start_old(&self, id: &str) -> Result<(), String> { self.0.start_old(id) }
            fn snapshot(&self, id: &str, name: &str) -> Result<(), String> { self.0.snapshot(id, name) }
            fn render(&self, d: &Manifest, n: &str, c: bool) -> Result<(), String> { self.0.render(d, n, c).map_err(|_| self.1.to_string()) }
            fn rewind(&self, id: &str, name: &str, old: &InstallRecord, n: &str, c: bool, up: bool) -> Result<Option<&'static str>, String> { self.0.rewind(id, name, old, n, c, up) }
            fn drop_snapshot(&self, id: &str, name: &str) { self.0.drop_snapshot(id, name) }
            fn snapshots(&self, id: &str) -> Result<Vec<String>, String> { self.0.snapshots(id) }
            fn free_distro(&self) -> Result<u64, String> { self.0.free_distro() }
            fn state_bytes(&self, id: &str) -> Result<u64, String> { self.0.state_bytes(id) }
            fn free_windows(&self, d: &std::path::Path) -> Result<u64, String> { self.0.free_windows(d) }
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
        assert_eq!(offline, Some(("jellyfin".into(), Offline::NoSnapshot)));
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

    /// A restore of the app whose rollback failed (its marker stays for the next start): neither an
    /// update nor an Undo runs on the data that rollback will replace.
    #[test]
    fn an_unfinished_restore_of_the_app_refuses_update_and_undo() {
        let paths = konak("restore-pending");
        std::fs::write(paths.home.join("restore-inflight.json"), r#"{"app":"jellyfin","had_old":true,"old":null,"phase":"restore"}"#).unwrap();
        let t = Fake::new();
        let r = go(&paths, &t, &req(2, &[]));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.unwrap_err(), fail("check", "restore_unfinished"));
        assert!(t.calls().is_empty());
        let (paths, unix) = updated("undo-restore-pending");
        std::fs::write(paths.home.join("restore-inflight.json"), r#"{"app":"jellyfin","had_old":true,"old":null,"phase":"restore"}"#).unwrap();
        let t = Fake::holding(&[&kept(&paths)]);
        let u = undo_go(&paths, &t, unix + 60);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(u.unwrap_err(), fail("check", "restore_unfinished"));
        assert!(t.calls().is_empty(), "{:?}", t.calls());
    }

    /// A record a newer Konak wrote is refused with its own text: the person is told why an update
    /// cannot run, not the settings text `record_newer` gives elsewhere.
    #[test]
    fn a_record_of_a_newer_konak_refuses_the_update_with_its_own_code() {
        let paths = konak("record-newer");
        let file = paths.records_dir().join("jellyfin.json");
        let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        v["format"] = serde_json::json!(999);
        std::fs::write(&file, serde_json::to_vec(&v).unwrap()).unwrap();
        let t = Fake::new();
        let r = go(&paths, &t, &req(2, &[]));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.unwrap_err(), fail("check", "update_record_newer"));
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

    /// What a failed pull printed is masked before the log and the error that reaches the panel.
    #[test]
    fn a_pull_tail_is_redacted_before_it_is_logged() {
        let paths = konak("pull-redact");
        let out = shell::Out { ok: false, code: Some(125), text: "trying https://user:hunter2pass@registry.test/v2/\nError: denied for a0b1c2d3e4f5secretvalue\n".into() };
        let r = crate::redact::Redactor::new(vec!["a0b1c2d3e4f5secretvalue".into()]);
        let got = pull_outcome(&paths, &chain()[1], &out, &r);
        let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&paths.home);
        let err = got.unwrap_err();
        for text in [log.as_str(), err.as_str()] {
            assert!(!text.contains("hunter2pass") && !text.contains("a0b1c2d3e4f5secretvalue"), "{text}");
            assert!(text.contains("Error: denied"), "{text}");
        }
    }

    /// Audit T-F3: the real target's pull masks with the installed apps' own secret values (read
    /// from the distro), not only with the generic patterns.
    #[test]
    fn the_distro_targets_pull_masks_the_apps_secrets() {
        let paths = konak("pull-redact-wired");
        let name = crate::redact::secret_names(&paths).remove(0);
        // The shape Konak generates (`redact::env_values`).
        let secret = "a0b1c2d3".repeat(8);
        let (env, said) = (format!("{name}={secret}\n"), format!("Error: denied for {secret}\n"));
        let _fake = shell::fake::distro(move |script, _| match script == PULL_SH {
            true => shell::Out { ok: false, code: Some(125), text: said.clone() },
            false => shell::Out { ok: true, code: Some(0), text: env.clone() },
        });
        let target = DistroUpdateTarget(&paths, Supervisor::new(paths.clone()));
        let err = target.pull(&chain()[1]).unwrap_err();
        let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&paths.home);
        for text in [log.as_str(), err.as_str()] {
            assert!(text.contains("Error: denied") && !text.contains(&secret), "{text}");
        }
    }

    /// An app with no state needs room for the images only: `images + MARGIN` and the distro's
    /// margin free is enough in the distro, one byte less is not.
    #[test]
    fn preflight_counts_images_and_the_margin() {
        let paths = konak("preflight");
        let at = |free: u64| preflight(&paths, &Fake { free_distro: free, ..Fake::new() }, GIB, 0);
        let need = crate::restore::restore_bytes(GIB + MARGIN);
        let (more, boundary, short) = (at(need + GIB), at(need), at(need - 1));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(need, 3 * GIB, "the images, MARGIN and the distro's margin");
        assert_eq!((more, boundary), (Ok(()), Ok(())));
        assert_eq!(short, Err(fail("preflight", "update_no_space")));
    }

    /// Before the pull, room for the images not pulled yet, in the distro and on the Windows volume
    /// of its VHDX (which the pull and the new revision's writes grow): nothing is pulled or stopped
    /// without it. What the panel and MCP show (`disk_needed`) is exactly what that volume needs.
    #[test]
    fn no_space_refused_before_anything() {
        let paths = konak("space");
        let need = crate::restore::restore_bytes(IMAGE_ALLOWANCE + MARGIN);
        // Pinned: the panel and MCP show this room before an update; a change is a decision.
        assert_eq!(need, 4 * GIB, "IMAGE_ALLOWANCE (2 GiB), MARGIN and the distro's margin");
        let t = Fake { free_distro: need - 1, ..Fake::new() };
        let short = go(&paths, &t, &req(2, &[]));
        let t2 = Fake { free_distro: need, ..Fake::new() };
        let enough = go(&paths, &t2, &req(2, &[]));
        let paths2 = konak("space-windows");
        let w = Fake { free_windows: disk_needed(0) - 1, ..Fake::new() };
        let short_windows = go(&paths2, &w, &req(2, &[]));
        let w2 = Fake { free_windows: disk_needed(0), ..Fake::new() };
        let enough_windows = go(&paths2, &w2, &req(2, &[]));
        let _ = std::fs::remove_dir_all(&paths.home);
        let _ = std::fs::remove_dir_all(&paths2.home);
        assert_eq!(short.unwrap_err(), fail("preflight", "update_no_space"));
        assert!(t.calls().is_empty(), "nothing pulled or stopped");
        assert!(enough.is_ok(), "exactly enough is enough: {enough:?}");
        assert_eq!(short_windows.unwrap_err(), fail("preflight", "update_no_space"));
        assert!(w.calls().is_empty(), "nothing pulled or stopped");
        assert!(enough_windows.is_ok(), "exactly enough is enough: {enough_windows:?}");
        assert_eq!(w2.windows_dirs.borrow()[0], paths2.distro_dir(), "the volume of the distro's VHDX");
    }

    /// The new revision may rewrite every block of the app's state while the snapshot holds the old
    /// ones: the state's size counts on top of the images and the margin, in the distro and on the
    /// VHDX's Windows volume, before the pull and after it.
    #[test]
    fn the_apps_state_counts_as_growth() {
        let state = 5 * GIB;
        let paths = konak("space-state");
        let t = Fake { state_bytes: state, free_distro: crate::restore::restore_bytes(IMAGE_ALLOWANCE + MARGIN), ..Fake::new() };
        let short = go(&paths, &t, &req(2, &[]));
        let t2 = Fake { state_bytes: state, free_distro: crate::restore::restore_bytes(IMAGE_ALLOWANCE + state + MARGIN), ..Fake::new() };
        let enough = go(&paths, &t2, &req(2, &[]));
        let paths2 = konak("space-state-windows");
        // What the panel and MCP show for this app (`disk_needed(state)`) is exactly what it needs.
        let w = Fake { state_bytes: state, free_windows: disk_needed(state) - 1, ..Fake::new() };
        let short_windows = go(&paths2, &w, &req(2, &[]));
        let w2 = Fake { state_bytes: state, free_windows: disk_needed(state), ..Fake::new() };
        let enough_windows = go(&paths2, &w2, &req(2, &[]));
        let paths3 = konak("space-state-after-pull");
        let p = Fake { state_bytes: state, after_pull_distro: Some(crate::restore::restore_bytes(MARGIN)), ..Fake::new() };
        let short_after = go(&paths3, &p, &req(2, &[]));
        for h in [&paths.home, &paths2.home, &paths3.home] {
            let _ = std::fs::remove_dir_all(h);
        }
        assert_eq!(short.unwrap_err(), fail("preflight", "update_no_space"));
        assert!(t.calls().is_empty(), "nothing pulled or stopped");
        assert!(enough.is_ok(), "{enough:?}");
        assert_eq!(short_windows.unwrap_err(), fail("preflight", "update_no_space"));
        assert!(enough_windows.is_ok(), "{enough_windows:?}");
        assert_eq!(short_after.unwrap_err(), fail("preflight", "update_no_space"));
        assert_eq!(p.calls(), s(&["pull 2"]), "the app was never stopped");
    }

    /// After the pull the images are in: the margin must still be free, or the update stops there,
    /// the app still running and nothing marked.
    #[test]
    fn no_space_after_the_pull_is_refused_before_the_stop() {
        let paths = konak("space-after-pull");
        let need = crate::restore::restore_bytes(MARGIN);
        let t = Fake { after_pull_distro: Some(need - 1), ..Fake::new() };
        let r = go(&paths, &t, &req(2, &[]));
        let (rev, inflight) = (revision(&paths), inflight_file(&paths).exists());
        let t2 = Fake { after_pull_distro: Some(need), ..Fake::new() };
        let enough = go(&paths, &t2, &req(2, &[]));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.unwrap_err(), fail("preflight", "update_no_space"));
        assert_eq!(t.calls(), s(&["pull 2"]), "the app was never stopped");
        assert_eq!((rev, inflight), (Some(1), false));
        assert!(enough.is_ok(), "{enough:?}");
    }

    fn mark_phase(paths: &Paths, phase: &str, snapshot: bool) {
        let old = serde_json::to_value(records::from_catalog(&chain()[0].with_port(PORT))).unwrap();
        let m = Inflight { id: ID.into(), from: Some(1), to: 3, steps_done: vec![], phase: phase.into(), snapshot: snapshot.then(|| "update-1".to_string()), old_record: old };
        settings::write_atomic(&inflight_file(paths), &serde_json::to_vec(&m).unwrap()).unwrap();
    }

    /// A record at its commit is not offline (every step passed) while its revision is in the
    /// catalog; before it, an update with a snapshot, one without, and an Undo each tell their own
    /// cause; a commit without its revision and a rewind whose snapshot is gone are stuck.
    #[test]
    fn inflight_offline_tells_each_phase() {
        let paths = konak("offline-phases");
        let defs = chain();
        let known = |_: &str, rev: u32| defs.iter().any(|d| d.revision() == rev);
        let mut got = vec![];
        for (phase, snapshot) in [("commit", true), ("commit", false), ("rendered", true), ("pulled", false), ("undoing", true), ("undone", false), (SNAPSHOT_GONE, true)] {
            mark_phase(&paths, phase, snapshot);
            got.push(inflight_offline_with(&paths, &known));
        }
        mark_phase(&paths, "commit", true);
        let unknown = inflight_offline_with(&paths, &|_, _| false);
        let _ = std::fs::remove_dir_all(&paths.home);
        let off = |c| Some((ID.to_string(), c));
        assert_eq!(got, [None, None, off(Offline::Update), off(Offline::NoSnapshot), off(Offline::Undo), off(Offline::Undo), off(Offline::Stuck)]);
        assert_eq!(unknown, off(Offline::Stuck));
    }

    /// Konak ended at the commit and this catalog lacks the revision the state was migrated to:
    /// the old record is never left on the new state as if nothing happened. The operation record
    /// stays, the route stays closed, and a Konak that has the revision finishes the commit.
    /// A damaged operation record never puts the app back online on data that may be half migrated:
    /// the route stays closed and the record stays, so the panel shows the way out. One that names no
    /// app cannot be acted on and is removed.
    #[test]
    fn an_unreadable_record_keeps_the_app_offline() {
        let paths = konak("record-unreadable");
        std::fs::write(inflight_file(&paths), format!(r#"{{"id":"{ID}","phase":7}}"#)).unwrap();
        let t = Fake::new();
        let named = recover_with(&paths, &Quiet, &t, &|_, _| None);
        let (kept, offline) = (inflight_file(&paths).exists(), inflight_offline_with(&paths, &|_, _| false));
        std::fs::write(inflight_file(&paths), b"not json").unwrap();
        let t2 = Fake::new();
        let none = recover_with(&paths, &Quiet, &t2, &|_, _| None);
        let gone = !inflight_file(&paths).exists();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(named.as_deref(), Some(ID));
        assert_eq!(t.calls(), s(&["pause jellyfin"]));
        assert!(kept);
        assert_eq!(offline, Some((ID.to_string(), Offline::NoSnapshot)));
        assert_eq!(none, None);
        assert!(t2.calls().is_empty() && gone);
    }

    #[test]
    fn a_commit_without_its_definition_keeps_the_record_and_the_route_closed() {
        let paths = konak("commit-no-def");
        mark_phase(&paths, "commit", true);
        let t = Fake::new();
        recover_with(&paths, &Quiet, &t, &|_, _| None);
        let (kept, rev, offline) = (inflight_file(&paths).exists(), revision(&paths), inflight_offline_with(&paths, &|_, _| false));
        let defs = chain();
        let t2 = Fake::new();
        recover_with(&paths, &Quiet, &t2, &|_, rev| defs.iter().find(|d| d.revision() == rev).cloned());
        let (left, rev2) = (inflight_file(&paths).exists(), revision(&paths));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(t.calls(), s(&["pause jellyfin"]));
        assert!(kept, "the operation record stays");
        assert_eq!(rev, Some(1), "the record is not touched");
        assert_eq!(offline, Some((ID.to_string(), Offline::Stuck)));
        assert_eq!(t2.calls(), s(&["resume jellyfin"]));
        assert_eq!((left, rev2), (false, Some(3)));
    }

    /// A rollback or Undo whose snapshot is gone (deleted outside Konak) is never tried: no
    /// containers are taken down for a revert that must fail, at this start or any later one. The
    /// route stays closed with its own cause. A listing that fails proves nothing: the rewind runs.
    #[test]
    fn a_rewind_whose_snapshot_is_gone_is_never_tried() {
        for phase in ["snapshotted", "rendered", "undoing"] {
            let paths = konak(&format!("gone-{phase}"));
            mark_phase(&paths, phase, true);
            let t = Fake::holding(&["update-2"]);
            let got = recover_with(&paths, &Quiet, &t, &|_, _| None);
            let saved = std::fs::read(inflight_file(&paths)).ok().and_then(|b| serde_json::from_slice::<Inflight>(&b).ok());
            let offline = inflight_offline(&paths);
            let t2 = Fake::new();
            recover_with(&paths, &Quiet, &t2, &|_, _| None);
            let left = inflight_file(&paths).exists();
            let _ = std::fs::remove_dir_all(&paths.home);
            assert_eq!(got.as_deref(), Some(ID), "{phase}");
            assert_eq!(t.calls(), s(&["pause jellyfin"]), "{phase}: no rewind");
            assert_eq!(saved.map(|m| m.phase).as_deref(), Some(SNAPSHOT_GONE), "{phase}");
            assert_eq!(offline, Some((ID.to_string(), Offline::Stuck)), "{phase}");
            assert_eq!(t2.calls(), s(&["pause jellyfin"]), "{phase}: not tried at a later start either");
            assert!(left, "{phase}: a removal with the data deleted clears it");
        }
        let paths = konak("gone-unlisted");
        mark_phase(&paths, "rendered", true);
        let t = Fake { list_fails: true, ..Fake::new() };
        recover_with(&paths, &Quiet, &t, &|_, _| None);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(t.calls(), s(&["pause jellyfin", "rewind jellyfin update-T", "resume jellyfin", "drop jellyfin update-T"]));
    }

    /// At start, a commit whose record cannot be saved keeps its operation record (the next start
    /// saves it) and opens the route (every step passed) without the postponed re-render, which
    /// would render the record still on disk (the old revision's) over the migrated state; once
    /// the save works it is finished, and its route resumes with the re-render.
    #[test]
    fn a_commit_whose_record_save_fails_at_start_is_retried() {
        let defs = chain();
        let def_of = |_: &str, rev: u32| defs.iter().find(|d| d.revision() == rev).cloned();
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
        assert_eq!(t.calls(), s(&["open jellyfin"]), "no re-render from the old record");
        assert_eq!(t2.calls(), s(&["resume jellyfin"]));
        assert!(!left);
        assert_eq!(rev, Some(3));
    }

    /// Audit X4: while Konak runs, an operation on an app whose commit could not save its record at
    /// start tries the save again (`retry_commit`) instead of waiting for the next start. Another
    /// app, or an update before its commit, is not touched.
    #[test]
    fn a_commit_whose_record_save_failed_is_retried_while_konak_runs() {
        let defs = chain();
        let def_of = |_: &str, rev: u32| defs.iter().find(|d| d.revision() == rev).cloned();
        let paths = konak("commit-retry-running");
        mark_phase(&paths, "commit", true);
        let file = records::path(&paths, ID).unwrap();
        let good = std::fs::read(&file).unwrap();
        std::fs::write(&file, br#"{"format":99,"definition":{"port":17150,"health_path":"/"}}"#).unwrap();
        let dropped = std::cell::RefCell::new(vec![]);
        let drop = |i: &str, n: &str| dropped.borrow_mut().push(format!("{i} {n}"));
        let still_failing = retry_commit_with(&paths, ID, &def_of, &drop);
        let kept = inflight_file(&paths).exists();
        std::fs::write(&file, &good).unwrap();
        let other = retry_commit_with(&paths, "nextcloud", &def_of, &drop);
        let retried = retry_commit_with(&paths, ID, &def_of, &drop);
        let (left, rev) = (inflight_file(&paths).exists(), revision(&paths));
        let last = State::load(&paths).apps[0].last_update.as_ref().map(|l| (l.from, l.to, l.snapshot.clone()));
        mark_phase(&paths, "rendered", true);
        let before_commit = retry_commit_with(&paths, ID, &def_of, &drop);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(!still_failing && kept, "a save that still fails keeps the operation record");
        assert!(!other, "another app's operation does not finish it");
        assert!(retried && !left, "the save works now: finished");
        assert_eq!(rev, Some(3));
        assert_eq!(last, Some((Some(1), 3, "update-1".to_string())), "Undo is offered from its snapshot");
        assert!(!before_commit, "only a commit is finished here; a rollback waits for the next start");
        assert!(dropped.borrow().is_empty());
    }

    /// Audit T-F1 (item 32 at the adapter): the real target's `open_route` opens the route without
    /// the postponed re-render, which would render the record on disk (the old revision's) over the
    /// migrated state; `resume_route` does it. The fake target cannot tell them apart.
    #[test]
    fn the_distro_targets_open_route_does_not_rerender() {
        let src = include_str!("update.rs");
        let adapter = &src[src.find("impl UpdateTarget for DistroUpdateTarget<'_> {").unwrap()..];
        let body = |f: &str| -> Vec<String> {
            let start = &adapter[adapter.find(f).unwrap_or_else(|| panic!("{f} missing"))..];
            let end = start.find("\n    }\n").unwrap();
            start[..end].lines().skip(1).map(str::trim).filter(|l| !l.starts_with("//")).map(String::from).collect()
        };
        let (open, resume) = (body("fn open_route(&self, id: &str) {"), body("fn resume_route(&self, id: &str) {"));
        assert!(!open.iter().any(|l| l.contains("rerender_postponed")), "{open:?}");
        assert!(resume.iter().any(|l| l == "crate::apps::rerender_postponed(self.0, id);"), "{resume:?}");
        assert!(open.iter().any(|l| l == "self.1.resume_route(id);"), "{open:?}");
    }

    /// Konak ended after the snapshot (or mid-render): the next start rewinds the app to it, with
    /// the record from before the update, then resumes the route and drops the snapshot.
    #[test]
    fn recover_after_snapshot_rewinds() {
        for phase in ["snapshotted", "rendered"] {
            let paths = konak(&format!("recover-{phase}"));
            mark_phase(&paths, phase, true);
            // The record file may already hold a newer revision.
            records::save(&paths, &records::from_catalog(&chain()[2].with_port(PORT))).unwrap();
            let t = Fake::holding(&["update-1"]);
            let got = recover_with(&paths, &Quiet, &t, &|_, _| None);
            let (left, rev) = (inflight_file(&paths).exists(), revision(&paths));
            let _ = std::fs::remove_dir_all(&paths.home);
            assert_eq!(got.as_deref(), Some(ID), "{phase}");
            assert_eq!(t.calls(), s(&["pause jellyfin", "rewind jellyfin update-T", "resume jellyfin", "drop jellyfin update-T"]), "{phase}");
            assert_eq!(*t.rewound.borrow(), [records::from_catalog(&chain()[0].with_port(PORT))], "{phase}");
            assert_eq!(rev, Some(1), "{phase}");
            assert!(!left, "{phase}: the operation record is gone");
        }
    }

    /// A rollback that worked but whose operation record cannot be removed (held open by another
    /// program) keeps the snapshot: the next start then finds it and rewinds again, instead of
    /// taking a healthy app for one whose snapshot is gone ("stuck").
    #[test]
    fn a_record_that_cannot_be_removed_keeps_the_snapshot() {
        use std::os::windows::fs::OpenOptionsExt;
        let paths = konak("unmark-fails");
        mark_phase(&paths, "rendered", true);
        // Readable, but not deletable while this handle is open (FILE_SHARE_READ only).
        let held = std::fs::OpenOptions::new().read(true).share_mode(1).open(inflight_file(&paths)).unwrap();
        let t = Fake::holding(&["update-1"]);
        recover_with(&paths, &Quiet, &t, &|_, _| None);
        let kept = inflight_file(&paths).exists();
        drop(held);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(kept);
        assert!(t.dropped().is_empty(), "{:?}", t.dropped());
    }

    /// Before the snapshot the app's data was never changed: its old containers start again, no rewind.
    #[test]
    fn recover_before_snapshot_starts_old() {
        let defs = chain();
        let def_of = |_: &str, rev: u32| defs.iter().find(|d| d.revision() == rev).cloned();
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
        assert_eq!(last.map(|l| l.snapshot).as_deref(), Some("update-1"));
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
        let t = Fake { fail: s(&["rewind"]), ..Fake::holding(&["update-1"]) };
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
        let other = crate::catalog::get("nextcloud").unwrap();
        let old = serde_json::to_value(records::from_catalog(other)).unwrap();
        let m = Inflight { id: "nextcloud".into(), from: None, to: other.revision(), steps_done: vec![other.revision()], phase: "commit".into(), snapshot: None, old_record: old };
        settings::write_atomic(&inflight_file(&paths), &serde_json::to_vec(&m).unwrap()).unwrap();
        let t = Fake::new();
        let r = go(&paths, &t, &req(2, &[]));
        let saved = records::load(&paths, "nextcloud").unwrap();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(t.calls()[0], "resume nextcloud");
        assert!(matches!(saved, Loaded::Known(rec) if rec.revision == Some(other.revision())), "the other app's record is saved");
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

    // ---- Undo, retention, skip --------------------------------------------------------------------

    fn old_record() -> InstallRecord {
        records::from_catalog(&chain()[0].with_port(PORT))
    }

    /// A listing of the snapshots that fails (the distro busy for a moment) is not "Undo is gone
    /// for good": its own code, which the panel words as "try again", and nothing is dropped.
    #[test]
    fn a_failed_snapshot_listing_in_undo_is_retryable() {
        let (paths, unix) = updated("undo-list-fails");
        let t = Fake { list_fails: true, ..Fake::new() };
        let r = undo_go(&paths, &t, unix + 1);
        let app = app_state(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.unwrap_err(), fail("check", "undo_check_failed"));
        assert!(app.last_update.is_some(), "the Undo is still offered");
    }

    fn undo_go(paths: &Paths, t: &Fake, now: u64) -> Result<(), Failed> {
        let guard = crate::backup::tests::test_guard();
        undo_with(paths, &Quiet, t, &guard, ID, now)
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

    /// The snapshot the app's update kept for Undo.
    fn kept(paths: &Paths) -> String {
        app_state(paths).last_update.expect("the update is kept for Undo").snapshot
    }

    fn last_update(from: Option<u32>, to: u32, unix: u64, snapshot: &str) -> LastUpdate {
        LastUpdate { from, to, unix, snapshot: snapshot.into(), old_record: serde_json::to_value(old_record()).unwrap() }
    }

    fn other_app(id: &str, last: Option<LastUpdate>) -> InstalledApp {
        InstalledApp { id: id.into(), name: format!("{id}-name"), installed_unix: 1, claimed: true, stopped: false, last_update: last, skipped_revision: None }
    }

    #[test]
    fn a_newer_update_drops_the_previous_snapshot() {
        let paths = konak("last-update");
        crate::apps::update_state(&paths, |s| s.apps[0].last_update = Some(last_update(None, 1, 1, "update-1"))).unwrap();
        let t = Fake::new();
        let o = go(&paths, &t, &req(3, &[3])).unwrap();
        let last = app_state(&paths).last_update;
        let _ = std::fs::remove_dir_all(&paths.home);
        let last = last.unwrap();
        assert_eq!((last.from, last.to), (Some(1), 3));
        assert_eq!(last.snapshot, o.snapshot);
        assert_eq!(records::decode(last.old_record).unwrap(), old_record(), "the record from before this update");
        assert_eq!(t.dropped(), s(&["jellyfin update-1"]), "an older snapshot would rewind past this update");
    }

    /// Undo rewinds to the kept snapshot with the record `last_update` holds, then drops the
    /// snapshot and skips the revision it left.
    #[test]
    fn undo_rewinds_to_the_snapshot_and_marks_skipped() {
        let (paths, unix) = updated("undo");
        // The record kept with the update is the one rewound to (not the record file's).
        let mut before = old_record();
        before.storage_paths.insert("FILES".into(), r"D:\Films".into());
        crate::apps::update_state(&paths, |s| s.apps[0].last_update.as_mut().unwrap().old_record = serde_json::to_value(&before).unwrap()).unwrap();
        let snapshot = kept(&paths);
        let t = Fake::holding(&[&snapshot]);
        let r = undo_go(&paths, &t, unix + 60);
        let (app, rec, inflight) = (app_state(&paths), records::load(&paths, ID).unwrap(), inflight_file(&paths).exists());
        let _ = std::fs::remove_dir_all(&paths.home);
        r.unwrap();
        assert_eq!(&t.calls()[..], s(&["images", "pause jellyfin", "rewind jellyfin update-T", "drop jellyfin update-T", "resume jellyfin"]));
        assert_eq!(t.dropped(), [format!("jellyfin {snapshot}")]);
        assert_eq!(*t.rewound.borrow(), [before.clone()]);
        assert_eq!(rec, Loaded::Known(before), "the record from before the update");
        assert_eq!((app.skipped_revision, app.last_update), (Some(3), None));
        assert!(!inflight);
    }

    /// Undo of an app the user stopped leaves it stopped: rendered without starting, its
    /// `after_state_rewind` left to its next start (listed in `rewind`), as a restore does.
    #[test]
    fn undo_of_a_stopped_app_keeps_it_stopped() {
        let (paths, unix) = updated("undo-stopped");
        let mut before = old_record();
        before.definition.definition_mut().after_state_rewind = Some("true".into());
        crate::apps::update_state(&paths, |s| {
            s.apps[0].stopped = true;
            s.apps[0].last_update.as_mut().unwrap().old_record = serde_json::to_value(&before).unwrap();
        })
        .unwrap();
        let t = Fake { hook: true, ..Fake::holding(&[&kept(&paths)]) };
        let r = undo_go(&paths, &t, unix + 60);
        let (app, listed) = (app_state(&paths), State::load(&paths).rewind);
        let _ = std::fs::remove_dir_all(&paths.home);
        r.unwrap();
        assert_eq!(&t.calls()[..], s(&["images", "pause jellyfin", "rewind jellyfin update-T stopped", "drop jellyfin update-T", "resume jellyfin"]));
        assert!(app.stopped, "still stopped");
        assert_eq!(listed, [ID], "the hook runs when the app next starts");
    }

    /// A kept update whose snapshot is gone (or cannot be listed) cannot be undone; nothing is touched.
    #[test]
    fn undo_without_its_snapshot_is_unavailable() {
        for (what, t, code) in [("not listed", Fake::holding(&["update-1", "backup-5"]), "undo_unavailable"), ("listing failed", Fake { list_fails: true, ..Fake::new() }, "undo_check_failed")] {
            let (paths, unix) = updated(&format!("undo-gone-{}", what.replace(' ', "-")));
            let r = undo_go(&paths, &t, unix + 1);
            let (app, rec, inflight) = (app_state(&paths), records::load(&paths, ID).unwrap(), inflight_file(&paths).exists());
            let _ = std::fs::remove_dir_all(&paths.home);
            assert_eq!(r.unwrap_err(), fail("check", code), "{what}");
            assert!(t.calls().is_empty(), "{what}: nothing touched: {:?}", t.calls());
            assert!(app.last_update.is_some() && app.skipped_revision.is_none() && !inflight, "{what}");
            assert!(matches!(rec, Loaded::Known(r) if r.revision == Some(3)), "{what}");
        }
    }

    /// The second update's `last_update` could not be saved: state.json still names the first
    /// update's snapshot. Undo must not rewind past the second update to it; nothing is touched.
    #[test]
    fn undo_refuses_a_last_update_older_than_the_record() {
        let paths = konak("undo-stale");
        go(&paths, &Fake::new(), &req(2, &[])).unwrap();
        let first = kept(&paths);
        let good = std::fs::read(paths.state_file()).unwrap();
        let t = Fake { spoil_state: Some(paths.clone()), ..Fake::new() };
        let second = go(&paths, &t, &UpdateRequest { expected_from: Some(2), ..req(3, &[3]) });
        std::fs::write(paths.state_file(), &good).unwrap();
        let (unix, rev) = (app_state(&paths).last_update.unwrap().unix, revision(&paths));
        let u = Fake::holding(&[&first]);
        let r = undo_go(&paths, &u, unix + 60);
        let (app, rev_after, inflight) = (app_state(&paths), revision(&paths), inflight_file(&paths).exists());
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(second.is_ok(), "{second:?}");
        assert_eq!(rev, Some(3), "the second update is committed");
        assert_eq!(r.unwrap_err(), fail("check", "undo_unavailable"));
        assert!(u.calls().is_empty() && u.dropped().is_empty(), "nothing touched: {:?}", u.calls());
        assert_eq!(app.last_update.map(|l| (l.to, l.snapshot)), Some((2, first)));
        assert_eq!((rev_after, app.skipped_revision, inflight), (Some(3), None, false));
    }

    #[test]
    fn undo_refuses_without_its_record_or_images() {
        // No update kept for Undo at all.
        let paths = konak("undo-none");
        let t = Fake::new();
        let none = undo_go(&paths, &t, 10);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(none.unwrap_err(), fail("check", "undo_unavailable"));
        assert!(t.calls().is_empty());

        for (what, unreadable) in [("images missing", false), ("record unreadable", true)] {
            let (paths, unix) = updated(&format!("undo-refused-{}", what.replace(' ', "-")));
            if unreadable {
                crate::apps::update_state(&paths, |s| s.apps[0].last_update.as_mut().unwrap().old_record = serde_json::json!({"format": 99})).unwrap();
            }
            let t = Fake { images_missing: !unreadable, ..Fake::holding(&[&kept(&paths)]) };
            let r = undo_go(&paths, &t, unix + 1);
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
        let t = Fake::holding(&[&kept(&paths)]);
        let late = undo_go(&paths, &t, unix + UNDO_DAYS * DAY + 1);
        assert!(t.calls().is_empty());
        let on_time = undo_go(&paths, &t, unix + UNDO_DAYS * DAY);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(late.unwrap_err(), fail("check", "undo_unavailable"));
        assert!(on_time.is_ok(), "the last second of the window still counts: {on_time:?}");
    }

    /// An expired update loses its `last_update` and its snapshot; a recent one and the one an
    /// unfinished operation names stay. A backup snapshot is a leftover (the prune runs under the
    /// run guard, so no backup runs): it goes too.
    #[test]
    fn prune_drops_snapshots_older_than_seven_days_and_keeps_a_pending_one() {
        let paths = konak("prune");
        let now = 100 * DAY;
        let old_t = now - UNDO_DAYS * DAY - 1;
        let (old, fresh, pending) = (format!("update-{old_t}"), format!("update-{}", now - 60), format!("update-{}", old_t - 5));
        crate::apps::update_state(&paths, |s| {
            s.apps[0].last_update = Some(last_update(Some(1), 2, old_t, &old));
            s.apps.push(other_app("immich", Some(last_update(None, 2, now - 60, &fresh))));
            s.apps.push(other_app("nextcloud", Some(last_update(None, 2, old_t - 5, &pending))));
            // Its snapshot was taken before a long render: older by its name than the update it serves.
            s.apps.push(other_app("vaultwarden", Some(last_update(None, 2, now - UNDO_DAYS * DAY + 10, &format!("update-{}", now - UNDO_DAYS * DAY - 100)))));
        })
        .unwrap();
        // An unfinished operation's snapshot stays, however old.
        let m = Inflight { id: "nextcloud".into(), from: None, to: 2, steps_done: vec![], phase: "undoing".into(), snapshot: Some(pending.clone()), old_record: serde_json::Value::Null };
        settings::write_atomic(&inflight_file(&paths), &serde_json::to_vec(&m).unwrap()).unwrap();
        let slow = format!("update-{}", now - UNDO_DAYS * DAY - 100);
        let listed = [(ID, old.as_str()), (ID, "backup-1"), ("immich", fresh.as_str()), ("nextcloud", pending.as_str()), ("vaultwarden", slow.as_str())];
        let t = Fake { listed: listed.iter().map(|(i, n)| (i.to_string(), n.to_string())).collect(), ..Fake::new() };
        let due = snapshots_to_prune(&paths, now);
        prune_snapshots(&paths, &t, now);
        let due_after = snapshots_to_prune(&paths, now);
        let st = State::load(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!((due, due_after), (true, false));
        assert!(st.apps[0].last_update.is_none(), "expired");
        assert!(st.apps[1].last_update.is_some(), "the recent one stays");
        assert!(st.apps[2].last_update.is_some(), "the pending one stays");
        assert!(st.apps[3].last_update.is_some(), "still within its window");
        assert_eq!(t.dropped(), [format!("jellyfin {old}"), "jellyfin backup-1".to_string()], "a snapshot a last_update names stays");
    }

    /// While Konak runs, the tick prunes once the listing is a day old, and asks again no sooner
    /// than an hour after a yes (a listing that fails keeps it due).
    #[test]
    fn the_tick_prunes_daily_and_retries_hourly() {
        let paths = konak("tick-prune");
        let last = std::sync::atomic::AtomicU64::new(0);
        let now = 100 * DAY;
        let first = tick_prune_due(&paths, now, &last);
        let soon = tick_prune_due(&paths, now + 60, &last);
        let hour = tick_prune_due(&paths, now + 3601, &last);
        prune_snapshots(&paths, &Fake::new(), now + 3601);
        let listed = tick_prune_due(&paths, now + 3 * 3600, &last);
        let next_day = tick_prune_due(&paths, now + 3601 + DAY + 1, &last);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!((first, soon, hour, listed, next_day), (true, false, true, false, true));
    }

    /// An `update-<unix>` dated more than a day ahead (a clock set back since) would never age out:
    /// it goes. One a few hours ahead stays. Apps that left the catalog but kept their data (a
    /// record file) are listed too.
    #[test]
    fn prune_drops_future_dated_snapshots_and_lists_apps_outside_the_catalog() {
        let paths = konak("prune-future");
        let now = 100 * DAY;
        let (ahead, soon) = (format!("update-{}", now + 2 * DAY), format!("update-{}", now + 3600));
        let mut gone = records::from_catalog(&chain()[0].with_port(PORT));
        gone.definition.definition_mut().id = "oldapp".into();
        records::save(&paths, &gone).unwrap();
        let old = format!("update-{}", now - UNDO_DAYS * DAY - 1);
        let listed = [(ID, ahead.as_str()), (ID, soon.as_str()), ("oldapp", old.as_str())];
        let t = Fake { listed: listed.iter().map(|(i, n)| (i.to_string(), n.to_string())).collect(), ..Fake::new() };
        prune_snapshots(&paths, &t, now);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(t.dropped(), [format!("jellyfin {ahead}"), format!("oldapp {old}")]);
    }

    /// A rollback that keeps failing at each start (phase `rendered`, no `last_update` names its
    /// snapshot) for more than `UNDO_DAYS`: its snapshot is the only way back and is never pruned.
    #[test]
    fn prune_keeps_the_snapshot_of_a_rollback_still_pending_after_seven_days() {
        let paths = konak("prune-pending");
        let now = 100 * DAY;
        let pending = format!("update-{}", now - 2 * UNDO_DAYS * DAY);
        let m = Inflight { id: ID.into(), from: Some(1), to: 2, steps_done: vec![], phase: "rendered".into(), snapshot: Some(pending.clone()), old_record: serde_json::Value::Null };
        settings::write_atomic(&inflight_file(&paths), &serde_json::to_vec(&m).unwrap()).unwrap();
        let t = Fake { listed: vec![(ID.to_string(), pending.clone())], ..Fake::new() };
        prune_snapshots(&paths, &t, now);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(t.dropped().is_empty(), "{:?}", t.dropped());
    }

    /// Snapshots no `last_update` names (a crash before their drop, a removed app's): an
    /// `update-<unix>` older than `UNDO_DAYS` goes by its name, a fresh one stays.
    #[test]
    fn snapshots_no_record_names_age_out_by_their_name() {
        let paths = konak("prune-orphans");
        let now = 100 * DAY;
        let (old, fresh, edge) = (format!("update-{}", now - UNDO_DAYS * DAY - 1), format!("update-{}", now - DAY), format!("update-{}", now - UNDO_DAYS * DAY));
        let t = Fake::holding(&[&old, &fresh, &edge]);
        let due = snapshots_to_prune(&paths, now);
        prune_snapshots(&paths, &t, now);
        let due_after = snapshots_to_prune(&paths, now);
        let due_next_day = snapshots_to_prune(&paths, now + DAY + 1);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(t.dropped(), [format!("jellyfin {old}")]);
        assert!(due, "never listed yet");
        assert!(!due_after && due_next_day, "listed again a day later");
    }

    /// A listing that fails is tried again at the next start.
    #[test]
    fn a_failed_listing_keeps_the_prune_due() {
        let paths = konak("prune-list-fails");
        let t = Fake { list_fails: true, ..Fake::new() };
        prune_snapshots(&paths, &t, 100 * DAY);
        let due = snapshots_to_prune(&paths, 100 * DAY);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(due);
        assert!(t.dropped().is_empty());
    }

    /// A removal that keeps the data keeps the app's update snapshot; it goes once it is older than
    /// `UNDO_DAYS`, like any snapshot no `last_update` names.
    #[test]
    fn remove_keep_data_keeps_the_undo_snapshot_until_it_expires() {
        let (paths, _) = updated("remove-keep");
        let snapshot = kept(&paths);
        let taken: u64 = snapshot.strip_prefix("update-").unwrap().parse().unwrap();
        let ran = RefCell::new(vec![]);
        crate::apps::remove_with(&paths, ID, false, &|_, args| {
            ran.borrow_mut().push(args.join(" "));
            crate::shell::Out { ok: true, code: Some(0), text: String::new() }
        })
        .unwrap();
        let installed = State::load(&paths).apps.iter().any(|a| a.id == ID);
        let t = Fake::holding(&[&snapshot]);
        prune_snapshots(&paths, &t, taken + UNDO_DAYS * DAY);
        let within = t.dropped();
        prune_snapshots(&paths, &t, taken + UNDO_DAYS * DAY + 1);
        let after = t.dropped();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(!installed);
        assert!(!ran.borrow().iter().any(|a| a.contains("snapshot") || a.starts_with("app-delete")), "{:?}", ran.borrow());
        assert!(within.is_empty(), "kept within the window");
        assert_eq!(after, [format!("jellyfin {snapshot}")]);
    }

    /// A `last_update` without a snapshot and the record from before (phase B's copies, Task 3's
    /// entries) or one naming something that is not an update snapshot loads as none, so its name
    /// never reaches `drop_snapshot`.
    #[test]
    fn a_phase_b_last_update_is_dropped_on_load() {
        let paths = konak("phase-b");
        let rec = serde_json::to_value(old_record()).unwrap();
        let cases = [
            (serde_json::json!({"from": 1, "to": 2, "unix": 5, "copy": "x-123.konakbackup"}), false),
            (serde_json::json!({"from": 1, "to": 2, "unix": 5, "copy": "update-5"}), false),
            (serde_json::json!({"from": 1, "to": 2, "unix": 5, "snapshot": "update-5"}), false),
            (serde_json::json!({"from": 1, "to": 2, "unix": 5, "snapshot": "update-5", "old_record": null}), false),
            (serde_json::json!({"from": 1, "to": 2, "unix": 5, "snapshot": "x-123.konakbackup", "old_record": rec}), false),
            (serde_json::json!({"from": 1, "to": 2, "unix": 5, "snapshot": "backup-5", "old_record": rec}), false),
            (serde_json::json!({"from": 1, "to": 2, "unix": 5, "snapshot": "update-5", "old_record": rec}), true),
        ];
        let mut got = vec![];
        for (last, loads) in cases {
            let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(paths.state_file()).unwrap()).unwrap();
            v["apps"][0]["last_update"] = last.clone();
            std::fs::write(paths.state_file(), serde_json::to_vec(&v).unwrap()).unwrap();
            let app = State::try_load(&paths).unwrap().apps.remove(0);
            got.push((last, app.last_update.is_some() == loads, app.name));
        }
        // What is dropped is logged, once per process: state.json is read often until its next save.
        let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(paths.state_file()).unwrap()).unwrap();
        v["apps"][0]["last_update"] = serde_json::json!({"from": 1, "to": 2, "unix": 5, "snapshot": "backup-5", "old_record": rec});
        std::fs::write(paths.state_file(), serde_json::to_vec(&v).unwrap()).unwrap();
        State::try_load(&paths).unwrap();
        let t = Fake::new();
        prune_snapshots(&paths, &t, 100 * DAY);
        let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(log.contains("the Undo of jellyfin's last update is dropped: it names no update snapshot of this Konak (\"x-123.konakbackup\")"), "{log}");
        assert_eq!(log.matches("(\"backup-5\")").count(), 1, "{log}");
        for (last, ok, name) in got {
            assert!(ok, "{last}");
            assert_eq!(name, "films", "the rest of the entry loads: {last}");
        }
        assert!(t.dropped().is_empty());
    }

    #[test]
    fn a_failed_undo_keeps_everything_and_the_route_closed() {
        let (paths, unix) = updated("undo-fail");
        let t = Fake { fail: s(&["rewind"]), ..Fake::holding(&[&kept(&paths)]) };
        let r = undo_go(&paths, &t, unix + 1);
        let (app, phase) = (app_state(&paths), std::fs::read(inflight_file(&paths)).ok().and_then(|b| serde_json::from_slice::<Inflight>(&b).ok()).map(|m| m.phase));
        let offline = inflight_offline(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.unwrap_err().step, "undo");
        assert_eq!(offline, Some((ID.into(), Offline::Undo)));
        assert_eq!(&t.calls()[..], s(&["images", "pause jellyfin", "rewind jellyfin update-T"]));
        assert_eq!(phase.as_deref(), Some("undoing"), "the next start retries");
        assert!(app.last_update.is_some() && app.skipped_revision.is_none());
    }

    /// Konak ended mid-Undo: the next start rewinds again (before the rewind was recorded done),
    /// then finishes the bookkeeping; once the rewind is recorded, nothing is rewound twice.
    #[test]
    fn recover_an_unfinished_undo_rewinds_again() {
        let (paths, _) = updated("undo-crash");
        let m = Inflight { id: ID.into(), from: Some(1), to: 3, steps_done: vec![], phase: "undoing".into(), snapshot: Some(kept(&paths)), old_record: serde_json::to_value(old_record()).unwrap() };
        settings::write_atomic(&inflight_file(&paths), &serde_json::to_vec(&m).unwrap()).unwrap();
        let t = Fake::holding(&[&kept(&paths)]);
        let got = recover_with(&paths, &Quiet, &t, &|_, _| None);
        let (app, rec, left) = (app_state(&paths), records::load(&paths, ID).unwrap(), inflight_file(&paths).exists());
        assert_eq!(got.as_deref(), Some(ID));
        assert_eq!(&t.calls()[..], s(&["pause jellyfin", "rewind jellyfin update-T", "drop jellyfin update-T", "resume jellyfin"]));
        assert_eq!(*t.rewound.borrow(), [old_record()]);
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

    /// Konak ended at the commit: the next start keeps the snapshot for Undo, with the record from
    /// before the update the operation record holds, and the time of its snapshot.
    #[test]
    fn recover_at_commit_records_the_snapshot() {
        let defs = chain();
        let def_of = |_: &str, rev: u32| defs.iter().find(|d| d.revision() == rev).cloned();
        let paths = konak("recover-commit-last");
        crate::apps::update_state(&paths, |s| s.apps[0].last_update = Some(last_update(None, 1, 1, "update-0"))).unwrap();
        mark_phase(&paths, "commit", true);
        let t = Fake::new();
        recover_with(&paths, &Quiet, &t, &def_of);
        let last = app_state(&paths).last_update;
        let _ = std::fs::remove_dir_all(&paths.home);
        let last = last.expect("kept for Undo");
        assert_eq!((last.from, last.to, last.snapshot.as_str()), (Some(1), 3, "update-1"));
        assert_eq!(last.unix, 1, "the Undo window runs from the update, not from this start");
        assert_eq!(records::decode(last.old_record).unwrap(), old_record());
        assert_eq!(t.dropped(), s(&["jellyfin update-0"]), "the previous update's snapshot goes");
    }

    #[test]
    fn a_failed_undo_survives_the_window_and_never_reopens_the_route() {
        let (paths, unix) = updated("undo-window");
        let snapshot = kept(&paths);
        let t = Fake { fail: s(&["rewind"]), ..Fake::holding(&[&snapshot]) };
        undo_go(&paths, &t, unix + 1).unwrap_err();
        // The window ends while the retry keeps failing: nothing is pruned.
        let late = unix + UNDO_DAYS * DAY + 10;
        let lister = Fake::holding(&[&snapshot]);
        prune_snapshots(&paths, &lister, late);
        let t2 = Fake { fail: s(&["rewind"]), ..Fake::holding(&[&snapshot]) };
        recover_with(&paths, &Quiet, &t2, &|_, _| None);
        prune_snapshots(&paths, &lister, late + 2 * DAY);
        let (app, left) = (app_state(&paths), inflight_file(&paths).exists());
        let t3 = Fake::holding(&[&snapshot]);
        recover_with(&paths, &Quiet, &t3, &|_, _| None);
        let done = (inflight_file(&paths).exists(), app_state(&paths).skipped_revision);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(lister.dropped().is_empty(), "the pending Undo's snapshot stays");
        assert!(left && app.last_update.is_some(), "the pending Undo keeps its record");
        assert_eq!(t2.calls(), s(&["pause jellyfin", "rewind jellyfin update-T"]), "route stays closed");
        assert_eq!(t3.calls(), s(&["pause jellyfin", "rewind jellyfin update-T", "drop jellyfin update-T", "resume jellyfin"]));
        assert_eq!(done, (false, Some(3)));
    }

    /// An unfinished Undo that names no snapshot (phase B's Undo, from its copy) has nothing to
    /// rewind to: it is logged and cleared, so it never blocks every app's update or Undo.
    #[test]
    fn an_undo_without_a_snapshot_is_logged_and_cleared() {
        for phase in ["undoing", "undone"] {
            let (paths, _) = updated(&format!("undo-nosnapshot-{phase}"));
            let body = serde_json::json!({"id": ID, "from": 1, "to": 3, "steps_done": [], "phase": phase, "copy": r"C:\Users\x\AppData\Local\Konak\update-copies\jellyfin-1", "old_record": old_record()});
            settings::write_atomic(&inflight_file(&paths), &serde_json::to_vec(&body).unwrap()).unwrap();
            let t = Fake::new();
            recover_with(&paths, &Quiet, &t, &|_, _| None);
            let (left, app) = (inflight_file(&paths).exists(), app_state(&paths));
            let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
            let refused = go(&paths, &Fake::new(), &req(3, &[3]));
            let _ = std::fs::remove_dir_all(&paths.home);
            assert_eq!(t.calls(), s(&["resume jellyfin"]), "{phase}");
            assert!(!left && app.skipped_revision.is_none(), "{phase}");
            assert!(log.contains("NAMES NO SNAPSHOT") && log.contains("update-copies"), "{phase}: {log}");
            assert_ne!(refused.err().map(|f| f.reason).as_deref(), Some("update_unfinished"), "{phase}");
        }
    }

    /// An earlier Konak's (phase B) `update-copies` folder is deleted at start with a log line; it
    /// is kept while an unfinished update of that Konak names a copy in it.
    #[test]
    fn phase_b_copies_are_deleted_unless_an_unfinished_update_names_one() {
        let paths = konak("phase-b-copies");
        let copies = paths.home.join("update-copies");
        std::fs::create_dir_all(&copies).unwrap();
        std::fs::write(copies.join("jellyfin-7.konakbackup"), b"x").unwrap();
        let body = serde_json::json!({"id": ID, "from": 1, "to": 2, "steps_done": [], "phase": "rendered", "copy": copies.join("jellyfin-7.konakbackup"), "old_record": null});
        settings::write_atomic(&inflight_file(&paths), &serde_json::to_vec(&body).unwrap()).unwrap();
        remove_phase_b_copies(&paths);
        let kept = copies.join("jellyfin-7.konakbackup").is_file();
        std::fs::remove_file(inflight_file(&paths)).unwrap();
        remove_phase_b_copies(&paths);
        let gone = !copies.exists();
        let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(kept, "an unfinished update names it");
        assert!(gone);
        assert!(log.contains("update-copies"), "{log}");
    }

    /// Phase B's record of an update stopped after its copy or render (no snapshot): the app's
    /// compose is the new revision's and its state may be migrated, while its record is the old
    /// one. It is never started as it is: the route stays closed (no snapshot), the record stays,
    /// and the log names the old copy.
    #[test]
    fn a_phase_b_update_after_its_copy_is_never_started_as_it_is() {
        for phase in ["copied", "rendered"] {
            let paths = konak(&format!("phase-b-{phase}"));
            let body = serde_json::json!({"id": ID, "from": 1, "to": 2, "steps_done": [], "phase": phase, "copy": r"C:\Users\x\AppData\Local\Konak\update-copies\jellyfin-7", "old_record": records::from_catalog(&chain()[0].with_port(PORT))});
            settings::write_atomic(&inflight_file(&paths), &serde_json::to_vec(&body).unwrap()).unwrap();
            let t = Fake::new();
            recover_with(&paths, &Quiet, &t, &|_, _| None);
            let left = inflight_file(&paths).exists();
            let offline = inflight_offline(&paths);
            let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
            let _ = std::fs::remove_dir_all(&paths.home);
            assert_eq!(t.calls(), s(&["pause jellyfin"]), "{phase}");
            assert!(left, "{phase}");
            assert_eq!(offline, Some((ID.to_string(), Offline::NoSnapshot)), "{phase}");
            assert!(log.contains(r"update-copies\jellyfin-7"), "{phase}: {log}");
        }
    }

    #[test]
    fn a_failed_state_save_keeps_the_undo_record() {
        let (paths, _) = updated("undo-state");
        let m = Inflight { id: ID.into(), from: Some(1), to: 3, steps_done: vec![], phase: "undone".into(), snapshot: Some(kept(&paths)), old_record: serde_json::to_value(old_record()).unwrap() };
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
