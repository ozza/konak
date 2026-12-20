//! Update paths: from an install record's revision to the newest catalog definition.

use serde::Serialize;

use crate::catalog::{self, AppDefinition, Manifest};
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
    let Some(newest) = defs.iter().max_by_key(|m| m.revision()) else {
        return Pending::NotInCatalog;
    };
    let Some(mut at) = installed else {
        return Pending::UnknownVersion {
            steps: vec![Step { from: None, to: newest.revision(), breaking: true, security: newest.security() }],
        };
    };
    if at == newest.revision() {
        return Pending::UpToDate;
    }
    let start = at;
    let mut steps = vec![];
    // Every hop moves up, so there is at most one per definition: the bound keeps a hop that does
    // not move (a broken edge rule) from looping for ever.
    for _ in 0..defs.len() {
        if at >= newest.revision() {
            break;
        }
        let hop = defs
            .iter()
            .filter(|d| d.revision() > at && d.from().is_some_and(|f| f <= at))
            .max_by_key(|d| d.revision());
        let Some(d) = hop else {
            return Pending::NoPath { installed: start };
        };
        debug_assert!(d.revision() > at, "a hop from {at} must move up, not to {}", d.revision());
        steps.push(Step { from: Some(at), to: d.revision(), breaking: d.breaking(), security: d.security() });
        at = d.revision();
    }
    if steps.is_empty() || at < newest.revision() {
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
    steps.iter().filter_map(|s| defs.iter().find(|d| d.revision() == s.to)).map(|d| u64::from(d.health_timeout_s())).sum()
}

/// What an update would cost; null when there is nothing to update or it could not be measured.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Estimate {
    pub downtime_s: Option<u64>,
    /// The free room the update needs before its pull (`update::disk_needed`): the new images, the
    /// app's state size (its new revision may rewrite all of it while the snapshot keeps the old
    /// data) and a margin, as the update's own check counts them. Without the state size (the
    /// distro is stopped, or the size could not be read) it is the least room, images and margin;
    /// the update itself measures the state. None when there is nothing to update.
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
    /// Why, when the operation record says: whether a snapshot is kept, and whether it was an Undo.
    pub offline_cause: Option<crate::update::Offline>,
}

