//! The user's settings (`settings.json` in the Konak home) and the backup password.
//!
//! Settings are read and written whole by the panel's Settings page. Validation errors are short
//! codes the panel shows through the `errors.*` locale keys (`settings_time`, ...). The backup
//! password is never part of `Settings`: it is stored apart, protected with DPAPI for the current
//! Windows user (`backup-password.dpapi`), and is never returned, logged or put in a backup.

use crate::paths::{skip_elevation, Paths};
use age::secrecy::SecretString;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Settings {
    /// `system` (the Windows display language), `tr` or `en`. Stored only; the panel applies it.
    pub language: String,
    /// Start Konak with Windows (the per-user Run value).
    pub autostart: bool,
    /// Look for a newer Konak once a day (`konak_update`); on by default.
    pub konak_update_check: bool,
    /// Install Konak's own updates on their own, at night (`konak_update`); off by default.
    pub konak_auto_update: bool,
    pub backup: BackupSettings,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct BackupSettings {
    /// A Windows folder (drive path or UNC share); `None` until the user picks one.
    pub location: Option<String>,
    pub schedule: Schedule,
    /// How many of Konak's backup files to keep in the location, 1 to 100.
    pub keep: u32,
    pub include: Include,
    /// Read-only: whether a backup password is stored. Filled in by `load`; a value sent by the
    /// panel is ignored.
    #[serde(skip_deserializing)]
    pub password_set: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Schedule {
    /// `off`, `daily` or `weekly`.
    pub kind: String,
    /// Local time, `HH:MM` (24 hours).
    pub time: String,
    /// For `weekly`: 0 = Sunday ... 6 = Saturday (JavaScript's `getDay`, Windows' `wDayOfWeek`).
    pub weekday: u8,
}

/// What a backup holds. An app's state (settings, databases) is always in with the app; its cache
/// never is. User files are in only when ticked: none is by default (owner's decision, 2026-12-05).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(from = "IncludeFile")]
pub struct Include {
    /// App ids to back up; empty means every installed app.
    pub apps: Vec<String>,
    /// Libraries (`catalog::LIBRARIES`) whose folder is backed up, once each.
    pub libraries: Vec<String>,
    /// App ids whose content folders are backed up (with the app, when the app is backed up).
    pub content: Vec<String>,
}

/// `Include` as read from a file: earlier builds stored the Photos and Media choices as `photos`
/// and `media`; a ticked one is the same choice as that library ticked now.
#[derive(Deserialize, Default)]
#[serde(default)]
struct IncludeFile {
    apps: Vec<String>,
    libraries: Vec<String>,
    content: Vec<String>,
    photos: bool,
    media: bool,
}

impl From<IncludeFile> for Include {
    fn from(f: IncludeFile) -> Self {
        let mut libraries = f.libraries;
        for (library, on) in [("photos", f.photos), ("media", f.media)] {
            if on {
                libraries.push(library.to_string());
            }
        }
        libraries.sort();
        libraries.dedup();
        Include { apps: f.apps, libraries, content: f.content }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Settings { language: "system".into(), autostart: true, konak_update_check: true, konak_auto_update: false, backup: BackupSettings::default() }
    }
}

impl Default for BackupSettings {
    fn default() -> Self {
        BackupSettings { location: None, schedule: Schedule::default(), keep: 7, include: Include::default(), password_set: false }
    }
}

impl Default for Schedule {
    fn default() -> Self {
        Schedule { kind: "daily".into(), time: "03:00".into(), weekday: 0 }
    }
}

pub const MAX_KEEP: u32 = 100;

fn file(paths: &Paths) -> PathBuf {
    paths.home.join("settings.json")
}

/// `HH:MM` as hours and minutes.
pub fn parse_time(t: &str) -> Option<(u8, u8)> {
    let (h, m) = t.split_once(':')?;
    if h.len() != 2 || m.len() != 2 || !h.bytes().chain(m.bytes()).all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (h, m) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60).then_some((h, m))
}

/// The damaged settings file last logged, by path and write time: `load` runs on every supervisor
/// tick, and one file is logged once, not every 10 seconds.
static DAMAGED_LOGGED: Mutex<Option<(PathBuf, Option<std::time::SystemTime>)>> = Mutex::new(None);

/// The settings, with `password_set` filled in. A missing file gives the defaults; a damaged one too,
/// with a line in the log once per version of the file (saving from the panel then replaces it).
pub fn load(paths: &Paths) -> Settings {
    let path = file(paths);
    let mut s = match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| {
            let key = (path.clone(), std::fs::metadata(&path).and_then(|m| m.modified()).ok());
            let mut logged = DAMAGED_LOGGED.lock().unwrap_or_else(|e| e.into_inner());
            if logged.as_ref() != Some(&key) {
                *logged = Some(key);
                crate::log(paths, &format!("settings.json unreadable, using the defaults: {e}"));
            }
            Settings::default()
        }),
        Err(_) => Settings::default(),
    };
    s.backup.password_set = password_set(paths);
    s
}

