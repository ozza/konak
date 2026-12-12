//! Konak's own updates (Tauri's updater; design: `.audit/app-updates/design.md`, "Konak self-update").
//!
//! Konak looks for a newer version two minutes after start and once a day (an hour after a failed
//! check). The user installs it from the Updates
//! page, or, with "Update Konak automatically" on, Konak installs it at night (03:00-05:00 local).
//! Installing never cuts an operation: it is refused while Konak starts, sets up or repairs, while
//! the run guard is held or any app operation runs, and it holds the guard itself while the new
//! version downloads. The updater checks the download's signature against the public key in
//! `tauri.conf.json` (the release key, `RELEASE_KEY_ID`), and that the signature names the
//! announced version (`requireSignedVersion`); it refuses older versions (its default comparison),
//! then starts the installer in the same folder and exits Konak; the installer starts it again.
//!
//! This module keeps what the panel shows and the rules; `lib.rs` talks to the updater.

use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

/// A day between checks, in seconds.
pub const CHECK_EVERY: u64 = 24 * 3600;

/// After a failed check (offline at start), the next one comes this much later, not a day.
pub const RETRY_AFTER: u64 = 3600;

/// The key id of the release key whose public half `tauri.conf.json` must hold (minisign's
/// display order). Every installed Konak trusts that key for good; a test checks the config.
pub const RELEASE_KEY_ID: &str = "895AE848C949A6C5";

/// A file in Konak's home: the Konak that starts after an update shows its window, as the one the
/// user clicked "Install now" in had it. Written only by a manual install.
pub const SHOW_AFTER_UPDATE: &str = "show-after-update";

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

/// Set while Konak's start sequence runs (storage check, boot files, recovery, re-renders).
static STARTING: AtomicBool = AtomicBool::new(false);

/// Marks the start sequence as running until the returned value is dropped (also on a panic).
pub fn starting() -> Starting {
    STARTING.store(true, Ordering::SeqCst);
    Starting(())
}

/// Clears the start-sequence flag when dropped (`starting`).
pub struct Starting(());

impl Drop for Starting {
    fn drop(&mut self) {
        STARTING.store(false, Ordering::SeqCst);
    }
}

/// Whether Konak's start sequence still runs.
pub fn is_starting() -> bool {
    STARTING.load(Ordering::SeqCst)
}

/// Why Konak may not install its update now, or `None`. `setup_done`: Konak's own setup finished;
/// `own_work`: Konak starts, sets up or repairs its network access; `held`: the run guard's refusal
/// code when an operation holds it (`lib::held_reason`); `apps_busy`: an app operation (install,
/// remove, update, ...) runs.
pub fn refusal(setup_done: bool, own_work: bool, held: Option<String>, apps_busy: bool) -> Option<String> {
    if !setup_done {
        return Some("konak_update_setup".into());
    }
    if own_work {
        return Some("konak_update_wait".into());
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

/// The `last` time for `check_due` after a check at `now`: a failed one is tried again after
/// `RETRY_AFTER`, a good one after `CHECK_EVERY`.
pub fn next_last_try(now: u64, ok: bool) -> u64 {
    if ok {
        now
    } else {
        (now + RETRY_AFTER).saturating_sub(CHECK_EVERY)
    }
}

/// Whether the installer may be downloaded from `download`: over the same scheme and from the same
/// host as the update endpoint (GitHub, which redirects to its own download host). The signature
/// protects the bytes; this keeps a changed manifest from sending every Konak to another server.
pub fn download_allowed(endpoint: &tauri::Url, download: &tauri::Url) -> bool {
    endpoint.scheme() == download.scheme() && endpoint.host_str().is_some() && endpoint.host_str() == download.host_str()
}

/// The error code for a failed download: a signature the release key did not make, or one that
/// names another version than the manifest, is not worth retrying.
pub fn download_error_code(e: &tauri_plugin_updater::Error) -> &'static str {
    use tauri_plugin_updater::Error as E;
    match e {
        E::Minisign(_) | E::Base64(_) | E::SignatureUtf8(_) | E::SignedVersionMismatch { .. } | E::MissingSignedVersion => "konak_update_signature",
        _ => "konak_update_download",
    }
}

/// Whether this process runs with an elevated token ("Run as administrator"). Konak then does not
/// start an installer it wrote to the user's own temp folder, where a same-user process could swap it.
pub fn elevated() -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: the pseudo handle of this process; `token` is closed below.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return false;
    }
    let mut e = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut len = 0u32;
    let size = std::mem::size_of::<TOKEN_ELEVATION>() as u32;
    // SAFETY: `e` is a TOKEN_ELEVATION of `size` bytes.
    let ok = unsafe { GetTokenInformation(token, TokenElevation, &mut e as *mut _ as *mut _, size, &mut len) } != 0;
    // SAFETY: opened above.
    unsafe { CloseHandle(token) };
    ok && e.TokenIsElevated != 0
}