/// `pending` with each app's Undo and skip state and the estimate of its whole chain.
/// `paused` says whether an app's route is paused in this process (the MCP server has no supervisor
/// and passes `|_| false`; the operation record still marks the app offline there). `state_size` gives
/// an app's state size (`update::state_bytes`), asked only for an app with an update and only when
/// `running` says the distro already runs (asked once): measuring starts a stopped distro.
pub fn pending_apps(paths: &Paths, paused: &dyn Fn(&str) -> bool, running: &dyn Fn() -> bool, state_size: &dyn Fn(&str) -> Option<u64>) -> Vec<PendingApp> {
    let is_running = std::cell::OnceCell::new();
    let state = State::load(paths);
    let inflight = crate::update::inflight_offline(paths);
    let verdicts = pending(paths);
    let steps_of = |p: &Pending| match p {
        Pending::Steps { steps } | Pending::UnknownVersion { steps } => Some(steps.clone()),
        _ => None,
    };
    verdicts
        .into_iter()
        .map(|(id, pending)| {
            let app = state.apps.iter().find(|a| a.id == id);
            let estimate = match steps_of(&pending) {
                Some(steps) => Estimate { downtime_s: Some(downtime_s(&steps, &catalog::definitions(&id))), disk_bytes: Some(crate::update::disk_needed(if *is_running.get_or_init(running) { state_size(&id).unwrap_or(0) } else { 0 })) },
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
/// the floor (start, stop, route, logs, backup, remove) keeps serving them. An unreadable record or
/// `state.json` is logged by its loader (`records::load`, `State::try_load`). An app the catalog
/// lacks is `NotInCatalog` through `path`, unless its record is a newer Konak's (`RecordNewer`).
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
        out.push((app.id.clone(), verdict));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn def(revision: u32, from: Option<u32>, breaking: bool, security: bool) -> Manifest {
        let mut m = catalog::all()[0].clone();
        m.definition_mut().revision = revision;
        m.definition_mut().from = from;
        m.definition_mut().breaking = breaking;
        m.definition_mut().security = security;
        m
    }

    /// The app's state is measured only in a running distro: a stopped one is never asked (the
    /// measure would start it), and the estimate is then the least room, without the state.
    #[test]
    fn pending_apps_measures_the_state_only_in_a_running_distro() {
        let paths = crate::settings::tests::temp_paths("pending-measure");
        let mut s = crate::installer::State { done: true, ..crate::installer::State::default() };
        s.apps.push(crate::installer::InstalledApp { id: "nextcloud".into(), name: "git".into(), installed_unix: 1, claimed: true, stopped: false, last_update: None, skipped_revision: None });
        s.save(&paths);
        let newest = catalog::get("nextcloud").unwrap();
        crate::records::save(&paths, &crate::records::InstallRecord { revision: None, ..crate::records::from_catalog(newest) }).unwrap();
        let asked = std::cell::RefCell::new(vec![]);
        let measure = |id: &str| {
            asked.borrow_mut().push(id.to_string());
            Some(3 << 30)
        };
        let checked = std::cell::Cell::new(0);
        let stopped = pending_apps(&paths, &|_| false, &|| { checked.set(checked.get() + 1); false }, &measure);
        let asked_stopped = asked.borrow().len();
        let running = pending_apps(&paths, &|_| false, &|| true, &measure);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(asked_stopped, 0, "no distro call while it is stopped");
        assert_eq!(checked.get(), 1, "the running check is made once");
        assert_eq!(stopped[0].estimate.disk_bytes, Some(crate::update::disk_needed(0)));
        assert_eq!(*asked.borrow(), ["nextcloud"]);
        assert_eq!(running[0].estimate.disk_bytes, Some(crate::update::disk_needed(3 << 30)));
    }

    fn app(id: &str) -> crate::installer::InstalledApp {
        crate::installer::InstalledApp { id: id.into(), name: id.into(), installed_unix: 1, claimed: true, stopped: false, last_update: None, skipped_revision: None }
    }

    /// A record of a newer Konak stays `record_newer` for an app the catalog no longer has (no
    /// update is offered either way, but the cause is the record, not the catalog); an app the
    /// catalog lacks with a record of this Konak is `not_in_catalog`.
    #[test]
    fn a_newer_record_of_an_app_not_in_the_catalog_is_record_newer() {
        let paths = crate::settings::tests::temp_paths("pending-newer-departed");
        let mut s = crate::installer::State { done: true, ..crate::installer::State::default() };
        s.apps.push(app("forgejo"));
        s.apps.push(app("departed-two"));
        s.save(&paths);
        std::fs::create_dir_all(paths.records_dir()).unwrap();
        std::fs::write(paths.records_dir().join("forgejo.json"), format!(r#"{{"format":{},"definition":{{"port":17150,"health_path":"/"}}}}"#, records::FORMAT + 1)).unwrap();
        let mut known = records::from_catalog(&catalog::all()[0].with_port(17151));
        known.definition.definition_mut().id = "departed-two".into();
        records::save(&paths, &known).unwrap();
        let got = pending(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(got, [("forgejo".to_string(), Pending::RecordNewer), ("departed-two".to_string(), Pending::NotInCatalog)]);
    }

    /// An app whose record cannot be read, and every app when `state.json` cannot be read, are
    /// left out of the update list; neither is silent: the reason is in the log.
    #[test]
    fn pending_leaves_out_unreadable_records_and_state_with_a_log_line() {
        let paths = crate::settings::tests::temp_paths("pending-unreadable");
        let mut s = crate::installer::State { done: true, ..crate::installer::State::default() };
        s.apps.push(app("nextcloud"));
        s.save(&paths);
        std::fs::create_dir_all(paths.records_dir()).unwrap();
        std::fs::write(paths.records_dir().join("nextcloud.json"), "not json").unwrap();
        let without_record = pending(&paths);
        std::fs::write(paths.state_file(), "not json").unwrap();
        let without_state = pending(&paths);
        let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(without_record.is_empty() && without_state.is_empty());
        assert!(log.contains("record nextcloud: unreadable"), "{log}");
        assert!(log.contains("state.json unreadable"), "{log}");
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
        timed[1].definition_mut().health_timeout_s = 100;
        timed[2].definition_mut().health_timeout_s = 20;
        let refs: Vec<&Manifest> = timed.iter().collect();
        assert_eq!(downtime_s(&chain(Some(1), &refs, 3, &[2]).unwrap(), &refs), 120);
        assert_eq!(downtime_s(&chain(Some(1), &refs, 2, &[2]).unwrap(), &refs), 100);
    }
}
