//! Update paths: from an install record's revision to the newest catalog definition.

use serde::Serialize;

use crate::backup::AppSize;
use crate::catalog::{self, Manifest};
use crate::installer::State;
use crate::paths::Paths;
use crate::records::{self, Loaded};

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Step {
    /// `None` only for the single step of an unknown installed revision.
    pub from: Option<u32>,
    pub to: u32,
    pub breaking: bool,
    pub security: bool,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Pending {
    UpToDate,
    Steps { steps: Vec<Step> },
    /// No chain of definitions leads from the installed revision to the newest one, or the installed
    /// revision is above the newest definition (a record from a newer Konak).
    NoPath { installed: u32 },
    /// The installed revision is unknown: one breaking step to the newest definition.
    UnknownVersion { steps: Vec<Step> },
    RecordNewer,
    NotInCatalog,
}

/// Pure. `defs` are one app's definitions, ascending by revision. An edge `r -> d` exists when
/// `d.from <= r < d.revision`; each hop takes the highest revision reachable from where it stands.
pub fn path(installed: Option<u32>, defs: &[&Manifest]) -> Pending {
    let Some(newest) = defs.iter().max_by_key(|m| m.revision) else {
        return Pending::NotInCatalog;
    };
    let Some(mut at) = installed else {
        return Pending::UnknownVersion {
            steps: vec![Step { from: None, to: newest.revision, breaking: true, security: newest.security }],
        };
    };
    if at == newest.revision {
        return Pending::UpToDate;
    }
    let start = at;
    let mut steps = vec![];
    // Every hop moves up, so there is at most one per definition: the bound keeps a hop that does
    // not move (a broken edge rule) from looping for ever.
    for _ in 0..defs.len() {
        if at >= newest.revision {
            break;
        }
        let hop = defs
            .iter()
            .filter(|d| d.revision > at && d.from.is_some_and(|f| f <= at))
            .max_by_key(|d| d.revision);
        let Some(d) = hop else {
            return Pending::NoPath { installed: start };
        };
        debug_assert!(d.revision > at, "a hop from {at} must move up, not to {}", d.revision);
        steps.push(Step { from: Some(at), to: d.revision, breaking: d.breaking, security: d.security });
        at = d.revision;
    }
    if steps.is_empty() || at < newest.revision {
        // Installed revision above the newest definition, or the hops ran out below it.
        return Pending::NoPath { installed: start };
    }
    Pending::Steps { steps }
}

/// The steps of the update from `installed` to `to` (which may stop part-way along the chain),
/// refused with `update::run`'s codes unless every breaking step up to `to` is in `accepted`. Pure.
pub fn chain(installed: Option<u32>, defs: &[&Manifest], to: u32, accepted: &[u32]) -> Result<Vec<Step>, &'static str> {
    let steps = match path(installed, defs) {
        Pending::Steps { steps } | Pending::UnknownVersion { steps } => steps,
        Pending::UpToDate => return Err("update_up_to_date"),
        Pending::NoPath { .. } => return Err("update_no_path"),
        Pending::NotInCatalog => return Err("update_not_in_catalog"),
        Pending::RecordNewer => return Err("record_newer"),
    };
    let n = steps.iter().position(|s| s.to == to).ok_or("update_target_unknown")?;
    let steps = steps[..=n].to_vec();
    if steps.iter().any(|s| s.breaking && !accepted.contains(&s.to)) {
        return Err("update_breaking_not_accepted");
    }
    Ok(steps)
}

/// An upper bound of how long the app is down: the health timeout of every step's definition.
pub fn downtime_s(steps: &[Step], defs: &[&Manifest]) -> u64 {
    steps.iter().filter_map(|s| defs.iter().find(|d| d.revision == s.to)).map(|d| u64::from(d.health_timeout_s)).sum()
}

/// What an update would cost; null when there is nothing to update or it could not be measured.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Estimate {
    pub downtime_s: Option<u64>,
    /// Two copies of the app's folder and volumes: the copy kept for Undo, and room for one more.
    pub disk_bytes: Option<u64>,
}

/// The update an app can still undo, as the panel and MCP see it: the snapshot's name and the
/// record from before it (with its Windows folders) stay in `state.json`.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct UndoWindow {
    pub from: Option<u32>,
    pub to: u32,
    pub unix: u64,
}

/// One installed app's update state, for the panel and the MCP `pending_updates` tool.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct PendingApp {
    pub id: String,
    pub pending: Pending,
    pub last_update: Option<UndoWindow>,
    pub skipped_revision: Option<u32>,
    pub estimate: Estimate,
    /// The app's route is closed after an update or Undo that did not finish (the operation record
    /// names it, or its route is paused): Konak tries again at the next start.
    pub offline: bool,
    /// Why, when the operation record says: whether a copy is kept, and whether it was an Undo.
    pub offline_cause: Option<crate::update::Offline>,
}