/// Removes the installers earlier updates left in the temp folder (`<app>-<version>-updater-*`;
/// the updater exits before it could), once they are an hour old.
pub fn remove_old_installers(temp: &std::path::Path, now: std::time::SystemTime) {
    let Ok(entries) = std::fs::read_dir(temp) else { return };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let ours = name.starts_with("Konak-") && name.contains("-updater-");
        let old = e.metadata().and_then(|m| m.modified()).is_ok_and(|t| now.duration_since(t).is_ok_and(|d| d.as_secs() >= 3600));
        if ours && old && e.path().is_dir() {
            let _ = std::fs::remove_dir_all(e.path());
        }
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
        assert_eq!(refusal(false, true, Some("backup_running".into()), true).as_deref(), Some("konak_update_setup"));
        assert_eq!(refusal(true, true, Some("backup_running".into()), true).as_deref(), Some("konak_update_wait"));
        assert_eq!(refusal(true, false, Some("backup_running".into()), true).as_deref(), Some("backup_running"));
        assert_eq!(refusal(true, false, None, true).as_deref(), Some("konak_update_apps_busy"));
        assert_eq!(refusal(true, false, None, false), None);
    }

    #[test]
    fn the_start_flag_clears_when_dropped() {
        let s = starting();
        assert!(is_starting());
        drop(s);
        assert!(!is_starting());
    }

    #[test]
    fn a_failed_check_is_retried_after_an_hour() {
        assert_eq!(CHECK_EVERY, 86_400);
        assert_eq!(RETRY_AFTER, 3_600);
        let now = 10 * CHECK_EVERY;
        assert!(!check_due(Some(next_last_try(now, true)), now + CHECK_EVERY - 1));
        assert!(!check_due(Some(next_last_try(now, false)), now + RETRY_AFTER - 1));
        assert!(check_due(Some(next_last_try(now, false)), now + RETRY_AFTER));
        assert!(!check_due(Some(now), now), "not due again at the same second");
    }

    #[test]
    fn the_installer_comes_from_the_endpoints_host_only() {
        let url = |s: &str| tauri::Url::parse(s).unwrap();
        let endpoint = url("https://github.com/ozza/konak/releases/latest/download/latest.json");
        assert!(download_allowed(&endpoint, &url("https://github.com/ozza/konak/releases/download/v0.1.1/Konak_0.1.1_x64-setup.exe")));
        assert!(!download_allowed(&endpoint, &url("http://github.com/ozza/konak/releases/download/v0.1.1/x.exe")));
        assert!(!download_allowed(&endpoint, &url("https://example.com/Konak_0.1.1_x64-setup.exe")));
        assert!(!download_allowed(&endpoint, &url("https://github.com.example.com/x.exe")));
    }

    #[test]
    fn signature_failures_have_their_own_code() {
        use tauri_plugin_updater::Error as E;
        assert_eq!(download_error_code(&E::MissingSignedVersion), "konak_update_signature");
        assert_eq!(download_error_code(&E::SignedVersionMismatch { signed: "0.1.0".into(), announced: "9.9.9".into() }), "konak_update_signature");
        assert_eq!(download_error_code(&E::ReleaseNotFound), "konak_update_download");
    }

    #[test]
    fn old_installers_are_removed_from_the_temp_folder() {
        let temp = std::env::temp_dir().join(format!("konak-test-installers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        for d in ["Konak-0.1.1-updater-abc123", "Other-0.1.1-updater-x", "Konak-notes"] {
            std::fs::create_dir_all(temp.join(d)).unwrap();
        }
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(2 * 3600);
        remove_old_installers(&temp, std::time::SystemTime::now());
        assert!(temp.join("Konak-0.1.1-updater-abc123").exists(), "younger than an hour");
        remove_old_installers(&temp, later);
        assert!(!temp.join("Konak-0.1.1-updater-abc123").exists());
        assert!(temp.join("Other-0.1.1-updater-x").exists() && temp.join("Konak-notes").exists());
        std::fs::remove_dir_all(&temp).unwrap();
    }

    /// The updater settings every installed Konak keeps for good: the release key, the GitHub
    /// endpoint, signed versions, no downgrade and no extra installer arguments. `release.ps1`
    /// checks the same before it builds.
    #[test]
    fn the_updater_config_is_the_release_config() {
        use base64::Engine;
        let conf: serde_json::Value = serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let u = &conf["plugins"]["updater"];
        let mut keys: Vec<&str> = u.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(keys, ["endpoints", "pubkey", "requireSignedVersion", "windows"]);
        assert_eq!(u["requireSignedVersion"], true);
        assert_eq!(u["endpoints"], serde_json::json!(["https://github.com/ozza/konak/releases/latest/download/latest.json"]));
        assert_eq!(u["windows"], serde_json::json!({ "installMode": "passive" }));
        assert_eq!(conf["bundle"]["windows"]["allowDowngrades"], false);
        let b64 = base64::engine::general_purpose::STANDARD;
        let text = String::from_utf8(b64.decode(u["pubkey"].as_str().unwrap()).unwrap()).unwrap();
        let line = text.lines().filter(|l| !l.trim().is_empty()).nth(1).unwrap();
        let bytes = b64.decode(line.trim()).unwrap();
        let id: String = bytes[2..10].iter().rev().map(|b| format!("{b:02X}")).collect();
        assert_eq!(id, RELEASE_KEY_ID);
        assert!(text.contains(RELEASE_KEY_ID), "the key's own comment names the same id");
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
