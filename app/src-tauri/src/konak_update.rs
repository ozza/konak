//! Konak's own updates (Tauri's updater; design: `.audit/app-updates/design.md`, "Konak self-update").
//!
//! Konak looks for a newer version at start and once a day. The user installs it from the Updates
//! page, or, with "Update Konak automatically" on, Konak installs it at night (03:00-05:00 local).
//! Installing never cuts an operation: it is refused while the run guard is held or any app
//! operation runs, and it holds the guard itself while the new version downloads. The updater
//! checks the download's signature against the public key in `tauri.conf.json`, refuses older
//! versions (its default comparison), then starts the installer in the same folder and exits
//! Konak; the installer starts it again.
//!
//! This module keeps what the panel shows and the rules; `lib.rs` talks to the updater.

use serde::Serialize;
use std::sync::Mutex;

/// A day between checks, in seconds.
pub const CHECK_EVERY: u64 = 24 * 3600;

/// The newer version the last check found.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Offer {
    pub version: String,
    /// The release notes from the update manifest, shown as plain text.
    pub notes: Option<String>,
}

/// What the Updates page shows about Konak itself.
#[derive(Serialize, Clone, Debug, PartialEq, Default)]
pub struct Status {
    /// This build's version.
    pub current: String,
    pub offer: Option<Offer>,
    /// Unix time of the last check that reached the update server.
    pub checked_at: Option<u64>,
    /// The last check's or install's error code (`errors.*`); cleared by the next success.
    pub error: Option<String>,
    /// A download or install is under way.
    pub installing: bool,
}

static STATUS: Mutex<Option<Status>> = Mutex::new(None);

/// The current status, with this build's version.
pub fn status() -> Status {
    let mut s = STATUS.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default();
    s.current = env!("CARGO_PKG_VERSION").to_string();
    s
}

/// Changes the status in place.
pub fn update_status(f: impl FnOnce(&mut Status)) -> Status {
    let mut slot = STATUS.lock().unwrap_or_else(|e| e.into_inner());
    let s = slot.get_or_insert_with(Status::default);
    f(s);
    drop(slot);
    status()
}

/// Why Konak may not install its update now, or `None`. `setup_done`: Konak's own setup finished;
/// `held`: the run guard's refusal code when an operation holds it (`lib::held_reason`);
/// `apps_busy`: an app operation (install, remove, update, ...) runs.
pub fn refusal(setup_done: bool, held: Option<String>, apps_busy: bool) -> Option<String> {
    if !setup_done {
        return Some("konak_update_setup".into());
    }
    if let Some(code) = held {
        return Some(code);
    }
    apps_busy.then(|| "konak_update_apps_busy".into())
}

/// Whether a check is due: none yet, or the last one was `CHECK_EVERY` ago (or the clock went back).
pub fn check_due(last: Option<u64>, now: u64) -> bool {
    match last {
        None => true,
        Some(t) => now < t || now - t >= CHECK_EVERY,
    }
}

/// Whether the automatic install may start: the setting is on, a newer version is known, and the
/// local hour is in the night window (03:00 to 04:59).
pub fn auto_install_due(auto_update: bool, offer: bool, local_hour: u8) -> bool {
    auto_update && offer && (3..5).contains(&local_hour)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusal_names_the_first_reason() {
        assert_eq!(refusal(false, Some("backup_running".into()), true).as_deref(), Some("konak_update_setup"));
        assert_eq!(refusal(true, Some("backup_running".into()), true).as_deref(), Some("backup_running"));
        assert_eq!(refusal(true, None, true).as_deref(), Some("konak_update_apps_busy"));
        assert_eq!(refusal(true, None, false), None);
    }

    #[test]
    fn a_check_is_due_daily_and_after_the_clock_went_back() {
        assert!(check_due(None, 1000));
        assert!(!check_due(Some(1000), 1000 + CHECK_EVERY - 1));
        assert!(check_due(Some(1000), 1000 + CHECK_EVERY));
        assert!(check_due(Some(1000), 999));
    }

    #[test]
    fn the_automatic_install_runs_only_at_night_when_on() {
        for hour in 0..24u8 {
            assert_eq!(auto_install_due(true, true, hour), hour == 3 || hour == 4, "hour {hour}");
        }
        assert!(!auto_install_due(false, true, 3));
        assert!(!auto_install_due(true, false, 3));
    }

    #[test]
    fn the_status_carries_this_builds_version() {
        let s = update_status(|s| s.error = Some("x".into()));
        assert_eq!(s.current, env!("CARGO_PKG_VERSION"));
        assert_eq!(s.error.as_deref(), Some("x"));
        update_status(|s| s.error = None);
    }
}