/// Measures the given apps' folders and volumes (`backup::Apps::sizes`).
pub type Sizes<'a> = dyn Fn(&[&str]) -> Result<Vec<AppSize>, String> + 'a;

/// The disk space an update of `id` needs: two copies of its folder and volumes, as `measured`.
pub fn disk_need(measured: &[AppSize], id: &str) -> Option<u64> {
    let a = measured.iter().find(|a| a.id == id)?;
    Some(a.folder.saturating_add(a.volumes.iter().map(|v| v.bytes).sum::<u64>()).saturating_mul(2))
}

/// The apps' sizes in Konak's distro, only while it runs: an estimate never starts it.
pub fn distro_sizes(paths: &Paths, running: bool, ids: &[&str]) -> Result<Vec<AppSize>, String> {
    if !running {
        return Err("distro not running".into());
    }
    crate::backup::Apps::sizes(&crate::backup::DistroApps(paths), ids)
}

/// `pending` with each app's Undo and skip state and the estimate of its whole chain. `sizes` measures
/// the apps that have steps, all at once; when it fails the disk estimates are null, never an error.
/// `paused` says whether an app's route is paused in this process (the MCP server has no supervisor
/// and passes `|_| false`; the operation record still marks the app offline there).
pub fn pending_apps(paths: &Paths, sizes: &Sizes, paused: &dyn Fn(&str) -> bool) -> Vec<PendingApp> {
    let state = State::load(paths);
    let inflight = crate::update::inflight_offline(paths);
    let verdicts = pending(paths);
    let steps_of = |p: &Pending| match p {
        Pending::Steps { steps } | Pending::UnknownVersion { steps } => Some(steps.clone()),
        _ => None,
    };
    let to_size: Vec<&str> = verdicts.iter().filter(|(_, p)| steps_of(p).is_some()).map(|(id, _)| id.as_str()).collect();
    let measured = if to_size.is_empty() { Ok(vec![]) } else { sizes(&to_size) };
    let bytes = |id: &str| measured.as_ref().ok().and_then(|m| disk_need(m, id));
    verdicts
        .into_iter()
        .map(|(id, pending)| {
            let app = state.apps.iter().find(|a| a.id == id);
            let estimate = match steps_of(&pending) {
                Some(steps) => Estimate { downtime_s: Some(downtime_s(&steps, &catalog::definitions(&id))), disk_bytes: bytes(&id) },
                None => Estimate { downtime_s: None, disk_bytes: None },
            };
            let offline_cause = inflight.as_ref().filter(|(i, _)| *i == id).map(|(_, c)| *c);
            let offline = offline_cause.is_some() || paused(&id);
            PendingApp { last_update: app.and_then(|a| a.last_update.as_ref()).map(|l| UndoWindow { from: l.from, to: l.to, unix: l.unix }), skipped_revision: app.and_then(|a| a.skipped_revision), id, pending, estimate, offline, offline_cause }
        })
        .collect()
}

