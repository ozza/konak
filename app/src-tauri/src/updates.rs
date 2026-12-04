//! Update paths: from an install record's revision to the newest catalog definition.

use serde::Serialize;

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
    while at < newest.revision {
        let hop = defs
            .iter()
            .filter(|d| d.revision > at && d.from.is_some_and(|f| f <= at))
            .max_by_key(|d| d.revision);
        let Some(d) = hop else {
            return Pending::NoPath { installed: start };
        };
        steps.push(Step { from: Some(at), to: d.revision, breaking: d.breaking, security: d.security });
        at = d.revision;
    }
    if steps.is_empty() {
        // Installed revision above the newest definition.
        return Pending::NoPath { installed: start };
    }
    Pending::Steps { steps }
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
            Ok(Loaded::Missing) | Err(_) => continue,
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
}