/// `Err` when settings.json is there but cannot be read: a save then replaces the user's settings
/// with the defaults `load` gives. A missing file is fine.
pub fn readable(paths: &Paths) -> Result<(), String> {
    match std::fs::read_to_string(file(paths)) {
        Ok(text) => serde_json::from_str::<Settings>(&text).map(|_| ()).map_err(|e| format!("settings.json is unreadable: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("cannot read settings.json: {e}")),
    }
}

/// Lower-case, backslash-separated, without a trailing separator or a verbatim prefix, as Windows
/// resolves it: the nearest existing folder on the way is canonicalized (junctions, links, subst
/// drives and 8.3 short names resolved) and the missing rest added, so a folder not made yet behind
/// a junction compares as the place it would land in.
pub(crate) fn norm(p: &Path) -> String {
    let mut rest = vec![];
    let mut at = p;
    let p = loop {
        if let Ok(c) = std::fs::canonicalize(at) {
            break rest.iter().rev().fold(c, |acc: std::path::PathBuf, part| acc.join(part));
        }
        match (at.parent(), at.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                at = parent;
            }
            _ => break p.to_path_buf(),
        }
    };
    let s = p.to_string_lossy().replace('/', "\\");
    let s = s.strip_prefix(r"\\?\UNC\").map(|r| format!(r"\\{r}")).unwrap_or_else(|| s.strip_prefix(r"\\?\").unwrap_or(&s).to_string());
    s.trim_end_matches('\\').to_lowercase()
}

/// `inner` is `outer` or inside it.
pub fn inside(inner: &Path, outer: &Path) -> bool {
    let (i, o) = (norm(inner), norm(outer));
    i == o || i.starts_with(&format!("{o}\\"))
}

/// A drive path (`D:\...`) or a UNC share (`\\server\share\...`, also written `//server/share/...`,
/// which Windows opens the same way).
fn absolute_windows_path(p: &str) -> bool {
    let p = &p.replace('/', "\\");
    let b = p.as_bytes();
    let drive = b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/');
    let unc = p.starts_with(r"\\") && !p.starts_with(r"\\?\") && !p.starts_with(r"\\.\") && p[2..].split('\\').filter(|s| !s.is_empty()).count() >= 2;
    drive || unc
}

/// A UNC path (`\\host\share`, `\\?\UNC\host\share`, `\\.\UNC\host\share`, `\??\UNC\host\share`,
/// `//host/share`), or a device or NT path other than a drive path, whose host is not on the
/// local network. Windows signs in to the host of a share with the user's account (NTLM) as soon
/// as the path is opened, so this is decided from the text and the host's addresses alone, before
/// anything opens it: every address must be private, link-local, this PC's own (loopback), or
/// inside an on-link prefix of one of this PC's adapters (a home NAS's public IPv6 address), and
/// a name that resolves nowhere counts as remote.
pub fn remote_unc(p: &str) -> bool {
    use std::net::ToSocketAddrs;
    remote_unc_with(p, &|host| (host, 445).to_socket_addrs().map(|a| a.map(|s| s.ip()).collect()).unwrap_or_default(), &on_link_prefixes)
}

/// This PC's own addresses with their on-link prefix lengths, from the adapters that are up
/// (tunnels left out: their prefixes are not a link of this PC). Empty when Windows cannot say.
fn on_link_prefixes() -> Vec<(std::net::IpAddr, u8)> {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    use windows_sys::Win32::Foundation::ERROR_BUFFER_OVERFLOW;
    use windows_sys::Win32::NetworkManagement::IpHelper::{GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_FRIENDLY_NAME, GAA_FLAG_SKIP_MULTICAST, IF_TYPE_TUNNEL, IP_ADAPTER_ADDRESSES_LH};
    use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN, SOCKADDR_IN6};
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER | GAA_FLAG_SKIP_FRIENDLY_NAME;
    let mut size: u32 = 16 * 1024;
    // u64 cells: the adapter records need 8-byte alignment.
    let mut buf: Vec<u64> = vec![];
    for _ in 0..3 {
        buf = vec![0; (size as usize).div_ceil(8)];
        // SAFETY: `buf` holds `size` bytes, as the call is told.
        match unsafe { GetAdaptersAddresses(AF_UNSPEC as u32, flags, std::ptr::null(), buf.as_mut_ptr().cast(), &mut size) } {
            0 => break,
            ERROR_BUFFER_OVERFLOW => buf.clear(),
            _ => return vec![],
        }
    }
    let mut out = vec![];
    let mut adapter = if buf.is_empty() { std::ptr::null() } else { buf.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>() };
    // SAFETY: the list and its addresses live in `buf`, linked by `Next`, and end with a null.
    while let Some(a) = unsafe { adapter.as_ref() } {
        if a.OperStatus == IfOperStatusUp && a.IfType != IF_TYPE_TUNNEL {
            let mut unicast = a.FirstUnicastAddress;
            while let Some(u) = unsafe { unicast.as_ref() } {
                let sa = u.Address.lpSockaddr;
                let ip = match unsafe { sa.as_ref() }.map(|s| s.sa_family) {
                    Some(AF_INET) => Some(IpAddr::V4(Ipv4Addr::from(u32::from_be(unsafe { (*sa.cast::<SOCKADDR_IN>()).sin_addr.S_un.S_addr })))),
                    Some(AF_INET6) => Some(IpAddr::V6(Ipv6Addr::from(unsafe { (*sa.cast::<SOCKADDR_IN6>()).sin6_addr.u.Byte }))),
                    _ => None,
                };
                out.extend(ip.map(|ip| (ip, u.OnLinkPrefixLength)));
                unicast = u.Next;
            }
        }
        adapter = a.Next;
    }
    out
}

/// `ip` lies inside `net`/`len`. A prefix wider than any home network (shorter than /16 for IPv4,
/// /48 for IPv6, such as a VPN's) does not count.
fn in_prefix(ip: std::net::IpAddr, net: std::net::IpAddr, len: u8) -> bool {
    use std::net::IpAddr;
    match (ip, net) {
        (IpAddr::V4(a), IpAddr::V4(n)) if (16..=32).contains(&len) => (u32::from(a) ^ u32::from(n)) >> (32 - len) == 0,
        (IpAddr::V6(a), IpAddr::V6(n)) if (48..=128).contains(&len) => (u128::from(a) ^ u128::from(n)) >> (128 - len) == 0,
        _ => false,
    }
}

/// `remote_unc` with the name lookup and this PC's prefixes passed in; both are asked only for a
/// UNC host.
fn remote_unc_with(p: &str, resolve: &dyn Fn(&str) -> Vec<std::net::IpAddr>, on_link: &dyn Fn() -> Vec<(std::net::IpAddr, u8)>) -> bool {
    use std::net::IpAddr;
    let s = p.replace('/', "\\").to_ascii_lowercase();
    // `\??\` is the NT form, which Windows passes through to the object manager as it is.
    let rest = match [r"\\?\", r"\\.\", r"\??\"].iter().find_map(|d| s.strip_prefix(d)) {
        Some(device) => match device.strip_prefix(r"unc\") {
            Some(r) => r,
            None => {
                // Another device path may still reach a share (`\\?\GLOBALROOT\Device\Mup\host\...`),
                // so only a plain drive path (`\\?\D:\...`) passes.
                let b = device.as_bytes();
                return !(b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\');
            }
        },
        None => match s.strip_prefix(r"\\") {
            Some(r) => r,
            None => return false,
        },
    };
    // A WebDAV share names its host as `host@SSL@443`. Host names do not depend on case.
    let host = rest.split('\\').next().unwrap_or_default().split('@').next().unwrap_or_default();
    // WSL's own hosts are not on the network; `wsl_path` refuses them.
    if host == "wsl$" || host == "wsl.localhost" {
        return false;
    }
    let addrs = if host.is_empty() { vec![] } else { resolve(host) };
    let on_link = if addrs.is_empty() { vec![] } else { on_link() };
    // An IPv4-mapped IPv6 address (`::ffff:a.b.c.d`) is judged as its IPv4 address.
    let local = |ip: &IpAddr| {
        let ip = ip.to_canonical();
        on_link.iter().any(|&(net, len)| in_prefix(ip, net, len))
            || match ip {
                IpAddr::V4(v) => v.is_private() || v.is_link_local() || v.is_loopback(),
                IpAddr::V6(v) => v.is_loopback() || (v.segments()[0] & 0xfe00) == 0xfc00 || (v.segments()[0] & 0xffc0) == 0xfe80,
            }
    };
    addrs.is_empty() || !addrs.iter().all(local)
}

/// A path into a WSL distro (`\\wsl$\...`, `\\wsl.localhost\...`), as written or once resolved
/// (a mapped drive, a link or a junction that leads there).
pub fn wsl_path(p: &str) -> bool {
    let wsl = |s: &str| {
        let l = s.replace('/', "\\").to_lowercase();
        ["\\\\wsl$", "\\\\wsl.localhost"].iter().any(|h| l == *h || l.starts_with(&format!("{h}\\")))
    };
    wsl(p) || wsl(&resolved(Path::new(p)))
}

/// `norm`: the path as Windows resolves it. Tests cannot make a link into a WSL distro without
/// touching WSL: a path under one of `tests::leads_into_wsl`'s folders resolves there.
fn resolved(p: &Path) -> String {
    #[cfg(test)]
    if tests::LEADS_INTO_WSL.with(|l| l.borrow().iter().any(|f| inside(p, f))) {
        return r"\\wsl.localhost\konak\fake".into();
    }
    norm(p)
}

/// Checks a backup location: absolute, not inside a WSL distro, an existing folder, writable, and
/// outside the folders a backup reads from or a purge deletes. Error codes as `validate`.
pub fn check_location(paths: &Paths, location: &str) -> Result<(), String> {
    if !absolute_windows_path(location) {
        return Err("settings_location_relative".into());
    }
    // Before anything opens the path (`wsl_path` resolves it): opening a share signs in to its host.
    if remote_unc(location) {
        return Err("settings_location_not_lan".into());
    }
    // Backups inside the distro they protect would be lost with it, and could sit in a folder an
    // app's container mounts.
    if wsl_path(location) {
        return Err("settings_location_wsl".into());
    }
    let dir = Path::new(location);
    if !dir.is_dir() {
        return Err("settings_location_missing".into());
    }
    if inside(dir, &paths.photos) || inside(dir, &paths.media) {
        return Err("settings_location_in_library".into());
    }
    if inside(dir, &paths.home) {
        return Err("settings_location_in_konak".into());
    }
    // An app's content folder is backed up itself, and its app may write anywhere in it.
    let installed = crate::installer::State::load(paths).apps;
    if installed.iter().any(|a| crate::backup::content_folders(paths, &a.id).values().any(|f| inside(dir, Path::new(f)))) {
        return Err("settings_location_in_app_files".into());
    }
    let probe = dir.join(format!(".konak-write-test-{}", std::process::id()));
    std::fs::write(&probe, b"konak").map_err(|_| "settings_location_not_writable".to_string())?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

/// `check_location` for a location the user chooses now, which also must not hold Konak's content
/// root or an app's content folder (installed, or kept by a removal): every install with a folder
/// there would clash with it (`records::folder_conflict`), a kept-data reinstall included. Only
/// when it is chosen: a backup run keeps writing to a location saved before this rule.
pub fn check_new_location(paths: &Paths, location: &str) -> Result<(), String> {
    check_location(paths, location)?;
    let dir = Path::new(location);
    let holds = |f: &Path| inside(f, dir);
    if holds(&paths.data) || crate::records::apps_with_folders(paths).iter().any(|id| crate::backup::content_folders(paths, id).values().any(|f| holds(Path::new(f)))) {
        return Err("settings_location_holds_app_files".into());
    }
    Ok(())
}

/// Validation of what the panel sends. Each error is a locale key under `errors.`.
pub fn validate(paths: &Paths, s: &Settings) -> Result<(), String> {
    validate_fields(paths, s)?;
    if let Some(loc) = &s.backup.location {
        check_new_location(paths, loc)?;
    }
    Ok(())
}

/// `validate` without the location check.
fn validate_fields(paths: &Paths, s: &Settings) -> Result<(), String> {
    if !["system", "tr", "en"].contains(&s.language.as_str()) {
        return Err("settings_language".into());
    }
    let b = &s.backup;
    if !["off", "daily", "weekly"].contains(&b.schedule.kind.as_str()) {
        return Err("settings_schedule_kind".into());
    }
    if parse_time(&b.schedule.time).is_none() {
        return Err("settings_time".into());
    }
    if b.schedule.weekday > 6 {
        return Err("settings_weekday".into());
    }
    if !(1..=MAX_KEEP).contains(&b.keep) {
        return Err("settings_keep".into());
    }
    // An app the catalog no longer has is still backed up while it is installed and known to a run
    // (`backup::known_app`, the rule of the run's `included`).
    let installed = |id: &str| crate::installer::State::try_load(paths).is_ok_and(|st| st.apps.iter().any(|a| a.id == id)) && crate::backup::known_app(paths, id);
    if b.include.apps.iter().chain(&b.include.content).any(|id| crate::catalog::get(id).is_none() && !installed(id)) {
        return Err("settings_unknown_app".into());
    }
    if b.include.libraries.iter().any(|l| !crate::catalog::LIBRARIES.contains(&l.as_str())) {
        return Err("settings_unknown_library".into());
    }
    Ok(())
}

/// Serializes writes of `settings.json` in this process.
static SAVE_LOCK: Mutex<()> = Mutex::new(());

/// Validates and stores the settings, applies the autostart choice when it changed, and resets the
/// backup schedule's starting point when the schedule changed (so a new schedule starts with its
/// next slot, not with one that passed before it was set). The location is checked only when it
/// changed: a stored folder that is unavailable now (an unplugged USB disk, a sleeping NAS) does
/// not block the other settings; a backup run checks it again. Returns the settings as now stored.
pub fn save(paths: &Paths, new: &Settings) -> Result<Settings, String> {
    update(paths, |s| *s = new.clone())
}

/// `save` of the stored settings with `change` made to them, all under the save lock, so a save
/// in between can never be undone by a stale copy (a change Konak makes itself, such as an
/// install's backup choice).
pub fn update(paths: &Paths, change: impl FnOnce(&mut Settings)) -> Result<Settings, String> {
    let _guard = SAVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let old = load(paths);
    let mut new = old.clone();
    change(&mut new);
    new.backup.location = new.backup.location.map(|l| l.trim().to_string()).filter(|l| !l.is_empty());
    for list in [&mut new.backup.include.apps, &mut new.backup.include.libraries, &mut new.backup.include.content] {
        list.sort();
        list.dedup();
    }
    validate_fields(paths, &new)?;
    if let Some(loc) = new.backup.location.as_deref().filter(|l| old.backup.location.as_deref() != Some(*l)) {
        check_new_location(paths, loc)?;
    }
    if old.autostart != new.autostart {
        apply_autostart(paths, new.autostart)?;
    }
    new.backup.password_set = false;
    write_atomic(&file(paths), serde_json::to_string_pretty(&new).unwrap().as_bytes()).map_err(|e| format!("cannot save settings.json: {e}"))?;
    if old.backup.schedule != new.backup.schedule {
        crate::backup::reset_schedule(paths);
    }
    Ok(load(paths))
}

/// Adds or removes Konak's Run value. Dev runs (`KONAK_SKIP_ELEVATION=1`) never touch it, as
/// `installer::register_autostart`.
fn apply_autostart(paths: &Paths, on: bool) -> Result<(), String> {
    let outcome = if skip_elevation() {
        Ok("skipped (KONAK_SKIP_ELEVATION=1)".to_string())
    } else if on {
        crate::installer::register_autostart().map(|()| "Run value written".to_string())
    } else {
        std::env::current_exe().map_err(|e| e.to_string()).and_then(|exe| crate::uninstall::remove_run_value(&exe))
    };
    autostart_result(paths, on, outcome)
}

/// The settings' answer to a change of "start with Windows", whose outcome (with its details, which
/// the answer's code drops) goes to Konak's log.
fn autostart_result(paths: &Paths, on: bool, outcome: Result<String, String>) -> Result<(), String> {
    let detail = match &outcome {
        Ok(s) => s.clone(),
        Err(e) => format!("failed: {e}"),
    };
    crate::log(paths, &format!("autostart {}: {detail}", if on { "on" } else { "off" }));
    if on {
        return outcome.map(|_| ()).map_err(|_| "autostart_failed".to_string());
    }
    autostart_off_result(outcome)
}

/// Turning autostart off succeeded only when no Run value starts Konak any more: one that points at
/// another Konak exe stays, and says so (`autostart_other_value`).
fn autostart_off_result(removed: Result<String, String>) -> Result<(), String> {
    match removed {
        Ok(s) if s.starts_with(crate::uninstall::KEPT_ELSEWHERE) => Err("autostart_other_value".into()),
        Ok(_) => Ok(()),
        Err(_) => Err("autostart_failed".into()),
    }
}

#[cfg(test)]
thread_local! {
    /// The files `write_atomic` was asked for on this thread and the temp files it wrote.
    pub(crate) static WRITTEN: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(vec![]) };
}

/// Writes a temporary file, flushes it and renames it over `path`.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    #[cfg(test)]
    WRITTEN.with(|w| w.borrow_mut().push(path.to_path_buf()));
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Unique per call, not only per process: two threads writing the same file at once must not
    // share a temp file (the second rename would find it gone: "os error 2").
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp{}-{seq}", std::process::id()));
    #[cfg(test)]
    WRITTEN.with(|w| w.borrow_mut().push(tmp.clone()));
    let result = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Gives the written file `tmp` the name `path` only when no file has it (a hard link: it fails
/// with `AlreadyExists` instead of replacing one). What makes a key with create-new semantics.
pub(crate) fn link_new(tmp: &Path, path: &Path) -> std::io::Result<()> {
    std::fs::hard_link(tmp, path)
}

// ---- Backup password ---------------------------------------------------------------------------

pub const MIN_PASSWORD_CHARS: usize = 12;
pub const MAX_PASSWORD_CHARS: usize = 1024;

pub fn password_file(paths: &Paths) -> PathBuf {
    paths.home.join("backup-password.dpapi")
}

pub fn password_set(paths: &Paths) -> bool {
    password_file(paths).is_file()
}

/// The stored backup password, or `None` when none is set. An error when the file exists and cannot
/// be unprotected (another Windows user, a profile restored without its DPAPI keys).
pub fn password(paths: &Paths) -> Result<Option<SecretString>, String> {
    let blob = match std::fs::read(password_file(paths)) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read the backup password: {e}")),
    };
    let plain = dpapi::unprotect(&blob).map_err(|e| format!("cannot unprotect the backup password: {e}"))?;
    Ok(Some(SecretString::from(plain)))
}

static PASSWORD_LOCK: Mutex<()> = Mutex::new(());

/// Sets or changes the backup password. Once one is set, `current` must match it. Backups made
/// before a change keep needing the password they were made with.
pub fn set_password(paths: &Paths, current: Option<&str>, new: &str) -> Result<(), String> {
    use age::secrecy::ExposeSecret;
    let _guard = PASSWORD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(stored) = password(paths)? {
        let Some(current) = current else { return Err("password_current_required".into()) };
        if !constant_time_eq(stored.expose_secret().as_bytes(), current.as_bytes()) {
            return Err("password_current_wrong".into());
        }
        // The same password again: nothing changes, and the file's write time keeps marking the
        // backups made before the last real change.
        if constant_time_eq(stored.expose_secret().as_bytes(), new.as_bytes()) {
            return Ok(());
        }
    }
    let n = new.chars().count();
    if n < MIN_PASSWORD_CHARS {
        return Err("password_too_short".into());
    }
    if n > MAX_PASSWORD_CHARS {
        return Err("password_too_long".into());
    }
    let blob = dpapi::protect(new.as_bytes()).map_err(|e| format!("cannot protect the backup password: {e}"))?;
    write_atomic(&password_file(paths), &blob).map_err(|e| format!("cannot save the backup password: {e}"))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// DPAPI for the current Windows user (`CryptProtectData` without `LOCAL_MACHINE`), with an entropy
/// value of Konak's own so another program's blob is never accepted as Konak's.
pub mod dpapi {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB};

    const ENTROPY: &[u8] = b"konak-backup-password-v1";
    /// The install key's own entropy, so a key blob never unprotects as the backup password or back.
    pub const KEY_ENTROPY: &[u8] = b"konak-install-key-v1";

    fn blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 }
    }

    /// Copies the output blob, wipes it and frees it.
    fn take(out: CRYPT_INTEGER_BLOB) -> Vec<u8> {
        // SAFETY: DPAPI returned `cbData` bytes at `pbData`, allocated with LocalAlloc; they are
        // copied, overwritten and freed once.
        unsafe {
            let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
            std::ptr::write_bytes(out.pbData, 0, out.cbData as usize);
            LocalFree(out.pbData as _);
            v
        }
    }

    pub fn protect(data: &[u8]) -> Result<Vec<u8>, String> {
        protect_with(data, ENTROPY)
    }

    /// `protect` with another entropy value (`KEY_ENTROPY`).
    pub fn protect_with(data: &[u8], entropy: &[u8]) -> Result<Vec<u8>, String> {
        let (input, entropy) = (blob(data), blob(entropy));
        let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
        // SAFETY: the input blobs point at live slices for the call; `out` receives a LocalAlloc buffer.
        let ok = unsafe { CryptProtectData(&input, std::ptr::null(), &entropy, std::ptr::null(), std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut out) };
        if ok == 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        Ok(take(out))
    }

    pub fn unprotect(data: &[u8]) -> Result<String, String> {
        String::from_utf8(unprotect_bytes(data, ENTROPY)?).map_err(|_| "not text".to_string())
    }

    /// `unprotect` for binary secrets (a key) protected with `entropy`; the caller wipes the bytes when done.
    pub fn unprotect_bytes(data: &[u8], entropy: &[u8]) -> Result<Vec<u8>, String> {
        let (input, entropy) = (blob(data), blob(entropy));
        let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
        // SAFETY: as in `protect`.
        let ok = unsafe { CryptUnprotectData(&input, std::ptr::null_mut(), &entropy, std::ptr::null(), std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut out) };
        if ok == 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        Ok(take(out))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    thread_local! {
        pub(super) static LEADS_INTO_WSL: std::cell::RefCell<Vec<std::path::PathBuf>> = const { std::cell::RefCell::new(vec![]) };
    }

    /// On this thread, `wsl_path` takes `dir` and every path under it for a link (a mapped drive,
    /// a junction) into a WSL distro.
    pub fn leads_into_wsl(dir: &std::path::Path) {
        LEADS_INTO_WSL.with(|l| l.borrow_mut().push(dir.to_path_buf()));
    }

    /// A key file that exists is never replaced, whatever the new one holds.
    #[test]
    fn link_new_never_replaces_a_file() {
        let paths = temp_paths("link-new");
        std::fs::create_dir_all(&paths.home).unwrap();
        let (tmp, file) = (paths.home.join("key.new"), paths.home.join("key"));
        std::fs::write(&file, b"first").unwrap();
        std::fs::write(&tmp, b"second").unwrap();
        let r = super::link_new(&tmp, &file);
        let left = std::fs::read(&file).unwrap();
        std::fs::remove_file(&tmp).unwrap();
        let fresh = super::link_new(&file, &tmp).is_ok() && std::fs::read(&tmp).unwrap() == b"first";
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.map_err(|e| e.kind()), Err(std::io::ErrorKind::AlreadyExists));
        assert_eq!(left, b"first");
        assert!(fresh, "a free name is linked");
    }

    use super::*;

    #[test]
    fn concurrent_atomic_writes_of_one_file_all_succeed() {
        let dir = std::env::temp_dir().join(format!("konak-atomic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("state.json");
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let file = file.clone();
                std::thread::spawn(move || (0..50).map(|j| write_atomic(&file, format!("{i}-{j}").as_bytes())).collect::<Vec<_>>())
            })
            .collect();
        let results: Vec<_> = handles.into_iter().flat_map(|h| h.join().unwrap()).collect();
        let _ = std::fs::remove_dir_all(&dir);
        // Rename onto a file another thread holds open can still fail on Windows; a vanished temp
        // file (os error 2) must not happen any more.
        assert!(results.iter().all(|r| r.as_ref().map_err(|e| e.kind()) != Err(std::io::ErrorKind::NotFound)), "{results:?}");
    }

    /// Two changes to different fields at once: the one that started later waits for the other's
    /// save, then changes what that saved, so neither is lost.
    #[test]
    fn update_never_loses_a_field_saved_meanwhile() {
        let paths = temp_paths("update-interleave");
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let install = {
            let paths = paths.clone();
            std::thread::spawn(move || {
                update(&paths, |s| {
                    ready_tx.send(()).unwrap();
                    // The other change starts while this one has loaded and not saved yet.
                    started_rx.recv().unwrap();
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    s.backup.include.content.push("nextcloud".into());
                })
            })
        };
        ready_rx.recv().unwrap();
        started_tx.send(()).unwrap();
        let other = update(&paths, |s| s.backup.keep = 20);
        let first = install.join().unwrap();
        let s = load(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(first.is_ok() && other.is_ok(), "{first:?} {other:?}");
        assert_eq!((s.backup.keep, s.backup.include.content), (20, vec!["nextcloud".to_string()]));
    }

    pub fn temp_paths(tag: &str) -> Paths {
        let home = std::env::temp_dir().join(format!("konak-settings-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        Paths { home: home.clone(), distro: "konak-nonexistent".into(), bin: home.join("bin"), media: home.join("Media"), photos: home.join("Photos"), data: home.join("Data") }
    }

    /// An 8.3 short name compares as the long one, also with a missing folder below it. A drive
    /// without short names has nothing to check.
    #[test]
    fn a_short_name_is_the_long_one() {
        let short = Path::new(r"C:\PROGRA~1");
        if short.exists() {
            assert_eq!(norm(short), r"c:\program files");
            assert!(inside(&short.join("not-yet"), Path::new(r"C:\Program Files")));
        }
    }

    /// A folder not made yet behind a junction is inside the junction's target, so the overlap check
    /// and the purge guard see a content folder that would land in the Konak home.
    #[test]
    fn a_missing_folder_behind_a_junction_is_inside_its_target() {
        let base = std::env::temp_dir().join(format!("konak-norm-junction-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (target, j) = (base.join("home"), base.join("j"));
        std::fs::create_dir_all(&target).unwrap();
        let made = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&j).arg(&target).output().unwrap();
        let through = inside(&j.join("not-yet").join("deeper"), &target);
        let same = norm(&j.join("x")) == norm(&target.join("X"));
        let _ = std::fs::remove_dir_all(&base);
        assert!(made.status.success(), "{made:?}");
        assert!(through, "a missing folder behind the junction is inside its target");
        assert!(same, "the same place compares equal");
    }

    #[test]
    fn defaults_match_the_plan() {
        let paths = temp_paths("defaults");
        let s = load(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(s.language, "system");
        assert!(s.autostart);
        let b = &s.backup;
        assert_eq!((b.location.as_deref(), b.keep, b.password_set), (None, 7, false));
        assert_eq!(b.schedule, Schedule { kind: "daily".into(), time: "03:00".into(), weekday: 0 });
        assert_eq!(b.include, Include { apps: vec![], libraries: vec![], content: vec![] });
        // Fields missing from an older file take their defaults.
        let partial: Settings = serde_json::from_str(r#"{"language":"tr","backup":{"keep":3}}"#).unwrap();
        assert_eq!((partial.language.as_str(), partial.autostart, partial.backup.keep), ("tr", true, 3));
        assert_eq!(partial.backup.schedule.time, "03:00");
        // password_set from the panel is ignored.
        let sent: Settings = serde_json::from_str(r#"{"backup":{"password_set":true}}"#).unwrap();
        assert!(!sent.backup.password_set);
    }

    /// No user files (libraries, an app's content) are in backups until the user ticks them.
    #[test]
    fn content_and_libraries_unticked_by_default() {
        let paths = temp_paths("unticked");
        let fresh = load(&paths);
        let partial: Settings = serde_json::from_str(r#"{"backup":{"include":{"apps":["jellyfin"]}}}"#).unwrap();
        let _ = std::fs::remove_dir_all(&paths.home);
        for s in [Settings::default(), fresh, partial] {
            assert!(s.backup.include.libraries.is_empty() && s.backup.include.content.is_empty(), "{:?}", s.backup.include);
        }
    }

    /// A settings file of an earlier build with Photos or Media ticked keeps that choice, as libraries.
    #[test]
    fn photos_and_media_choices_of_an_older_file_become_libraries() {
        let old: Settings = serde_json::from_str(r#"{"backup":{"include":{"apps":[],"photos":true,"media":false}}}"#).unwrap();
        assert_eq!(old.backup.include, Include { apps: vec![], libraries: vec!["photos".into()], content: vec![] });
        let both: Include = serde_json::from_str(r#"{"photos":true,"media":true,"libraries":["photos"]}"#).unwrap();
        assert_eq!(both.libraries, ["media", "photos"]);
        let written = serde_json::to_value(&old.backup.include).unwrap();
        assert_eq!(written, serde_json::json!({"apps": [], "libraries": ["photos"], "content": []}), "the old fields are not written again");
    }

    /// The choice keeps every app a backup run includes (`backup::known_app`): also an installed app
    /// the catalog lacks whose record has no port, or whose record cannot be read; never one with a
    /// record of the layout before storage roles (a run leaves it out).
    #[test]
    fn the_backup_choice_knows_the_apps_a_run_includes() {
        let paths = temp_paths("validate-known");
        let st = crate::installer::State { apps: ["no-port", "unreadable", "legacy"].iter().map(|id| serde_json::from_value(serde_json::json!({"id": id, "name": id, "installed_unix": 1})).unwrap()).collect(), ..crate::installer::State::default() };
        st.save(&paths);
        let mut rec = crate::records::from_catalog(&crate::catalog::all()[0]);
        rec.definition.definition_mut().id = "no-port".into();
        crate::records::save(&paths, &rec).unwrap();
        std::fs::write(paths.records_dir().join("unreadable.json"), b"{not json").unwrap();
        std::fs::write(paths.records_dir().join("legacy.json"), br#"{"format":1,"definition":{"id":"legacy"}}"#).unwrap();
        let choice = |id: &str| {
            let mut s = Settings::default();
            s.backup.include.apps = vec![id.into()];
            validate(&paths, &s).err()
        };
        let (no_port, unreadable, legacy) = (choice("no-port"), choice("unreadable"), choice("legacy"));
        let run = crate::backup::known_app(&paths, "legacy");
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!((no_port, unreadable), (None, Some("settings_unknown_app".to_string())), "an unreadable off-catalog record is not known to a run either");
        assert_eq!((legacy.as_deref(), run), (Some("settings_unknown_app"), false));
    }

    #[test]
    fn an_installed_app_the_catalog_lacks_can_be_in_the_backup_choice() {
        let paths = temp_paths("validate-installed");
        let mut rec = crate::records::from_catalog(&crate::catalog::all()[0].with_port(17150));
        rec.definition.definition_mut().id = "gone-app".into();
        crate::records::save(&paths, &rec).unwrap();
        let mut s = Settings::default();
        s.backup.include.apps = vec!["gone-app".into()];
        let not_installed = validate(&paths, &s).err();
        let st = crate::installer::State { apps: vec![serde_json::from_value(serde_json::json!({"id": "gone-app", "name": "gone", "installed_unix": 1})).unwrap()], ..crate::installer::State::default() };
        st.save(&paths);
        let installed = validate(&paths, &s).err();
        s.backup.include.apps = vec!["gone-app".into(), "nosuch".into()];
        let unknown = validate(&paths, &s).err();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(not_installed.as_deref(), Some("settings_unknown_app"));
        assert_eq!(installed, None);
        assert_eq!(unknown.as_deref(), Some("settings_unknown_app"));
    }

    #[test]
    fn validation_codes() {
        let paths = temp_paths("validate");
        let out = std::env::temp_dir().join(format!("konak-settings-out-{}", std::process::id()));
        std::fs::create_dir_all(&out).unwrap();
        std::fs::create_dir_all(paths.photos.join("sub")).unwrap();
        std::fs::create_dir_all(paths.media.join("sub")).unwrap();
        let ok = Settings::default();
        let with = |f: &dyn Fn(&mut Settings)| {
            let mut s = ok.clone();
            f(&mut s);
            validate(&paths, &s).err()
        };
        let results = [
            (with(&|_| {}), None),
            (with(&|s| s.language = "de".into()), Some("settings_language")),
            (with(&|s| s.backup.schedule.kind = "hourly".into()), Some("settings_schedule_kind")),
            (with(&|s| s.backup.schedule.time = "24:00".into()), Some("settings_time")),
            (with(&|s| s.backup.schedule.time = "3:00".into()), Some("settings_time")),
            (with(&|s| s.backup.schedule.time = "03:60".into()), Some("settings_time")),
            (with(&|s| s.backup.schedule.weekday = 7), Some("settings_weekday")),
            (with(&|s| s.backup.keep = 0), Some("settings_keep")),
            (with(&|s| s.backup.keep = 101), Some("settings_keep")),
            (with(&|s| s.backup.keep = 100), None),
            (with(&|s| s.backup.include.apps = vec!["jellyfin".into(), "nosuch".into()]), Some("settings_unknown_app")),
            (with(&|s| s.backup.include.content = vec!["nosuch".into()]), Some("settings_unknown_app")),
            (with(&|s| s.backup.include.libraries = vec!["photos".into(), "music".into()]), Some("settings_unknown_library")),
            (with(&|s| s.backup.include.libraries = vec!["photos".into(), "media".into()]), None),
            (with(&|s| s.backup.location = Some("backups".into())), Some("settings_location_relative")),
            (with(&|s| s.backup.location = Some(r"\\?\C:\x".into())), Some("settings_location_relative")),
            (with(&|s| s.backup.location = Some(r"\\wsl.localhost\konak\var\lib\konak\apps\jellyfin\config".into())), Some("settings_location_wsl")),
            (with(&|s| s.backup.location = Some(r"\\WSL$\konak\tmp".into())), Some("settings_location_wsl")),
            (with(&|s| s.backup.location = Some(r"\\203.0.113.9\backups".into())), Some("settings_location_not_lan")),
            (with(&|s| s.backup.location = Some("//wsl.localhost/konak/tmp".into())), Some("settings_location_wsl")),
            (with(&|s| s.backup.location = Some(out.join("missing").to_string_lossy().into())), Some("settings_location_missing")),
            (with(&|s| s.backup.location = Some(paths.home.to_string_lossy().into())), Some("settings_location_in_konak")),
            (with(&|s| s.backup.location = Some(paths.photos.join("sub").to_string_lossy().into())), Some("settings_location_in_library")),
            // Item 45.13 (S1c): the Media folder too, not only Photos.
            (with(&|s| s.backup.location = Some(paths.media.join("sub").to_string_lossy().into())), Some("settings_location_in_library")),
            (with(&|s| s.backup.location = Some(out.to_string_lossy().into())), None),
        ];
        let leftovers = std::fs::read_dir(&out).unwrap().count();
        let _ = std::fs::remove_dir_all(&paths.home);
        let _ = std::fs::remove_dir_all(&out);
        for (i, (got, want)) in results.iter().enumerate() {
            assert_eq!(got.as_deref(), *want, "case {i}");
        }
        assert_eq!(leftovers, 0, "the write probe is removed");
        assert!(absolute_windows_path(r"\\nas\share\konak") && !absolute_windows_path(r"\\nas"));
        // Item 44.12: a share written with forward slashes is a share, and the LAN rule applies to it.
        assert!(absolute_windows_path("//nas/share/konak") && !absolute_windows_path("//nas"));
        assert_eq!(check_location(&paths, "//8.8.8.8/share/konak").unwrap_err(), "settings_location_not_lan");
        assert!(wsl_path(r"\\wsl$\konak\x") && wsl_path("//wsl.localhost/konak/x") && wsl_path(r"\\wsl.localhost"));
        // Local paths only here: resolving a UNC path would ask that host.
        assert!(!wsl_path(r"C:\wsl.localhost\x") && !wsl_path(r"D:\wsl$\x"));
        assert_eq!(parse_time("23:59"), Some((23, 59)));
    }

    /// A share is used only on a host of the local network: Windows signs in to the host of a UNC
    /// path with the user's account as soon as the path is opened, so a host on the internet (or
    /// a name that resolves nowhere) is refused from the text alone, before anything opens it.
    #[test]
    fn a_share_off_the_local_network_is_refused() {
        let resolve = |host: &str| -> Vec<std::net::IpAddr> {
            match host {
                "nas" | "nas.local" => vec!["192.168.1.20".parse().unwrap(), "fe80::1".parse().unwrap()],
                "box" => vec!["10.0.0.7".parse().unwrap(), "172.16.4.2".parse().unwrap(), "169.254.3.3".parse().unwrap(), "fd00::5".parse().unwrap()],
                "evil.example" => vec!["203.0.113.9".parse().unwrap()],
                "mixed" => vec!["192.168.1.20".parse().unwrap(), "8.8.8.8".parse().unwrap()],
                "cgnat" => vec!["100.64.0.1".parse().unwrap()],
                "localhost" => vec!["127.0.0.1".parse().unwrap(), "::1".parse().unwrap()],
                h => h.parse().map(|ip| vec![ip]).unwrap_or_default(),
            }
        };
        let remote = |p: &str| remote_unc_with(p, &resolve, &Vec::new);
        for p in [r"\\nas\backups", r"\\NAS.local\b\konak", "//nas/b", r"\\?\UNC\nas\b", r"\\?\unc\nas\b", r"\\.\UNC\nas\b", r"\\box\b", r"\\192.168.1.20\b", r"\\localhost\c$\x", r"\\nas@SSL@443\DavWWWRoot\b"] {
            assert!(!remote(p), "{p} is on the local network");
        }
        for p in [r"\\evil.example\b", r"\\203.0.113.9\b", r"\\mixed\b", r"\\unknown-host\b", r"\\cgnat\b", r"\\?\UNC\evil.example\b", r"\\evil.example@SSL@443\DavWWWRoot\b", "//evil.example/b", r"\\.\UNC\evil.example\b", r"\\?\unc\evil.example\b", r"\\.\unc\evil.example\b"] {
            assert!(remote(p), "{p} is off the local network");
        }
        // Any other device path could reach a share another way (`\\?\GLOBALROOT\Device\Mup\host\...`):
        // refused unless it is a plain drive path.
        for p in [r"\\?\GLOBALROOT\Device\Mup\evil.example\b", r"\\.\GLOBALROOT\Device\Mup\nas\b", r"\\?\Volume{0}\x", r"\\.\pipe\x"] {
            assert!(remote(p), "{p} is refused");
        }
        // WSL's own hosts are not network hosts (`wsl_path` refuses them).
        assert!(!remote(r"\\wsl$\konak\x") && !remote("//wsl.localhost/konak/x") && !remote(r"\\WSL.LOCALHOST\k"));
        // Not a UNC path: nothing to ask.
        for p in [r"D:\Backups", r"C:\x", r"\\?\D:\x", r"\\.\d:\x", "//?/D:/x"] {
            assert!(!remote(p), "{p}");
        }
    }

    /// An NT path (`\??\...`) reaches the same objects as a device path: `\??\UNC\host` is a share,
    /// and any other form is refused unless it is a plain drive path.
    #[test]
    fn an_nt_prefix_path_is_checked_like_a_device_path() {
        let resolve = |host: &str| -> Vec<std::net::IpAddr> {
            match host {
                "nas" => vec!["192.168.1.20".parse().unwrap()],
                "evil.example" => vec!["203.0.113.9".parse().unwrap()],
                _ => vec![],
            }
        };
        let remote = |p: &str| remote_unc_with(p, &resolve, &Vec::new);
        for p in [r"\??\UNC\evil.example\b\x.konakbackup", r"\??\unc\evil.example\b", "/??/UNC/evil.example/b", r"\??\GLOBALROOT\Device\Mup\evil.example\b", r"\??\Volume{0}\x", r"\??\pipe\x"] {
            assert!(remote(p), "{p} is refused");
        }
        for p in [r"\??\UNC\nas\b", r"\??\D:\Backups\x.konakbackup", r"\??\c:\x"] {
            assert!(!remote(p), "{p} is allowed");
        }
    }

    /// A host inside an on-link prefix of one of this PC's adapters is on the local network, a public
    /// IPv6 address of a home NAS (SLAAC) or this PC's own name with its public and Tailscale
    /// addresses included. Any other public address stays remote, an IPv4-mapped one too, and a
    /// prefix wider than any home network does not count.
    #[test]
    fn an_address_on_this_pcs_own_links_is_local() {
        let on_link: Vec<(std::net::IpAddr, u8)> = [("192.168.178.5", 24), ("2a02:8106:1:2::5", 64), ("100.101.102.103", 32), ("2001:db8:aa::5", 16)]
            .iter()
            .map(|(ip, len)| (ip.parse().unwrap(), *len))
            .collect();
        let resolve = |host: &str| -> Vec<std::net::IpAddr> {
            match host {
                "nas.fritz.box" => vec!["192.168.178.20".parse().unwrap(), "2a02:8106:1:2::20".parse().unwrap()],
                "desktop-x" => vec!["192.168.178.5".parse().unwrap(), "2a02:8106:1:2::5".parse().unwrap(), "100.101.102.103".parse().unwrap()],
                "elsewhere" => vec!["192.168.178.20".parse().unwrap(), "2a02:8106:1:3::20".parse().unwrap()],
                "mapped" => vec!["::ffff:8.8.8.8".parse().unwrap()],
                "mapped-lan" => vec!["::ffff:192.168.1.9".parse().unwrap()],
                "doc" => vec!["2001:db8::1".parse().unwrap()],
                "tailnet-nas" => vec!["100.64.0.1".parse().unwrap()],
                "public" => vec!["2606:4700::1111".parse().unwrap()],
                _ => vec![],
            }
        };
        let remote = |p: &str| remote_unc_with(p, &resolve, &|| on_link.clone());
        for p in [r"\\nas.fritz.box\backup", r"\\desktop-x\Backups", r"\\mapped-lan\b"] {
            assert!(!remote(p), "{p} is on the local network");
        }
        for p in [r"\\elsewhere\b", r"\\mapped\b", r"\\doc\b", r"\\tailnet-nas\b", r"\\public\b"] {
            assert!(remote(p), "{p} is off the local network");
        }
        // Without the PC's prefixes, a public IPv6 address is remote.
        assert!(remote_unc_with(r"\\nas.fritz.box\b", &resolve, &Vec::new));
    }

    /// This PC's own prefixes, as Windows reports them, are well formed.
    #[test]
    fn this_pcs_on_link_prefixes_are_read() {
        for (ip, len) in on_link_prefixes() {
            assert!(len <= if ip.is_ipv4() { 32 } else { 128 }, "{ip}/{len}");
        }
    }

    /// A backup folder inside an installed app's content folder is refused.
    #[test]
    fn a_location_inside_an_apps_content_folder_is_refused() {
        let paths = temp_paths("location-content");
        let files = std::env::temp_dir().join(format!("konak-settings-files-{}", std::process::id()));
        std::fs::create_dir_all(files.join("backups")).unwrap();
        let mut rec = crate::records::from_catalog(crate::catalog::get("nextcloud").unwrap());
        rec.definition.definition_mut().storage.insert("FILES".into(), crate::catalog::Storage::Content { owner: 33, mode: "0770".into() });
        rec.storage_paths.insert("FILES".into(), files.to_string_lossy().into_owned());
        crate::records::save(&paths, &rec).unwrap();
        let before_install = check_location(&paths, &files.join("backups").to_string_lossy()).err();
        let st = crate::installer::State { apps: vec![serde_json::from_value(serde_json::json!({"id": "nextcloud", "name": "cloud", "installed_unix": 1})).unwrap()], ..crate::installer::State::default() };
        st.save(&paths);
        let installed = check_location(&paths, &files.join("backups").to_string_lossy()).err();
        let _ = std::fs::remove_dir_all(&paths.home);
        let _ = std::fs::remove_dir_all(&files);
        assert_eq!(before_install, None, "only installed apps' folders count");
        assert_eq!(installed.as_deref(), Some("settings_location_in_app_files"));
    }

    /// A backup folder that holds Konak's content root, or an app's content folder (installed, or
    /// kept by a removal), is refused: every install with a folder there would clash with it, a
    /// kept-data reinstall included.
    #[test]
    fn a_location_that_holds_app_files_is_refused() {
        let mut paths = temp_paths("location-holds");
        let outside = std::env::temp_dir().join(format!("konak-settings-holds-{}", std::process::id()));
        paths.data = outside.join("Konak").join("Data");
        std::fs::create_dir_all(&paths.data).unwrap();
        let files = outside.join("Files").join("cloud");
        std::fs::create_dir_all(&files).unwrap();
        let mut rec = crate::records::from_catalog(crate::catalog::get("nextcloud").unwrap());
        rec.storage_paths.insert("NC_FILES".into(), files.to_string_lossy().into_owned());
        crate::records::save(&paths, &rec).unwrap();
        let code = |p: &std::path::Path| check_new_location(&paths, &p.to_string_lossy()).err();
        let (root, files_parent) = (code(&outside.join("Konak")), code(&outside.join("Files")));
        // A backup run's check: a location saved before keeps working.
        let saved_before = check_location(&paths, &outside.join("Konak").to_string_lossy()).err();
        std::fs::create_dir_all(outside.join("Backups")).unwrap();
        let fine = code(&outside.join("Backups"));
        let _ = std::fs::remove_dir_all(&paths.home);
        let _ = std::fs::remove_dir_all(&outside);
        assert_eq!(root.as_deref(), Some("settings_location_holds_app_files"), "above the content root");
        assert_eq!(files_parent.as_deref(), Some("settings_location_holds_app_files"), "above a kept app's folder");
        assert_eq!(fine, None);
        assert_eq!(saved_before, None);
    }

    #[test]
    fn save_round_trips_and_never_stores_password_set() {
        let paths = temp_paths("save");
        let mut s = Settings { language: "en".into(), autostart: true, ..Settings::default() };
        s.backup.include.apps = vec!["nextcloud".into(), "jellyfin".into(), "nextcloud".into()];
        s.backup.include.libraries = vec!["photos".into(), "media".into(), "photos".into()];
        s.backup.include.content = vec!["nextcloud".into(), "nextcloud".into()];
        s.backup.password_set = true;
        let saved = save(&paths, &s).unwrap();
        let text = std::fs::read_to_string(file(&paths)).unwrap();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(saved.backup.include.apps, ["jellyfin", "nextcloud"]);
        assert_eq!((saved.backup.include.libraries.as_slice(), saved.backup.include.content.as_slice()), (&["media".to_string(), "photos".to_string()][..], &["nextcloud".to_string()][..]));
        assert!(!saved.backup.password_set, "no password stored");
        assert_eq!(saved.language, "en");
        assert!(text.contains("\"password_set\": false"));
        assert!(save(&paths, &Settings { language: "xx".into(), ..Settings::default() }).is_err());
    }

    #[test]
    fn an_unavailable_backup_folder_does_not_block_other_settings() {
        let paths = temp_paths("save-offline");
        let out = std::env::temp_dir().join(format!("konak-settings-offline-{}", std::process::id()));
        std::fs::create_dir_all(&out).unwrap();
        let mut s = Settings::default();
        s.backup.location = Some(out.to_string_lossy().to_string());
        let first = save(&paths, &s);
        // The USB disk is unplugged.
        std::fs::remove_dir_all(&out).unwrap();
        s.language = "tr".into();
        s.backup.keep = 3;
        let other_change = save(&paths, &s);
        // A new folder is still checked.
        s.backup.location = Some(out.join("elsewhere").to_string_lossy().to_string());
        let new_folder = save(&paths, &s);
        let stored = load(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(first.is_ok());
        assert!(other_change.is_ok(), "{other_change:?}");
        assert_eq!(new_folder.unwrap_err(), "settings_location_missing");
        assert_eq!((stored.language.as_str(), stored.backup.keep), ("tr", 3));
    }

    #[test]
    fn a_damaged_settings_file_is_logged_once() {
        let paths = temp_paths("damaged");
        std::fs::write(file(&paths), b"{ not json").unwrap();
        let loaded: Vec<Settings> = (0..5).map(|_| load(&paths)).collect();
        let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(loaded.iter().all(|s| s.language == "system"), "the defaults");
        assert_eq!(log.matches("settings.json unreadable").count(), 1, "{log}");
    }

    /// Item 42.12: each change of "start with Windows" is logged with its outcome and details.
    #[test]
    fn autostart_changes_are_logged() {
        let paths = temp_paths("autostart-log");
        let on = autostart_result(&paths, true, Ok("Run value written".into()));
        let on_failed = autostart_result(&paths, true, Err("reg add failed: access denied".into()));
        let off = autostart_result(&paths, false, Ok("removed".into()));
        let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!((on, on_failed.unwrap_err().as_str(), off), (Ok(()), "autostart_failed", Ok(())));
        assert!(log.contains("autostart on: Run value written"), "{log}");
        assert!(log.contains("autostart on: failed: reg add failed: access denied"), "{log}");
        assert!(log.contains("autostart off: removed"), "{log}");
    }

    #[test]
    fn autostart_off_reports_a_value_that_stays() {
        assert_eq!(autostart_off_result(Ok("removed".into())), Ok(()));
        assert_eq!(autostart_off_result(Ok("no Run value".into())), Ok(()));
        let other = format!("{}: Konak REG_SZ \"D:\\Other\\konak.exe\" --autostart", crate::uninstall::KEPT_ELSEWHERE);
        assert_eq!(autostart_off_result(Ok(other)).unwrap_err(), "autostart_other_value");
        assert_eq!(autostart_off_result(Err("access denied".into())).unwrap_err(), "autostart_failed");
    }

    /// Item 45.13 (S5): the password's blob carries Konak's own entropy: a blob of the same user's
    /// data without it (another program's) is not taken for the password, and the install key's
    /// entropy does not open the password's blob.
    #[test]
    fn dpapi_needs_konaks_entropy() {
        let foreign = dpapi::protect_with(b"another program's secret", b"").unwrap();
        assert!(dpapi::unprotect(&foreign).is_err());
        let ours = dpapi::protect(b"a long enough secret").unwrap();
        assert!(dpapi::unprotect_bytes(&ours, dpapi::KEY_ENTROPY).is_err());
        assert!(dpapi::unprotect_bytes(&ours, b"").is_err());
    }

    /// Item 45.13 (S4): the length limits are counted in characters, and both ends are inclusive.
    #[test]
    fn the_password_length_limits_are_inclusive_characters() {
        let set = |tag: &str, pw: &str| {
            let paths = temp_paths(tag);
            let r = set_password(&paths, None, pw);
            let _ = std::fs::remove_dir_all(&paths.home);
            r
        };
        assert_eq!(set("pw-11", &"a".repeat(MIN_PASSWORD_CHARS - 1)).unwrap_err(), "password_too_short");
        assert_eq!(set("pw-12", &"a".repeat(MIN_PASSWORD_CHARS)), Ok(()));
        // 12 Turkish letters are 24 bytes: still 12 characters.
        assert_eq!(set("pw-12-tr", &"ş".repeat(MIN_PASSWORD_CHARS)), Ok(()));
        assert_eq!(set("pw-11-tr", &"ş".repeat(MIN_PASSWORD_CHARS - 1)).unwrap_err(), "password_too_short");
        assert_eq!(set("pw-max", &"a".repeat(MAX_PASSWORD_CHARS)), Ok(()));
        assert_eq!(set("pw-max-1", &"a".repeat(MAX_PASSWORD_CHARS + 1)).unwrap_err(), "password_too_long");
    }

    /// Item 45.13 (S6): a change of the schedule makes it count from now (a slot passed under the
    /// old schedule does not start a backup at once); any other change leaves its starting point.
    #[test]
    fn a_schedule_change_resets_the_schedules_starting_point() {
        let paths = temp_paths("schedule-reset");
        let baseline = |p: &Paths| std::fs::read_to_string(p.home.join("backup-schedule.json")).ok().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok()).and_then(|v| v["baseline_unix"].as_u64());
        std::fs::write(paths.home.join("backup-schedule.json"), r#"{"baseline_unix":1000}"#).unwrap();
        update(&paths, |s| s.backup.keep = 3).unwrap();
        let other_change = baseline(&paths);
        update(&paths, |s| s.backup.schedule.time = "04:30".into()).unwrap();
        let schedule_change = baseline(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(other_change, Some(1000));
        assert!(schedule_change.is_some_and(|b| b + 60 > crate::installer::now()), "{schedule_change:?}");
    }

    #[test]
    fn dpapi_round_trip() {
        let blob = dpapi::protect("correct horse battery".as_bytes()).unwrap();
        assert!(!blob.windows(7).any(|w| w == b"correct"), "the blob is not plain text");
        assert_eq!(dpapi::unprotect(&blob).unwrap(), "correct horse battery");
        let mut bad = blob.clone();
        let mid = bad.len() / 2;
        bad[mid] ^= 1;
        assert!(dpapi::unprotect(&bad).is_err());
    }

    /// A settings file an older Konak wrote: the daily check is on, the automatic install off.
    #[test]
    fn konak_update_settings_default_for_older_files() {
        let s: Settings = serde_json::from_str(r#"{"language":"tr","autostart":false}"#).unwrap();
        assert!(s.konak_update_check);
        assert!(!s.konak_auto_update);
    }

    #[test]
    fn the_password_needs_the_current_one_to_change() {
        use age::secrecy::ExposeSecret;
        let paths = temp_paths("password");
        let first = set_password(&paths, None, "short");
        let set = set_password(&paths, None, "a long enough secret");
        let is_set = password_set(&paths);
        let no_current = set_password(&paths, None, "another long secret");
        let wrong = set_password(&paths, Some("not it at all"), "another long secret");
        let changed = set_password(&paths, Some("a long enough secret"), "another long secret");
        let stored = password(&paths).unwrap().unwrap().expose_secret().to_string();
        let on_disk = std::fs::read(password_file(&paths)).unwrap();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(first.unwrap_err(), "password_too_short");
        assert!(set.is_ok() && is_set);
        assert_eq!(no_current.unwrap_err(), "password_current_required");
        assert_eq!(wrong.unwrap_err(), "password_current_wrong");
        assert!(changed.is_ok());
        assert_eq!(stored, "another long secret");
        assert!(!on_disk.windows(7).any(|w| w == b"another"));
        assert_eq!(set_password(&temp_paths("pw-long"), None, &"x".repeat(1025)).unwrap_err(), "password_too_long");
        let _ = std::fs::remove_dir_all(temp_paths("pw-long").home);
    }

    /// "Changing" the password to the same one leaves the file as it is: its write time marks the
    /// backups made before a real change (`backup::password_stamp`).
    #[test]
    fn the_same_password_again_does_not_rewrite_the_file() {
        let paths = temp_paths("password-same");
        set_password(&paths, None, "a long enough secret").unwrap();
        let before = std::fs::read(password_file(&paths)).unwrap();
        let again = set_password(&paths, Some("a long enough secret"), "a long enough secret");
        let after = std::fs::read(password_file(&paths)).unwrap();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(again.is_ok());
        assert_eq!(before, after, "DPAPI output differs on every call, so a rewrite shows");
    }
}