/// One entry per installed app that has something to say. Apps without a record yet (not backfilled)
/// and apps whose record cannot be read are left out: the panel shows no update state for them and
/// the floor (start, stop, route, logs, backup, remove) keeps serving them.
pub fn pending(paths: &Paths) -> Vec<(String, Pending)> {
    let Ok(state) = State::try_load(paths) else {
        return vec![];
    };
    let mut out = vec![];
    for app in &state.apps {
        let defs = catalog::definitions(&app.id);
        let verdict = match records::load(paths, &app.id) {
            Ok(Loaded::Known(rec)) => path(rec.revision, &defs),
            Ok(Loaded::Newer { .. }) => Pending::RecordNewer,
            // The legacy layout is refused at start; there is nothing to update.
            Ok(Loaded::Legacy { .. }) | Ok(Loaded::Missing) | Err(_) => continue,
        };
        let verdict = if defs.is_empty() { Pending::NotInCatalog } else { verdict };
        out.push((app.id.clone(), verdict));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn def(revision: u32, from: Option<u32>, breaking: bool, security: bool) -> Manifest {
        let mut m = catalog::all()[0].clone();
        m.revision = revision;
        m.from = from;
        m.breaking = breaking;
        m.security = security;
        m
    }

    fn run(installed: Option<u32>, defs: &[Manifest]) -> Pending {
        let refs: Vec<&Manifest> = defs.iter().collect();
        path(installed, &refs)
    }

    fn step(from: u32, to: u32, breaking: bool, security: bool) -> Step {
        Step { from: Some(from), to, breaking, security }
    }

    #[test]
    fn up_to_date() {
        let defs = [def(1, None, false, false), def(2, Some(1), false, false)];
        assert_eq!(run(Some(2), &defs), Pending::UpToDate);
    }

    /// A definition that is an edge from its own revision (`from` at or below it) is never a hop:
    /// the walk stops with no path instead of standing still.
    #[test]
    fn a_dead_end_after_a_step_is_no_path_and_never_loops() {
        let defs = [def(1, None, false, false), def(2, Some(1), false, false), def(3, Some(3), false, false)];
        assert_eq!(run(Some(1), &defs), Pending::NoPath { installed: 1 });
        assert_eq!(run(Some(2), &defs), Pending::NoPath { installed: 2 });
    }

    #[test]
    fn single_step() {
        let defs = [def(1, None, false, false), def(2, Some(1), false, false)];
        assert_eq!(run(Some(1), &defs), Pending::Steps { steps: vec![step(1, 2, false, false)] });
    }

    #[test]
    fn chain_takes_highest_reachable_hop() {
        let defs = [
            def(1, None, false, false),
            def(2, Some(1), false, false),
            def(3, Some(2), false, false),
            def(4, Some(2), false, false),
        ];
        assert_eq!(
            run(Some(1), &defs),
            Pending::Steps { steps: vec![step(1, 2, false, false), step(2, 4, false, false)] }
        );
    }

    #[test]
    fn breaking_flags_carried_per_step() {
        let defs = [
            def(1, None, false, false),
            def(2, Some(1), true, false),
            def(3, Some(2), false, true),
        ];
        assert_eq!(
            run(Some(1), &defs),
            Pending::Steps { steps: vec![step(1, 2, true, false), step(2, 3, false, true)] }
        );
    }

    #[test]
    fn no_path_when_stepping_stone_missing() {
        let defs = [def(1, None, false, false), def(3, Some(2), false, false)];
        assert_eq!(run(Some(1), &defs), Pending::NoPath { installed: 1 });
    }

    #[test]
    fn no_path_reports_the_installed_revision_after_a_partial_chain() {
        let defs = [
            def(1, None, false, false),
            def(2, Some(1), false, false),
            def(4, Some(3), false, false),
        ];
        assert_eq!(run(Some(1), &defs), Pending::NoPath { installed: 1 });
    }

    #[test]
    fn installed_above_newest_is_no_path() {
        let defs = [def(1, None, false, false), def(2, Some(1), false, false)];
        assert_eq!(run(Some(5), &defs), Pending::NoPath { installed: 5 });
    }

    #[test]
    fn unknown_is_one_breaking_step() {
        let defs = [def(1, None, false, false), def(2, Some(1), false, true)];
        assert_eq!(
            run(None, &defs),
            Pending::UnknownVersion { steps: vec![Step { from: None, to: 2, breaking: true, security: true }] }
        );
    }

    #[test]
    fn newer_record_and_not_in_catalog() {
        assert_eq!(run(Some(1), &[]), Pending::NotInCatalog);
        assert_eq!(run(None, &[]), Pending::NotInCatalog);
        let json = serde_json::to_string(&Pending::RecordNewer).unwrap();
        assert_eq!(json, r#"{"kind":"record_newer"}"#);
    }

    #[test]
    fn chain_stops_at_the_target_and_needs_every_breaking_step_accepted() {
        let defs = [def(1, None, false, false), def(2, Some(1), true, false), def(3, Some(2), false, true)];
        let refs: Vec<&Manifest> = defs.iter().collect();
        assert_eq!(chain(Some(1), &refs, 2, &[2]).unwrap(), [step(1, 2, true, false)]);
        assert_eq!(chain(Some(1), &refs, 3, &[2]).unwrap(), [step(1, 2, true, false), step(2, 3, false, true)]);
        assert_eq!(chain(Some(1), &refs, 3, &[]).unwrap_err(), "update_breaking_not_accepted");
        assert_eq!(chain(Some(1), &refs, 4, &[2]).unwrap_err(), "update_target_unknown");
        assert_eq!(chain(Some(3), &refs, 3, &[]).unwrap_err(), "update_up_to_date");
        assert_eq!(chain(Some(1), &[], 3, &[]).unwrap_err(), "update_not_in_catalog");
        assert_eq!(chain(Some(9), &refs, 3, &[]).unwrap_err(), "update_no_path");
        // The upper bound of the downtime: every step's health timeout.
        let mut timed = defs.clone();
        timed[1].health_timeout_s = 100;
        timed[2].health_timeout_s = 20;
        let refs: Vec<&Manifest> = timed.iter().collect();
        assert_eq!(downtime_s(&chain(Some(1), &refs, 3, &[2]).unwrap(), &refs), 120);
        assert_eq!(downtime_s(&chain(Some(1), &refs, 2, &[2]).unwrap(), &refs), 100);
    }
}
