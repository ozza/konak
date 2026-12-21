//! Installed apps and their operations, shared by the UI commands and the MCP server. Functions take
//! plain `&Paths` and never need Tauri. The supervisor follows changes on its own (it re-reads
//! `state.json` every tick); callers that run one can call `Supervisor::tick` to apply them at once.
//!
//! Errors that the UI can explain are short codes (`invalid_name`, `name_in_use`, ...; see the
//! `errors.*` locale keys). Other errors are technical text, already passed through the redactor.

use crate::catalog::{self, Access, AppDefinition, Manifest, Moment, Storage};
use crate::installer::{now, InstalledApp, State};
use crate::paths::Paths;
use crate::records::{self, windows_folder_ok, Loaded, Serve};
use crate::redact::Redactor;
use crate::services::{active_ports, lan_ip, render_ports, WebPorts, HOME_NAME};
use crate::shell::{self, tail};
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

pub(crate) const INSTALL_SH: &str = concat!(include_str!("../scripts/app-lock.sh"), include_str!("../scripts/app-install.sh"));
pub(crate) const REMOVE_SH: &str = include_str!("../scripts/app-remove.sh");
pub const MAX_LOG_LINES: u32 = 1000;

/// Serializes read-modify-write of `state.json` between app operations in this process.
static STATE_LOCK: Mutex<()> = Mutex::new(());

/// A `state.json` that cannot be read is never overwritten: the change fails with `state_unreadable`.
pub(crate) fn update_state(paths: &Paths, f: impl FnOnce(&mut State)) -> Result<(), String> {
    let _guard = STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut s = State::try_load(paths)?;
    f(&mut s);
    s.try_save(paths).map_err(|e| format!("cannot save state.json: {e}"))
}

#[derive(Serialize, Clone, Debug)]
pub struct Container {
    pub name: String,
    /// Podman state: running, exited, created, paused, ...
    pub state: String,
    /// healthy, unhealthy or starting, when the image defines a health check.
    pub health: Option<String>,
}

/// One Windows folder an installed app uses, described by its entry in the installed definition.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct AppFolder {
    /// The storage variable of the entry (a folder two entries share appears once, under the first).
    pub var: String,
    /// `content` or `library`.
    pub role: &'static str,
    /// The Konak library (`photos`, `media`) for a library entry.
    pub library: Option<String>,
    pub access: Option<catalog::Access>,
    pub path: String,
}

#[derive(Serialize, Clone, Debug)]
pub struct AppInfo {
    pub id: String,
    pub name: String,
    /// The `.local` URL on the web ports Caddy serves on (with the port on a fallback pair); served
    /// on the LAN only once the app is claimed. `None` (with `local_url` and `port`) for an app whose
    /// port Konak does not know (its record is missing or unreadable): it is not routed, but listed so
    /// it can be removed.
    pub url: Option<String>,
    /// `http://127.0.0.1:<port>`, reachable from this PC only. Used to finish an unclaimed app's
    /// first-run setup (a browser secure context, so Vaultwarden's web vault works there too).
    pub local_url: Option<String>,
    pub https: bool,
    /// The app can be served by the LAN IP (its definition's `lan_access`). With `https` false it
    /// gets `lan_url` while its site is live; without it the panel says it works only by its name.
    pub lan_access: bool,
    /// `http://<LAN IP>:<IP port>` (the app port + 100, `lan_url`) while Caddy serves the app by the
    /// LAN IP (`live_lan_url`), for a device that cannot resolve `.local` names. The panel and MCP
    /// show only this value.
    pub lan_url: Option<String>,
    pub port: Option<u16>,
    pub installed_unix: u64,
    pub claimed: bool,
    /// Stopped by the user; it stays stopped across distro restarts and reboots until started.
    pub stopped: bool,
    /// running | starting | unhealthy | stopped | missing (no containers) | unknown (distro unreadable)
    pub status: &'static str,
    pub containers: Vec<Container>,
    /// The Windows folders the app uses (`windows_folders`), which no removal deletes.
    pub folders: Vec<AppFolder>,
    /// Why konak-boot did not start the app at the distro's last boot (`storage_folder_missing:
    /// <folder>`), while none of its containers runs; cleared once its mounts start.
    pub blocked: Option<String>,
    /// Its `after_state_rewind` (the app's own check after its state was put back) has not passed
    /// yet: it failed, or the app was stopped. It runs again when the app is started (`start`).
    pub rewind_pending: bool,
    /// The user of the app's first account (`first_login` in its install record) while the app is
    /// not claimed; the panel fetches the password only on request (`first_login_password`).
    pub first_login_user: Option<String>,
}

/// The fields of `podman ps -a --format json` that Konak reads.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct PsEntry {
    #[serde(default)]
    names: Vec<String>,
    #[serde(default)]
    state: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    labels: Option<HashMap<String, String>>,
}

/// Containers grouped by compose project (= app id), from `podman ps -a --format json` output.
pub fn parse_ps(json: &str) -> Result<HashMap<String, Vec<Container>>, String> {
    let entries: Vec<PsEntry> = serde_json::from_str(json.trim()).map_err(|e| format!("podman ps output unreadable: {e}"))?;
    Ok(group_ps(entries))
}

fn group_ps(entries: Vec<PsEntry>) -> HashMap<String, Vec<Container>> {
    let mut by_project: HashMap<String, Vec<Container>> = HashMap::new();
    for e in entries {
        let Some(project) = e.labels.as_ref().and_then(|l| l.get("com.docker.compose.project")) else { continue };
        let health = ["unhealthy", "healthy", "starting"].into_iter().find(|h| e.status.contains(&format!("({h})"))).map(String::from);
        by_project.entry(project.clone()).or_default().push(Container { name: e.names.join(","), state: e.state, health });
    }
    by_project
}

pub fn status_of(containers: &[Container]) -> &'static str {
    let health = |h: &str| containers.iter().any(|c| c.health.as_deref() == Some(h));
    if containers.is_empty() {
        "missing"
    } else if health("unhealthy") {
        "unhealthy"
    } else if containers.iter().any(|c| c.state != "running") {
        "stopped"
    } else if health("starting") {
        "starting"
    } else {
        "running"
    }
}

/// CPU and memory of one app: its running containers summed.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct AppStats {
    pub id: String,
    pub cpu_percent: f64,
    pub mem_bytes: u64,
}

/// One row of `podman stats --format json`. Podman 5 prints strings ("0.17%", "4.76MB / 67.3GB");
/// other versions print numbers (percent, bytes) under the Go field names.
#[derive(Deserialize)]
struct StatsEntry {
    #[serde(default, alias = "Name")]
    name: String,
    #[serde(default, alias = "CPU")]
    cpu_percent: serde_json::Value,
    #[serde(default, alias = "MemUsage")]
    mem_usage: serde_json::Value,
}

/// A size as podman or docker prints it: `4.76MB`, `512kB`, `1.5GiB`, `0B`.
fn parse_size(s: &str) -> Option<f64> {
    let s = s.trim();
    let split = s.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(s.len());
    let n: f64 = s[..split].parse().ok()?;
    let unit = match s[split..].trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1.0,
        "kb" | "k" => 1e3,
        "mb" => 1e6,
        "gb" => 1e9,
        "tb" => 1e12,
        "kib" => 1024.0,
        "mib" => 1024.0 * 1024.0,
        "gib" => 1024.0 * 1024.0 * 1024.0,
        "tib" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some(n * unit)
}

fn cpu_of(v: &serde_json::Value) -> f64 {
    match v {
        serde_json::Value::Number(n) => n.as_f64().unwrap_or(0.0),
        serde_json::Value::String(s) => s.trim().trim_end_matches('%').trim().parse().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// Used memory in bytes: a number, or the part before ` / ` of `"used / limit"`.
fn mem_of(v: &serde_json::Value) -> u64 {
    match v {
        serde_json::Value::Number(n) => n.as_f64().unwrap_or(0.0) as u64,
        serde_json::Value::String(s) => parse_size(s.split('/').next().unwrap_or("")).unwrap_or(0.0).round() as u64,
        _ => 0,
    }
}

/// The first JSON value of `text`; anything after it (stderr warnings appended by `distro_script`)
/// is ignored. Empty text is `None`.
fn first_json<T: serde::de::DeserializeOwned>(text: &str) -> Result<Option<T>, String> {
    serde_json::Deserializer::from_str(text).into_iter::<T>().next().transpose().map_err(|e| e.to_string())
}

/// Sums `podman stats --format json` rows per compose project, using the container names of
/// `parse_ps` output to find each row's project. Rows of containers outside any project are left
/// out. Sorted by app id.
pub fn aggregate_stats(stats_json: &str, ps: &HashMap<String, Vec<Container>>) -> Result<Vec<AppStats>, String> {
    let rows: Vec<StatsEntry> = first_json(stats_json).map_err(|e| format!("podman stats output unreadable: {e}"))?.unwrap_or_default();
    let project_of: HashMap<&str, &str> = ps.iter().flat_map(|(p, cs)| cs.iter().flat_map(|c| c.name.split(',')).map(move |n| (n, p.as_str()))).collect();
    let mut sums: HashMap<&str, AppStats> = HashMap::new();
    for r in &rows {
        let Some(&project) = project_of.get(r.name.as_str()) else { continue };
        let s = sums.entry(project).or_insert_with(|| AppStats { id: project.to_string(), cpu_percent: 0.0, mem_bytes: 0 });
        s.cpu_percent += cpu_of(&r.cpu_percent);
        s.mem_bytes += mem_of(&r.mem_usage);
    }
    let mut out: Vec<AppStats> = sums.into_values().collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

/// `podman stats` is skipped when nothing runs, so an empty engine is never an error.
const STATS_SH: &str = "set -e\nif [ -n \"$(podman ps -q)\" ]; then podman stats --no-stream --format json; fi\necho '## ps'\npodman ps --format json\n";

/// CPU and memory per installed app, from one `podman stats` call. Empty when the distro is not
/// running: it is never started for this.
pub fn stats(paths: &Paths) -> Result<Vec<AppStats>, String> {
    if !crate::diag::distro(paths).running {
        return Ok(vec![]);
    }
    let out = shell::distro_script_within(&paths.distro, STATS_SH, &[], shell::STATUS_LIMIT);
    if !out.ok {
        return Err(format!("podman stats failed: {}", tail(&out.text, 3)));
    }
    let (stats, ps) = out.text.split_once("## ps").ok_or("podman stats output unreadable")?;
    let entries: Vec<PsEntry> = first_json(ps).map_err(|e| format!("podman ps output unreadable: {e}"))?.unwrap_or_default();
    let ps = group_ps(entries);
    let installed = State::load(paths).apps;
    Ok(aggregate_stats(stats, &ps)?.into_iter().filter(|s| installed.iter().any(|a| a.id == s.id)).collect())
}

/// `podman ps -a`, then the apps konak-boot skipped at the distro's last boot (`<id><TAB><reason>`
/// lines from /var/lib/konak/boot-skipped, which storage.sh clears when the app's mounts start).
const PS_SH: &str = r#"set -e
podman ps -a --format json
echo '## skipped'
for f in /var/lib/konak/boot-skipped/*; do if [ -f "$f" ]; then printf "%s\t%s\n" "${f##*/}" "$(head -n 1 -- "$f")"; fi; done
"#;

/// Containers by app, and why konak-boot skipped an app (`parse_skipped`).
type Ps = (HashMap<String, Vec<Container>>, HashMap<String, String>);

/// Konak homes whose last `apps::list` listing failed (`ps_streak`).
static PS_FAILING: Mutex<Vec<std::path::PathBuf>> = Mutex::new(Vec::new());

/// Records whether the listing of `paths` failed now; true when that changed (a streak of failures
/// starts or ends).
fn ps_streak(paths: &Paths, failed: bool) -> bool {
    let mut failing = PS_FAILING.lock().unwrap_or_else(|e| e.into_inner());
    let was = failing.contains(&paths.home);
    if failed && !was {
        failing.push(paths.home.clone());
    } else if !failed && was {
        failing.retain(|h| h != &paths.home);
    }
    failed != was
}

fn podman_ps(paths: &Paths) -> Result<Ps, String> {
    podman_ps_with(paths, std::time::Duration::from_secs(2))
}

/// `podman_ps`, tried once more after `wait` when it fails: Podman's socket can refuse a
/// connection for a moment while an install starts containers, which is no error of the list. A
/// distro that did not answer within the limit is not asked again.
fn podman_ps_with(paths: &Paths, wait: std::time::Duration) -> Result<Ps, String> {
    let mut out = shell::distro_script_within(&paths.distro, PS_SH, &[], shell::STATUS_LIMIT);
    if !out.ok && out.text != "distro_not_responding" {
        // Within a streak of failures (`ps_streak`), not logged at every poll.
        if !PS_FAILING.lock().unwrap_or_else(|e| e.into_inner()).contains(&paths.home) {
            crate::log(paths, &format!("podman ps failed, tried again: {}", Redactor::new(vec![]).apply(&tail(&out.text, 2))));
        }
        std::thread::sleep(wait);
        out = shell::distro_script_within(&paths.distro, PS_SH, &[], shell::STATUS_LIMIT);
    }
    if !out.ok {
        return Err(format!("podman ps failed: {}", tail(&out.text, 3)));
    }
    let (ps, skipped) = out.text.split_once("## skipped").ok_or("podman ps output unreadable")?;
    Ok((parse_ps(ps)?, parse_skipped(skipped)))
}

/// konak-boot's reasons by app id: only lines of a valid id with a storage code.
fn parse_skipped(text: &str) -> HashMap<String, String> {
    text.lines()
        .filter_map(|l| l.split_once('\t'))
        .filter(|(id, why)| catalog::valid_label(id) && why.starts_with("storage_"))
        .map(|(id, why)| (id.to_string(), why.trim().to_string()))
        .collect()
}

/// The app's `.local` URL on `ports`: with the port on a fallback pair, no port on 80/443.
pub fn url(m: &Manifest, name: &str, ports: WebPorts) -> String {
    ports.url(m.https(), name)
}

/// Reads which apps konak-boot skipped at the distro's boot (`note_boot_skipped`), so their routes
/// close at once, before any panel or MCP listing (a tray-only Konak may never list them).
pub fn note_skips(paths: &Paths) {
    match podman_ps(paths) {
        Ok((_, skipped)) => note_boot_skipped(&skipped.keys().cloned().collect::<Vec<_>>()),
        Err(e) => crate::log(paths, &format!("boot skips not read: {e}")),
    }
}

/// Installed apps with live container status. When the distro cannot be read, status is `unknown`.
pub fn list(paths: &Paths) -> Vec<AppInfo> {
    let state = State::load(paths);
    let ports = active_ports(paths);
    let beat = crate::diag::heartbeat(paths);
    let ps = podman_ps(paths);
    // The panel polls every few seconds: a failing listing is logged once per streak.
    match (&ps, ps_streak(paths, ps.is_err())) {
        (Err(e), true) => crate::log(paths, &format!("{e} (logged again only after a listing works)")),
        (Ok(_), true) => crate::log(paths, "podman ps works again"),
        _ => {}
    }
    let ps = ps.ok();
    let skipped = ps.as_ref().map(|p| p.1.clone()).unwrap_or_default();
    // Only from a listing that worked: a failed one says nothing about the skips.
    if ps.is_some() {
        note_boot_skipped(&skipped.keys().cloned().collect::<Vec<_>>());
    }
    let ps = ps.map(|p| p.0);
    state
        .apps
        .iter()
        .filter_map(|a| {
            // Without a known port the app is listed without an address (`serve` leaves it out of
            // routing); a legacy record's app stays out, its layout is refused.
            let m = serve(paths, &a.id);
            if m.is_none() && matches!(records::load(paths, &a.id), Ok(Loaded::Legacy { .. })) {
                return None;
            }
            let containers = ps.as_ref().map(|p| p.get(&a.id).cloned().unwrap_or_default());
            // A user-stopped app has no containers (`stop`), which would otherwise read as missing.
            let status = match containers.as_deref() {
                Some(c) if a.stopped && !c.iter().any(|c| c.state == "running") => "stopped",
                Some(c) => status_of(c),
                None => "unknown",
            };
            Some(AppInfo {
                id: a.id.clone(),
                name: a.name.clone(),
                url: m.as_ref().map(|m| ports.url(m.https, &a.name)),
                local_url: m.as_ref().map(|m| format!("http://127.0.0.1:{}", m.port)),
                https: m.as_ref().map(|m| m.https).or_else(|| catalog::get(&a.id).map(|c| c.https())).unwrap_or(false),
                lan_access: m.as_ref().map(|m| m.lan_access).or_else(|| catalog::get(&a.id).map(|c| c.lan_access())).unwrap_or(false),
                lan_url: m.as_ref().and_then(|m| live_lan_url(a, m, beat.as_ref())),
                port: m.as_ref().map(|m| m.port),
                installed_unix: a.installed_unix,
                claimed: a.claimed,
                stopped: a.stopped,
                status,
                containers: containers.unwrap_or_default(),
                folders: windows_folders(paths, &a.id),
                blocked: blocked(a, status, &skipped),
                rewind_pending: state.rewind.contains(&a.id),
                first_login_user: if a.claimed { None } else { first_login(paths, &a.id).map(|f| f.user) },
            })
        })
        .collect()
}

/// The first account of installed app `id` (`AppDefinition::first_login`), from its install record;
/// `None` without one or without a record Konak can read.
fn first_login(paths: &Paths, id: &str) -> Option<catalog::FirstLogin> {
    match records::load(paths, id) {
        Ok(Loaded::Known(r)) => r.definition.first_login().cloned(),
        _ => None,
    }
}

/// The line `FIRST_LOGIN_SH` prints the value on, so stray output (wsl.exe or shell warnings)
/// cannot be taken for it.
const FIRST_LOGIN_LINE: &str = "KONAK-FIRST-LOGIN=";

/// Prints `FIRST_LOGIN_LINE` and the value of one variable of an app's `.env` (args: the app id and
/// the variable's name, both checked again here), and nothing else of the file. A refused argument,
/// a `.env` that is not a plain file and a missing variable fail without output.
const FIRST_LOGIN_SH: &str = r#"set -eu
id="$1" var="$2"
[[ "$id" =~ ^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$ && "$var" =~ ^[A-Z][A-Z0-9_]*$ ]] || exit 2
f=/var/lib/konak/apps/$id/.env
[ -f "$f" ] && [ ! -L "$f" ] || exit 3
while IFS= read -r line || [ -n "$line" ]; do
  case "$line" in "$var="*) printf 'KONAK-FIRST-LOGIN=%s\n' "${line#*=}"; exit 0 ;; esac
done < "$f"
exit 4
"#;

/// The generated password of app `id`'s first account (`first_login`), read from its `.env` in the
/// distro now, within the status limit. Only for an installed app that is not claimed, whose install
/// record has `first_login`; otherwise a code (`not_installed`, `first_login_claimed`,
/// `first_login_none`) and the distro is not asked. A failed read is a code too
/// (`first_login_unreadable`, `distro_not_responding`), never the distro's text. The value is not
/// logged or written anywhere: it goes to the caller only.
pub fn first_login_password(paths: &Paths, id: &str) -> Result<String, String> {
    let app = installed(paths, id)?;
    if app.claimed {
        return Err("first_login_claimed".into());
    }
    let f = first_login(paths, id).ok_or("first_login_none")?;
    // `validate` tied it to `secrets` already; the name goes to the distro only as an argument.
    if !catalog::valid_env_name(&f.password) {
        return Err("first_login_none".into());
    }
    let out = shell::distro_script_within(&paths.distro, FIRST_LOGIN_SH, &[&app.id, &f.password], shell::STATUS_LIMIT);
    if !out.ok {
        return Err(if out.text == "distro_not_responding" { "distro_not_responding" } else { "first_login_unreadable" }.into());
    }
    let mut values = out.text.lines().filter_map(|l| l.strip_prefix(FIRST_LOGIN_LINE));
    match (values.next(), values.next()) {
        (Some(v), None) if !v.is_empty() && !v.chars().any(char::is_control) => Ok(v.to_string()),
        _ => Err("first_login_unreadable".into()),
    }
}

/// konak-boot's reason for not starting app `a`, while it does not run and the user did not stop it.
fn blocked(a: &InstalledApp, status: &str, skipped: &HashMap<String, String>) -> Option<String> {
    (!a.stopped && matches!(status, "stopped" | "missing")).then(|| skipped.get(&a.id).cloned()).flatten()
}

/// The Windows folders app `id` uses: its content folders (from its record, else this PC's
/// defaults), then the libraries it mounts, each in variable order. A folder two entries share is
/// listed once, under the first. Konak never deletes them, whatever the removal mode.
pub(crate) fn windows_folders(paths: &Paths, id: &str) -> Vec<AppFolder> {
    let (m, saved) = match records::load(paths, id) {
        Ok(Loaded::Known(r)) => (r.definition, r.storage_paths),
        _ => match catalog::get(id) {
            Some(m) => (m.clone(), BTreeMap::new()),
            None => return vec![],
        },
    };
    let content = records::content_folders(paths, &m, &saved).into_iter().map(|(var, path)| AppFolder { var, role: "content", library: None, access: None, path });
    let libraries = m.storage().iter().filter_map(|(var, s)| match s {
        Storage::Library { library, access, .. } => paths
            .library(library)
            .map(|p| AppFolder { var: var.clone(), role: "library", library: Some(library.clone()), access: Some(*access), path: p.to_string_lossy().into_owned() }),
        _ => None,
    });
    let mut folders: Vec<AppFolder> = vec![];
    for f in content.chain(libraries) {
        if !folders.iter().any(|g| g.path == f.path) {
            folders.push(f);
        }
    }
    folders
}

/// Local checks for a new name of app `id`: syntax, reserved, unique among installed apps.
pub fn validate_name(state: &State, id: &str, name: &str) -> Result<(), String> {
    if !catalog::valid_label(name) {
        return Err("invalid_name".into());
    }
    if name == HOME_NAME {
        return Err("name_reserved".into());
    }
    if state.apps.iter().any(|a| a.id != id && a.name == name) {
        return Err("name_in_use".into());
    }
    Ok(())
}

/// Asks the LAN whether another device already answers to `<name>.local`.
pub fn name_free_on_lan(paths: &Paths, name: &str) -> Result<bool, String> {
    let ip = lan_ip().ok_or("no_lan_ip")?;
    let out = shell::run(&paths.mdns().to_string_lossy(), &[&ip, "1", name, "--check-only"]);
    crate::log(paths, &format!("name check {name}: {}", Redactor::new(vec![]).apply(&tail(&out.text, 1))));
    Ok(out.ok)
}

/// Names held by install and rename operations in progress (app id, name), so two of them cannot
/// pick the same name before either one is saved in `state.json`.
pub(crate) static RESERVED: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

/// Holds a reserved name until the operation ends.
pub(crate) struct Reservation(String);

impl Drop for Reservation {
    fn drop(&mut self) {
        RESERVED.lock().unwrap_or_else(|e| e.into_inner()).retain(|(id, _)| *id != self.0);
    }
}

pub(crate) fn reserved_by_other(reserved: &[(String, String)], id: &str, name: &str) -> bool {
    reserved.iter().any(|(i, n)| i != id && n == name)
}

/// Checks `name` for app `id` against the saved apps and the names other operations hold, and
/// reserves it, all under the state lock.
pub(crate) fn reserve(paths: &Paths, id: &str, name: &str) -> Result<Reservation, String> {
    let _guard = STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    validate_name(&State::try_load(paths)?, id, name)?;
    let mut reserved = RESERVED.lock().unwrap_or_else(|e| e.into_inner());
    if reserved_by_other(&reserved, id, name) {
        return Err("name_in_use".into());
    }
    reserved.retain(|(i, _)| i != id);
    reserved.push((id.to_string(), name.to_string()));
    Ok(Reservation(id.to_string()))
}

/// First free name from `base`, `base-2`, ... `base-5`, reserved for `id`.
fn pick_name(paths: &Paths, state: &State, id: &str, base: &str) -> Result<(String, Reservation), String> {
    for i in 1..=5 {
        let name = if i == 1 { base.to_string() } else { format!("{base}-{i}") };
        let held = reserved_by_other(&RESERVED.lock().unwrap_or_else(|e| e.into_inner()), id, &name);
        if validate_name(state, id, &name).is_ok() && !held && name_free_on_lan(paths, &name)? {
            // Another operation may have taken it during the LAN check; then try the next one.
            if let Ok(r) = reserve(paths, id, &name) {
                return Ok((name, r));
            }
        }
    }
    Err(format!("names {base} to {base}-5 are all taken on this network"))
}

/// Ports handed out by `port_for` and not yet in a saved record, so two installs or restores that
/// run at once never get the same one.
pub(crate) static PORT_RESERVED: Mutex<Vec<u16>> = Mutex::new(Vec::new());

/// A port handed out and not yet in a saved record; dropping it frees the reservation.
#[derive(Debug)]
pub(crate) struct PortLease {
    pub port: u16,
}

impl PortLease {
    /// Keeps the port reserved for the life of the process: an app runs on it, but no record holds
    /// it (a restore whose record save failed). The next start backfills the record from the app's
    /// `.env`, and the reservation list starts empty.
    pub(crate) fn keep(self) {
        std::mem::forget(self);
    }
}

impl Drop for PortLease {
    fn drop(&mut self) {
        let mut reserved = PORT_RESERVED.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = reserved.iter().position(|p| *p == self.port) {
            reserved.remove(i);
        }
    }
}

/// The host port for app `id` on this PC, held until the lease is dropped (once its record is saved).
/// `wanted`: the port a backup's record names. `install_no_free_port` when none is left.
pub(crate) fn port_for(paths: &Paths, id: &str, wanted: Option<u16>) -> Result<PortLease, String> {
    port_for_with(paths, id, wanted, &port_free)
}

/// `port_for` with the probe passed in. In this order: the port of the app's own record on this PC
/// (installed or kept, a newer record's too; also one outside the block, `records::own_port`) when
/// no other record holds it, never probed (the app may run on it); `wanted` when it is in the block, no other record or lease holds it and `free`
/// says so; the lowest port of the block no record or lease holds that `free` says is free. Records
/// and leases are read under the lease lock, and the chosen port is leased under it.
pub(crate) fn port_for_with(paths: &Paths, id: &str, wanted: Option<u16>, free: &dyn Fn(u16) -> bool) -> Result<PortLease, String> {
    let mut reserved = PORT_RESERVED.lock().unwrap_or_else(|e| e.into_inner());
    let held = records::ports_in_use(paths);
    let other_holds = |p: u16| held.iter().any(|(i, q)| *q == p && i != id);
    let own = match records::load(paths, id) {
        Ok(Loaded::Known(r)) => Some(r.definition.port()),
        Ok(Loaded::Newer { serve, .. }) => Some(serve.port),
        _ => None,
    };
    let port = own
        .filter(|p| records::own_port(*p) && !other_holds(*p))
        .or_else(|| wanted.filter(|p| records::has_port(*p) && !other_holds(*p) && !reserved.contains(p) && free(*p)))
        .or_else(|| catalog::PORT_RANGE.into_iter().find(|p| !held.iter().any(|(_, q)| q == p) && !reserved.contains(p) && free(*p)))
        .ok_or("install_no_free_port")?;
    reserved.push(port);
    Ok(PortLease { port })
}

/// Whether `port` is free for an app on this PC (`port_free_on` with the LAN IP of now).
pub(crate) fn port_free(port: u16) -> bool {
    port_free_on(port, crate::services::lan_ip().as_deref())
}

/// Whether app `port` can be used on Windows: nothing holds it on 127.0.0.1 (where Caddy reaches the
/// app), nor on the wildcard address or the LAN IP (in mirrored WSL the app's distro listener takes
/// those too), and nothing holds its IP port (`catalog::lan_port`) on the wildcard address or the
/// LAN IP (where Caddy serves the app by IP). Windows lets a specific address be bound over a
/// wildcard holder, and under mirrored WSL a distro listener holds a port without a Windows
/// listener, so only a bind on each address shows it. Off loopback the probe binds and never listens
/// (`services::can_bind`), so the firewall never asks.
pub(crate) fn port_free_on(port: u16, lan_ip: Option<&str>) -> bool {
    let ip_port = catalog::lan_port(port);
    let off_loopback = |p: u16| crate::services::can_bind("0.0.0.0", p) && lan_ip.is_none_or(|ip| crate::services::can_bind(ip, p));
    // Probed before the loopback listener below, which would hold the app port itself.
    if !off_loopback(port) {
        return false;
    }
    // Held, by name, for the whole probe.
    let loopback = std::net::TcpListener::bind(("127.0.0.1", port));
    let free = loopback.is_ok() && off_loopback(ip_port);
    drop(loopback);
    free
}

/// The port a definition is rendered on: `install_no_port` for a published definition (port 0), so
/// it never reaches a script or a `.env`. Any other port is the app's own (`records::own_port`),
/// also one outside the block that an install made before 2026-11-27 holds.
pub(crate) fn port_of(m: &Manifest) -> Result<u16, String> {
    Some(m.port()).filter(|p| records::own_port(*p)).ok_or_else(|| "install_no_port".into())
}

pub(crate) fn b64(s: &str) -> String {
    if s.is_empty() {
        "-".into()
    } else {
        base64::engine::general_purpose::STANDARD.encode(s)
    }
}

/// Where Caddy's requests come from, as the apps see them: Caddy connects to 127.0.0.1:<port> on
/// Windows, WSL relays that to the distro's loopback, and Podman's port forward then masquerades it
/// to the gateway of the app's compose network. Compose networks get /24s from Konak's own subnet
/// pool (`default_subnet_pools` in engine.sh, kept off Podman's default 10.89.0.0/16 so it never
/// collides with another Podman distro in the shared WSL network namespace); the exact /24 varies,
/// so the pool is the narrowest stable choice. Apps trust X-Forwarded-For only from here, and Caddy
/// overwrites that header with the real client address.
pub const PROXY_NET: &str = "10.234.0.0/16";

/// Values written to the app's `.env` by Konak (secrets and storage paths are added by the script).
/// `claimed_env` is added only once the app is claimed. `ports` are the web ports Caddy serves on:
/// `KONAK_URL` and `KONAK_HOSTPORT` carry the port on the fallback and drop it on 80/443, while
/// `KONAK_HOST` is always the bare name (trusted domains, an app's own domain setting). `lan_ip` is
/// the PC's LAN IP (`services::render_lan_ip`): `KONAK_LAN_URL` is `lan_url` of it, empty without one.
/// The variables `env_lines` writes to an app's `.env` before its `env` and `claimed_env` lines, in
/// that order: the only names those values may use (`catalog::validate`), because `.env` resolves a
/// name only against the lines above it. `KONAK_TZ`, the secrets and the storage paths come later.
pub const ENV_PLACEHOLDERS: [&str; 6] = ["KONAK_HOST", "KONAK_HOSTPORT", "KONAK_URL", "KONAK_PORT", "KONAK_PROXY_NET", "KONAK_LAN_URL"];

pub fn env_lines(m: &Manifest, name: &str, claimed: bool, ports: WebPorts, lan_ip: Option<&str>) -> String {
    let (host, url) = (format!("{name}.local"), url(m, name, ports));
    let hostport = format!("{host}{}", ports.suffix(m.https()));
    let lan = lan_ip.map(|ip| lan_url(ip, m.port())).unwrap_or_default();
    // In the order of `ENV_PLACEHOLDERS`.
    let values = [host.clone(), hostport.clone(), url.clone(), m.port().to_string(), PROXY_NET.to_string(), lan.clone()];
    let mut lines: Vec<String> = ENV_PLACEHOLDERS.iter().zip(&values).map(|(n, v)| format!("{n}={v}")).collect();
    let claimed_env = m.claimed_env().iter().filter(|_| claimed);
    for (k, v) in m.env().iter().chain(claimed_env) {
        let v = v.replace("${KONAK_HOSTPORT}", &hostport).replace("${KONAK_HOST}", &host).replace("${KONAK_URL}", &url).replace("${KONAK_LAN_URL}", &lan).replace("${KONAK_PROXY_NET}", PROXY_NET);
        lines.push(format!("{k}={v}"));
    }
    lines.join("\n")
}

/// An app's address by the PC's LAN IP, from its app `port`: the one rule for `${KONAK_LAN_URL}`,
/// Caddy's IP site, the home page, the panel and MCP. Plain HTTP (Konak's certificates cover `.local`
/// names only), on the app's IP port (`catalog::lan_port`).
pub fn lan_url(ip: &str, port: u16) -> String {
    format!("http://{ip}:{}", catalog::lan_port(port))
}

/// App `a`'s address by the LAN IP while its Caddy site is live: the app has one
/// (`services::served_by_ip`), the supervisor's heartbeat holds a LAN IP, Caddy did not drop the
/// site (`ip_sites_dropped`), and the LAN is not blocked. `None` otherwise, with no reason.
pub fn live_lan_url(a: &InstalledApp, m: &Serve, beat: Option<&crate::diag::Heartbeat>) -> Option<String> {
    let beat = beat.filter(|b| !b.lan_blocked && !b.ip_sites_dropped.contains(&a.id))?;
    let ip = beat.lan_ip.as_deref()?;
    crate::services::served_by_ip(a, m).then(|| lan_url(ip, m.port))
}

/// Whether the app's settings carry its LAN address (`${KONAK_LAN_URL}` in `env` or `claimed_env`;
/// `catalog::validate` refuses it anywhere else), so a LAN IP change must re-render it.
pub fn uses_lan_url(m: &Manifest) -> bool {
    m.env().values().chain(m.claimed_env().values()).any(|v| v.contains("${KONAK_LAN_URL}"))
}

/// A render of a claimed app that uses `${KONAK_LAN_URL}` with another LAN IP than the recorded one
/// (none included, while the PC is off the network) clears the record, so the supervisor renders the
/// users again for the IP it has at a later tick. Other renders leave the record as it is.
fn note_lan_ip_rendered(paths: &Paths, m: &Manifest, claimed: bool, lan_ip: Option<&str>) -> Result<(), String> {
    if !claimed || !uses_lan_url(m) || State::try_load(paths)?.rendered_lan_ip.as_deref() == lan_ip {
        return Ok(());
    }
    update_state(paths, |s| s.rendered_lan_ip = None)
}

/// Each storage variable and the path inside the distro it stands for: state under the app's state
/// store folder, cache under its cache folder, content and libraries at their mount points
/// (`storage.sh mounts-write`).
pub(crate) fn storage_env(m: &Manifest) -> Vec<(&str, String)> {
    let id = m.id();
    m.storage()
        .iter()
        .map(|(var, s)| {
            let path = match s {
                Storage::State { path } => format!("/var/lib/konak/apps/{id}/{path}"),
                Storage::Cache { path, .. } => format!("/var/lib/konak/cache/{id}/{path}"),
                Storage::Content { .. } | Storage::Library { .. } => format!("/mnt/konak/{id}/{}", var.to_lowercase()),
            };
            (var.as_str(), path)
        })
        .collect()
}

/// `storage_env` as app-install.sh reads it: "VAR<TAB>path" lines, a cache entry's seed files
/// following its path ("<TAB>name name").
pub(crate) fn storage_lines(m: &Manifest) -> String {
    storage_env(m)
        .iter()
        .map(|(var, path)| match &m.storage()[*var] {
            Storage::Cache { seed, .. } if !seed.is_empty() => format!("{var}\t{path}\t{}\n", seed.join(" ")),
            _ => format!("{var}\t{path}\n"),
        })
        .collect()
}

/// The record of a new install: the definition, and the content folders it gets: the one `chosen`
/// for an entry, else the default. A chosen folder must be a drive folder Konak can mount
/// (`install_folder_invalid: <folder>`), holds no Windows or app secrets (`install_folder_sensitive:
/// <folder>`, `records::sensitive_folder`; `folder_sensitive_unknown` when it cannot be checked) and shares no files with another folder
/// (`install_folder_conflict: <folder>`, `records::folder_conflict`).
pub(crate) fn new_record(paths: &Paths, m: &Manifest, chosen: &BTreeMap<String, String>) -> Result<records::InstallRecord, String> {
    // Not a drive root, and not a file or a path below one (the nearest existing step is a folder).
    let no_folder = |f: &str| f.trim_end_matches('\\').len() == 2 || std::path::Path::new(f).ancestors().find(|a| a.exists()).is_some_and(|a| !a.is_dir());
    if let Some((_, folder)) = chosen.iter().find(|(var, folder)| !matches!(m.storage().get(*var), Some(Storage::Content { .. })) || !windows_folder_ok(folder) || no_folder(folder) || records::leads_into_wsl(folder)) {
        return Err(format!("install_folder_invalid: {folder}"));
    }
    for folder in chosen.values() {
        match records::sensitive_folder(folder) {
            Some(false) => {}
            Some(true) => return Err(format!("install_folder_sensitive: {folder}")),
            None => return Err("folder_sensitive_unknown".into()),
        }
    }
    if let Some(folder) = records::folder_conflict(paths, m, chosen) {
        return Err(format!("install_folder_conflict: {folder}"));
    }
    let mut rec = records::from_catalog(m);
    rec.storage_paths = records::content_folders(paths, m, chosen);
    Ok(rec)
}

/// How an app's memory need (`min_ram_mb`) fits this PC.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum MemoryFit {
    Fits,
    /// The PC has enough, but WSL gives Konak's environment less (about half the PC's memory by
    /// default): installed with a warning, since the user can give WSL more.
    WslShort,
    /// The PC itself has less: the install is refused.
    Low,
}

/// The install's memory rule, the same for the panel's wizard and MCP's `install_app`: refused only
/// when the PC's total memory is below `need_mb`; WSL's share below it is a warning. An unknown
/// measure never refuses.
pub fn memory_fit(need_mb: u32, pc_total_mb: Option<u64>, wsl_total_mb: Option<u64>) -> MemoryFit {
    let need = u64::from(need_mb);
    if pc_total_mb.is_some_and(|t| t < need) {
        MemoryFit::Low
    } else if wsl_total_mb.is_some_and(|t| t < need) {
        MemoryFit::WslShort
    } else {
        MemoryFit::Fits
    }
}

/// A new install of `id` on a PC whose memory is below its need is `install_memory_low` (MCP's
/// `install_app`; the panel's wizard refuses before it). A repair is never refused.
pub fn memory_allows(paths: &Paths, id: &str) -> Result<(), String> {
    if State::load(paths).apps.iter().any(|a| a.id == id) {
        return Ok(());
    }
    let Some(m) = catalog::get(id) else { return Ok(()) };
    match memory_fit(m.min_ram_mb(), crate::diag::host_ram().map(|(_, total)| total), None) {
        MemoryFit::Low => Err("install_memory_low".into()),
        _ => Ok(()),
    }
}

/// The content folders of the new installs that run now, by app, and of the apps a restore brings
/// to this PC with chosen folders, by `restore:<app>` (`hold_for_restore`), so an install of the
/// same app never replaces or drops a restore's hold: their records are saved only once they are
/// up, so `records::folder_conflict` cannot see them yet.
/// Each folder is kept with the place it led to when it was checked (`settings::norm`), which the
/// install's mount must still find (`checked_place`).
static INSTALLING: std::sync::Mutex<BTreeMap<String, Vec<(String, String)>>> = std::sync::Mutex::new(BTreeMap::new());

/// A running new install's hold on its content folders (`claim_folders`); released when dropped.
pub(crate) struct FolderClaim(String);

impl Drop for FolderClaim {
    fn drop(&mut self) {
        INSTALLING.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.0);
    }
}

/// Holds `rec`'s content folders for its new install until the claim is dropped (after its record
/// is saved, or its failure). Under one lock, the `chosen` folders are checked again against the saved
/// records (`records::folder_conflict`: an install that finished meanwhile) and against the other
/// installs still running and the restores' holds (of this app too): `install_folder_conflict:
/// <folder>` when they share files.
pub(crate) fn claim_folders(paths: &Paths, m: &Manifest, chosen: &BTreeMap<String, String>, rec: &records::InstallRecord) -> Result<FolderClaim, String> {
    claim_as(paths, m, chosen, rec, m.id().to_string())
}

/// `claim_folders` for a restore of app `m` new to this PC with `chosen` folders, held under
/// `restore:<id>` from the restore's check to its end.
pub(crate) fn hold_for_restore(paths: &Paths, m: &Manifest, chosen: &BTreeMap<String, String>, rec: &records::InstallRecord) -> Result<FolderClaim, String> {
    claim_as(paths, m, chosen, rec, format!("restore:{}", m.id()))
}

/// `claim_folders` under `key`: every other key's folders count.
fn claim_as(paths: &Paths, m: &Manifest, chosen: &BTreeMap<String, String>, rec: &records::InstallRecord, key: String) -> Result<FolderClaim, String> {
    let mut running = INSTALLING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(folder) = records::folder_conflict(paths, m, chosen) {
        return Err(format!("install_folder_conflict: {folder}"));
    }
    let overlap = |a: &str, b: &str| crate::settings::inside(std::path::Path::new(a), std::path::Path::new(b)) || crate::settings::inside(std::path::Path::new(b), std::path::Path::new(a));
    let others = running.iter().filter(|(k, _)| **k != key).flat_map(|(_, f)| f.iter().map(|(folder, _)| folder));
    let theirs: Vec<&String> = others.collect();
    if let Some(folder) = rec.storage_paths.values().find(|f| theirs.iter().any(|o| overlap(f, o))) {
        return Err(format!("install_folder_conflict: {folder}"));
    }
    running.insert(key.clone(), rec.storage_paths.values().map(|f| (f.clone(), crate::settings::norm(std::path::Path::new(f)))).collect());
    Ok(FolderClaim(key))
}

/// Where `folder` of app `id`'s running new install (else its restore's hold) led when it was
/// checked; `None` when neither holds it.
fn checked_place(id: &str, folder: &str) -> Option<String> {
    let running = INSTALLING.lock().unwrap_or_else(|e| e.into_inner());
    [id.to_string(), format!("restore:{id}")]
        .iter()
        .find_map(|k| running.get(k)?.iter().find(|(f, _)| f.eq_ignore_ascii_case(folder)).map(|(_, place)| place.clone()))
}

/// storage.sh's mount spec for the app's content and library entries ("VAR<TAB>owner<TAB>mode<TAB>
/// ro|rw<TAB>folder" lines), each Windows folder checked first. Content folders come from `saved`
/// (the install record), else from `new` (a new install's folders, not saved yet), else the
/// default; libraries from their folder on this PC. `saved` is `None`
/// when no record is on disk before this operation (a new install, or a restore of an app new to
/// this PC): every folder is made, also without `start` (a stopped restore), since the app's next
/// start finds nothing else to make them. Otherwise only a content folder that has no saved path
/// yet is made; any other missing folder is `storage_folder_missing: <folder>` (a deleted folder
/// or a disk that is gone is never replaced by an empty one). Without `start`, an app with a record
/// (a render of an app that is not started) gets its folders neither made nor checked: the units
/// are only rewritten, and the next start checks them. A folder Konak cannot mount is
/// `install_folder_invalid: <folder>` for a new install's content folder in `new` (the user may
/// choose another), else `storage_folder_invalid: <folder>` (a saved folder or a library: nothing to choose).
/// A new install's content folder that leads elsewhere than when `claim_folders` checked it (a
/// junction swapped in meanwhile) is `install_folder_moved: <folder>`, before anything is made or
/// mounted. Once installed, a folder is never refused for where it leads.
pub(crate) fn mount_spec(paths: &Paths, m: &Manifest, saved: Option<&BTreeMap<String, String>>, new: &BTreeMap<String, String>, start: bool) -> Result<String, String> {
    let content = records::content_folders(paths, m, saved.unwrap_or(new));
    let mut spec = String::new();
    for (var, s) in m.storage() {
        let (folder, owner, mode, access, make) = match s {
            Storage::Content { owner, mode } => (content[var].clone(), owner, mode, "rw", saved.is_none_or(|p| !p.contains_key(var))),
            Storage::Library { library, access, owner, mode } => {
                let dir = paths.library(library).ok_or_else(|| format!("unknown library {library}"))?;
                (dir.to_string_lossy().into_owned(), owner, mode, if *access == Access::Ro { "ro" } else { "rw" }, saved.is_none())
            }
            Storage::State { .. } | Storage::Cache { .. } => continue,
        };
        // Also a folder that leads into a WSL distro (`records::leads_into_wsl`), as chosen or since.
        if !windows_folder_ok(&folder) || records::leads_into_wsl(&folder) {
            // Only a new install's content folder (given in `new`) is one the user can still choose
            // again; a restore of an app new to this PC has no record and nothing to choose.
            let chosen = saved.is_none() && matches!(s, Storage::Content { .. }) && new.contains_key(var);
            return Err(format!("{}: {folder}", if chosen { "install_folder_invalid" } else { "storage_folder_invalid" }));
        }
        // A new install mounts the folder its checks saw, not one a junction swapped in since.
        if saved.is_none() && matches!(s, Storage::Content { .. }) && new.contains_key(var) {
            if let Some(place) = checked_place(m.id(), &folder) {
                if place != crate::settings::norm(std::path::Path::new(&folder)) {
                    return Err(format!("install_folder_moved: {folder}"));
                }
            }
        }
        let missing = || format!("storage_folder_missing: {folder}");
        if make && (start || saved.is_none()) {
            // Made from Windows, so drvfs case=dir does not mark it: Konak does.
            let dir = std::path::Path::new(&folder);
            // An empty content folder the user made for it (the picker's "New folder") is marked
            // too; one holding files is left as it is (Windows refuses the flag there).
            let empty = matches!(s, Storage::Content { .. }) && std::fs::read_dir(dir).is_ok_and(|mut d| d.next().is_none());
            // A new install's empty chosen folder is the app's from now on: private, as one Konak
            // makes (`becomes_private`, as the wizard's folder check told the user). A library, or a
            // folder holding anything, keeps its permissions.
            if matches!(s, Storage::Content { .. }) && saved.is_none() && new.contains_key(var) && crate::paths::becomes_private(dir) {
                if let Err(e) = crate::paths::make_private(dir) {
                    crate::log(paths, &format!("storage {var}: {e}"));
                }
            }
            let _ = crate::paths::take_private_failure();
            let made = crate::paths::create_dirs_case_sensitive(dir, dir);
            if empty {
                if let Err(e) = crate::paths::set_case_sensitive(dir) {
                    crate::log(paths, &format!("storage {var}: {e}; file names that differ only in case share one file there"));
                }
            }
            // Taken before an error returns, so it is never logged later under another name.
            if let Some(e) = crate::paths::take_case_flag_failure() {
                crate::log(paths, &format!("storage {var}: {e}; file names that differ only in case share one file there"));
            }
            if let Some(e) = crate::paths::take_private_failure() {
                crate::log(paths, &format!("storage {var}: {e}"));
            }
            made.map_err(|_| missing())?;
        } else if start && !std::path::Path::new(&folder).is_dir() {
            return Err(missing());
        }
        spec += &format!("{var}\t{owner}\t{mode}\t{access}\t{folder}\n");
    }
    Ok(spec)
}

/// storage.sh's coded refusals of the state store: exit 5 with its `storage_not_ready:` line (the
/// store is not mounted, as after a distro restart whose mount failed), exit 9 with its
/// `storage_read_only:` line. Both need their line: a command could exit 5 or 9 on its own.
pub(crate) fn store_code(out: &shell::Out) -> Option<&'static str> {
    match out.code {
        _ if out.ok => None,
        Some(5) if out.text.contains("storage_not_ready: ") => Some("storage_not_ready"),
        Some(9) if out.text.contains("storage_read_only: ") => Some("storage_read_only"),
        _ => None,
    }
}

/// The error of a start refused for a missing Windows folder starts with this (then the folder).
pub(crate) const FOLDER_MISSING: &str = "storage_folder_missing: ";

/// storage.sh's exit 5 with its marker line: a mount unit failed, so its Windows folder is missing
/// (or its disk is gone). The marker is needed too, since a command could exit 5 on its own.
pub(crate) fn mounts_result(out: &shell::Out) -> Result<(), String> {
    if out.ok {
        return Ok(());
    }
    match out.text.lines().map(str::trim).find(|l| l.starts_with(FOLDER_MISSING)) {
        Some(line) if out.code == Some(5) => Err(line.to_string()),
        _ => Err(format!("storage_mounts_failed: {}", tail(&out.text, 5))),
    }
}

/// Writes the app's mount units from its definition and record (`mounts-write`) and, with `start`,
/// starts them. `new`: the content folders of a new install (no record yet), as `mount_spec`.
fn write_mounts(paths: &Paths, m: &Manifest, start: bool, new: &BTreeMap<String, String>) -> Result<(), String> {
    // No record yet is a new install; any other record keeps the folders it has (none made again).
    let saved = match records::load(paths, m.id()) {
        Ok(Loaded::Missing) => None,
        Ok(Loaded::Known(r)) => Some(r.storage_paths),
        _ => Some(BTreeMap::new()),
    };
    let spec = b64(&mount_spec(paths, m, saved.as_ref(), new, start)?);
    let mut args = vec!["mounts-write", m.id(), spec.as_str()];
    if start {
        args.push("start");
    }
    let out = shell::distro_script(&paths.distro, crate::installer::STORAGE_SH, &args);
    crate::log(paths, &format!("mounts of {}: {}", m.id(), Redactor::new(vec![]).apply(&tail(&out.text, 2))));
    // Started mounts clear a boot skip, as `mounts_start` does (storage.sh drops its reason file).
    mounts_result(&out).inspect(|()| if start { clear_boot_skipped(m.id()) })
}

/// Rewrites app `id`'s mount units from its install record on disk (its definition and saved
/// folders) without starting them. A failed restore over the app wrote the backup definition's
/// units; once its old data is back, the units follow the old definition again before it starts.
/// Nothing to do without a readable record (no units of Konak's own are then known).
pub(crate) fn rewrite_mounts(paths: &Paths, id: &str) -> Result<(), String> {
    match records::load(paths, id) {
        Ok(Loaded::Known(r)) => write_mounts(paths, &r.definition, false, &BTreeMap::new()),
        _ => Ok(()),
    }
}

/// What storage.sh's `mounts-write` says of a unit it rewrote while the app runs.
const REMOUNT_PENDING: &str = "applies at its next start";

/// At Konak's start: app `id`'s mount units written again from its install record, without
/// starting them, so an install made before the unit options changed (F24's `noexec`) gets the
/// current ones (N16-2). storage.sh leaves an unchanged unit alone. A unit that changed while the
/// app runs is applied the way an install does it (F3): the containers stop, the units are mounted
/// again (`mounts-start`), and the containers start. Nothing to do without a readable record.
pub(crate) fn refresh_mounts(paths: &Paths, id: &str) -> Result<(), String> {
    let Ok(Loaded::Known(r)) = records::load(paths, id) else { return Ok(()) };
    let spec = b64(&mount_spec(paths, &r.definition, Some(&r.storage_paths), &BTreeMap::new(), false)?);
    let out = shell::distro_script(&paths.distro, crate::installer::STORAGE_SH, &["mounts-write", id, &spec]);
    mounts_result(&out)?;
    if !out.text.contains(REMOUNT_PENDING) {
        return Ok(());
    }
    crate::log(paths, &format!("mounts of {id} changed while it runs: stopped, mounted again and started"));
    let stop = compose(paths, id, "stop");
    if !stop.ok {
        return Err(redacted(paths, &format!("stop of {id} failed: {}", tail(&stop.text, 6))));
    }
    compose_start(paths, id, "start", "start").map_err(|e| redacted_unless_code(paths, e))
}

/// Waits up to `$1` seconds while konak-boot.service is still starting the apps' containers (a
/// oneshot unit is `activating` until its script ends); exit 1 when it still is.
pub(crate) const BOOT_WAIT_SH: &str = r#"for _ in $(seq 1 "$1"); do
  [ "$(systemctl is-active konak-boot.service)" = activating ] || exit 0
  sleep 1
done
echo "konak-boot.service is still starting the apps after $1 s"
exit 1
"#;

/// How long Konak's start waits for konak-boot.service before it rewrites a changed mount unit.
const BOOT_WAIT_S: u32 = 300;

/// Whether writing app `id`'s mount units from its record would change any (`mounts-write ...
/// check`); `false` without a readable record.
fn mounts_differ(paths: &Paths, id: &str) -> Result<bool, String> {
    let Ok(Loaded::Known(r)) = records::load(paths, id) else { return Ok(false) };
    let spec = b64(&mount_spec(paths, &r.definition, Some(&r.storage_paths), &BTreeMap::new(), false)?);
    let out = shell::distro_script(&paths.distro, crate::installer::STORAGE_SH, &["mounts-write", id, &spec, "check"]);
    if !out.ok {
        return Err(format!("mount check failed: {}", tail(&out.text, 3)));
    }
    Ok(out.text.lines().any(|l| l.trim() == "units differ"))
}

/// At Konak's start, for the installed apps `ids`: only an app whose mount units differ from its
/// record is held in `busy` and written again (`refresh_mounts`), so the others stay free. Before
/// the first write Konak waits for konak-boot.service to finish starting the containers (up to
/// `BOOT_WAIT_S`, then it goes on with a log line): a unit remounted while konak-boot starts that
/// app's containers would leave them on the bare mount point. Failures are logged.
pub(crate) fn refresh_changed_mounts(paths: &Paths, ids: &[String], busy: &std::sync::Mutex<std::collections::HashSet<String>>) {
    let mut waited = false;
    // An unfinished update or restore may have rendered a revision other than the record's on disk
    // (its save failed); its own recovery puts that right, so its units are left as they are.
    let unfinished = [crate::update::inflight_app(paths), crate::restore::inflight_app(paths)];
    for id in ids {
        if unfinished.iter().any(|u| u.as_deref() == Some(id.as_str())) {
            crate::log(paths, &format!("mounts of {id} not refreshed: its update or restore did not finish"));
            continue;
        }
        match mounts_differ(paths, id) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(e) => {
                crate::log(paths, &format!("mounts of {id} not refreshed: {e}"));
                continue;
            }
        }
        if !busy.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(id.clone()) {
            crate::log(paths, &format!("mounts of {id} not refreshed: the app is busy; at the next start"));
            continue;
        }
        if !waited {
            waited = true;
            let out = shell::distro_script(&paths.distro, BOOT_WAIT_SH, &[&BOOT_WAIT_S.to_string()]);
            if !out.ok {
                crate::log(paths, &format!("mount refresh goes on: {}", Redactor::new(vec![]).apply(&tail(&out.text, 2))));
            }
        }
        let r = refresh_mounts(paths, id);
        busy.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(id);
        if let Err(e) = r {
            crate::log(paths, &format!("mounts of {id} not refreshed: {e}"));
        }
    }
}

fn redacted(paths: &Paths, text: &str) -> String {
    Redactor::load(paths).apply(text)
}

/// Renders the app under `name` for the web `ports` and, with `up`, (re)creates and starts it; with
/// `hook`, runs it after the app is healthy. Without `up` only the files are written (a stopped app
/// stays stopped) and `hook` is not run.
/// An image registry refused the pull for too many downloads (Docker Hub's limit for anonymous pulls
/// from one IP address): the panel says to try again later instead of showing the raw error.
fn rate_limited(output: &str) -> bool {
    let o = output.to_ascii_lowercase();
    o.contains("toomanyrequests") || o.contains("429 too many requests")
}

pub(crate) fn run_install(paths: &Paths, m: &Manifest, name: &str, claimed: bool, hook: Option<&str>, ports: WebPorts, up: bool) -> Result<(), String> {
    port_of(m)?;
    // Mount units first: they are started before the containers, and a missing folder stops here.
    write_mounts(paths, m, up, &BTreeMap::new())?;
    render_app(paths, m, name, claimed, hook, ports, up)
}

/// `run_install` once the mount units are written.
fn render_app(paths: &Paths, m: &Manifest, name: &str, claimed: bool, hook: Option<&str>, ports: WebPorts, up: bool) -> Result<(), String> {
    let port = port_of(m)?;
    let storage = storage_lines(m);
    let secrets = if m.secrets().is_empty() { "-".to_string() } else { m.secrets().join(" ") };
    let hook = if up { hook.unwrap_or("") } else { "" };
    let mode = if up { "up" } else { "render" };
    // The definition's own health timeout and migration probe, for every render (an update's
    // steps need them; an install, rename or claim of a definition without a probe gets 300 s).
    let timeout = m.health_timeout_s().to_string();
    let probe = m.hook(Moment::MigrationCheck).unwrap_or("");
    let port_arg = port.to_string();
    let lan_ip = crate::services::render_lan_ip(paths)?;
    note_lan_ip_rendered(paths, m, claimed, lan_ip.as_deref())?;
    let env = env_lines(m, name, claimed, ports, lan_ip.as_deref());
    let args = [m.id(), port_arg.as_str(), m.health_path(), &b64(m.compose()), &b64(&env), &secrets, &b64(&storage), &b64(hook), mode, &timeout, &b64(probe)];
    let out = shell::distro_script(&paths.distro, INSTALL_SH, &args);
    // With this definition's own secret names: a restore saves its record only after the install.
    let redactor = Redactor::load_with(paths, m.secrets());
    crate::log(paths, &format!("install {} as {name}: {}", m.id(), redactor.apply(&tail(&out.text, 2))));
    if !out.ok {
        let failure = redactor.apply(&format!("install of {} failed: {}", m.id(), tail(&out.text, 6)));
        return Err(if rate_limited(&out.text) { format!("registry_rate_limited: {failure}") } else { failure });
    }
    if up {
        windows_side_check(m.id(), port, PORT_WINDOW)?;
        crate::log(paths, &format!("install {}: 127.0.0.1:{port} answers from Windows", m.id()));
    }
    Ok(())
}

/// Renders a restored app (its folder and volumes are in place) under `name` for the web ports Caddy
/// serves on now, so the settings that embed the app's own address follow this PC. With `up` it is
/// started with the install's health checks and the `post_rename` hook, which points settings the
/// app stored itself (Nextcloud's trusted domain) at `name`; without, only the files are written.
/// `new`: the content folders chosen for an app new to this PC (no record yet), mounted as a new
/// install's (`mount_spec`); empty, the record's or the defaults.
pub(crate) fn render_restored(paths: &Paths, m: &Manifest, name: &str, claimed: bool, up: bool, new: &BTreeMap<String, String>) -> Result<(), String> {
    let ports = render_ports(paths)?;
    write_mounts(paths, m, up, new)?;
    render_app(paths, m, name, claimed, m.hook(Moment::AfterRename), ports, up)
}

/// Runs a definition hook (`after_state_rewind`) for an app that is up, the way app-install.sh runs
/// `post_rename`: bash in the app folder with its `.env` exported, docker-compose on Podman's socket,
/// ended after `$3` seconds (exit 124). Args: id hook_b64 timeout_s. KONAK_APPS_DIR only exists so
/// the script can be tested outside the distro.
pub(crate) const HOOK_SH: &str = r#"set -euo pipefail
id="$1" hook=$(printf '%s' "$2" | base64 -d) limit="$3"
[[ "$id" =~ ^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$ ]] || { echo "bad app id: $id" >&2; exit 2; }
[[ "$limit" =~ ^[1-9][0-9]{0,5}$ ]] || { echo "bad timeout: $limit" >&2; exit 2; }
cd "${KONAK_APPS_DIR:-/var/lib/konak/apps}/$id"
export DOCKER_HOST=unix:///run/podman/podman.sock
unset COMPOSE_FILE COMPOSE_PATH_SEPARATOR
# .env is exported line by line instead of sourced, so values are never run as shell code.
while IFS= read -r line; do if [ -n "$line" ]; then export "$line"; fi; done < .env
code=0
timeout -k 10 "$limit" bash -euo pipefail -c "$hook" </dev/null 2>&1 || code=$?
if [ "$code" = 124 ]; then echo "hook timed out after $limit seconds" >&2; exit 124; fi
# SIGKILL: timeout's own after its TERM went unheeded, or the kernel's out-of-memory killer.
if [ "$code" = 137 ]; then echo "hook killed (time limit or out of memory)" >&2; exit 137; fi
exit "$code"
"#;

/// The error of a hook that ran out of time starts with this.
pub(crate) const HOOK_TIMEOUT: &str = "hook_timeout";

/// Runs `hook` for the app of definition `m` (`HOOK_SH`) within the definition's
/// `after_state_rewind_timeout_s`; its output, redacted, or why it failed (`hook_timeout: ...`
/// when it ran out of time).
pub(crate) fn run_hook(paths: &Paths, m: &Manifest, hook: &str) -> Result<String, String> {
    let id = m.id();
    let out = shell::distro_script(&paths.distro, HOOK_SH, &[id, &b64(hook), &m.after_state_rewind_timeout_s().to_string()]);
    // With the definition's own secret names: a restore runs the hook before it saves the record.
    let text = Redactor::load_with(paths, m.secrets()).apply(&tail(&out.text, 6));
    match out.code {
        _ if out.ok => Ok(text),
        Some(124) => Err(format!("{HOOK_TIMEOUT}: the hook of {id}: {text}")),
        _ => Err(format!("the hook of {id} failed: {text}")),
    }
}

/// Runs the pending `after_state_rewind` of app `a` (listed in `rewind`) as it starts: `up`
/// renders and starts it with the install's health checks, then the hook runs, all before the app
/// counts as running. A failed hook is logged and stays listed for the next start; the start
/// itself goes on. `Ok(false)`: nothing was pending (the caller starts the app itself).
fn start_with_pending_rewind(paths: &Paths, a: &InstalledApp, up: &dyn Fn(&Manifest) -> Result<(), String>, hook: &dyn Fn(&Manifest, &str) -> Result<String, String>) -> Result<bool, String> {
    if !State::load(paths).rewind.contains(&a.id) {
        return Ok(false);
    }
    let m = definition(paths, &a.id)?;
    up(&m)?;
    run_pending_rewind(paths, &m, hook)?;
    Ok(true)
}

/// The listed `after_state_rewind` of app `m`, which is up: unlisted once it worked (or when the
/// definition has none); a failure is logged and stays listed for the next start.
fn run_pending_rewind(paths: &Paths, m: &Manifest, hook: &dyn Fn(&Manifest, &str) -> Result<String, String>) -> Result<(), String> {
    let id = m.id();
    let Some(h) = m.hook(Moment::AfterRewind) else {
        return update_state(paths, |s| s.rewind.retain(|r| r != id));
    };
    match hook(m, h) {
        Ok(out) => {
            crate::log(paths, &format!("start {id}: pending after_state_rewind done: {}", tail(&out, 3)));
            if let Err(e) = update_state(paths, |s| s.rewind.retain(|r| r != id)) {
                crate::log(paths, &format!("start {id}: after_state_rewind stays listed: {e}"));
            }
        }
        // `hook` gives redacted text (`run_hook`).
        Err(e) => crate::log(paths, &format!("start {id}: pending after_state_rewind failed, tried again at the next start: {e}")),
    }
    Ok(())
}

/// How long the published port may take to answer from Windows once the app itself answered.
const PORT_WINDOW: std::time::Duration = std::time::Duration::from_secs(30);

/// The install script's health probe goes to the container's own address, which proves the app is
/// up but not that Caddy can reach it. Caddy connects to `127.0.0.1:<port>` on Windows, which reaches
/// the published port through WSL (localhost forwarding in NAT mode, the mirrored loopback in
/// mirrored mode) and netavark's port forward; a stale forward rule or a FORWARD DROP set by another
/// distro breaks only that leg. So the same path is probed from here, for up to `window`.
fn windows_side_check(id: &str, port: u16, window: std::time::Duration) -> Result<(), String> {
    let deadline = std::time::Instant::now() + window;
    loop {
        if crate::diag::port_answers(port, std::time::Duration::from_secs(3)) {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "{id} runs, but its published port 127.0.0.1:{port} does not answer from Windows, so Caddy cannot reach it (stale port forward rules, or another WSL distro's FORWARD policy; run diagnostics)"
            ));
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

/// Whether an install or render error says the app was started but did not pass its health checks:
/// app-install.sh's probe ("did not answer on <path> within <n> seconds") or `windows_side_check`.
pub(crate) fn health_failed(error: &str) -> bool {
    error.contains(" did not answer on ") || error.contains("does not answer from Windows")
}

fn manifest(id: &str) -> Result<&'static Manifest, String> {
    catalog::get(id).ok_or_else(|| "unknown_app".into())
}

/// The definition an installed app is rendered from: its install record, or the catalog's entry
/// when it has no record. A newer or unreadable record is never replaced by the catalog's entry.
///
/// An installed app without a record (a repair or web-port re-render that runs before the start's
/// `records::backfill_all` reached it) is first frozen from the compose file it runs, so it is
/// never re-rendered from a newer catalog entry; the catalog's entry only when that read fails.
pub fn definition(paths: &Paths, id: &str) -> Result<Manifest, String> {
    definition_with(paths, id, &|i| records::read_installed_compose(paths, i))
}

/// `definition` with the reader of the installed compose file passed in, so it is tested without a distro.
fn definition_with(paths: &Paths, id: &str, read_compose: &records::ReadCompose) -> Result<Manifest, String> {
    match records::load(paths, id)? {
        Loaded::Known(r) => Ok(r.definition),
        Loaded::Newer { .. } => Err("record_newer".into()),
        Loaded::Legacy { .. } => Err("record_legacy".into()),
        Loaded::Missing => match backfill_now(paths, id, read_compose)? {
            Some(m) => Ok(m),
            None => manifest(id).cloned(),
        },
    }
}

/// The record of an installed app without one, made now from its compose file and the port its
/// `.env` holds (`records::backfill`). `None` when the app is not installed, the read fails, the
/// `.env` holds no port or the catalog lacks the app.
fn backfill_now(paths: &Paths, id: &str, read_compose: &records::ReadCompose) -> Result<Option<Manifest>, String> {
    if !State::try_load(paths).is_ok_and(|s| s.apps.iter().any(|a| a.id == id)) {
        return Ok(None);
    }
    let (compose, port) = match read_compose(id) {
        Ok((c, _)) if c.trim().is_empty() => {
            crate::log(paths, &format!("record backfill {id}: read failed: empty compose; using the catalog's entry"));
            return Ok(None);
        }
        Ok((_, port)) if !port.is_some_and(records::own_port) => {
            crate::log(paths, &format!("record backfill {id}: read failed: no port; using the catalog's entry"));
            return Ok(None);
        }
        Ok(read) => read,
        Err(e) => {
            crate::log(paths, &format!("record backfill {id}: read failed: {e}; using the catalog's entry"));
            return Ok(None);
        }
    };
    let Some(rec) = records::backfill(catalog::get(id), &compose, port) else { return Ok(None) };
    match records::save_backfilled(paths, &rec) {
        Ok(records::Backfilled::PortHeld(why)) => {
            crate::log(paths, &format!("record backfill {id}: read failed: {why}; using the catalog's entry"));
            Ok(None)
        }
        Ok(records::Backfilled::Written) => {
            crate::log(paths, &format!("record backfill {id}: record written {}", rec.revision.map_or("unknown".to_string(), |n| format!("revision {n}"))));
            Ok(Some(rec.definition))
        }
        // Written meanwhile (the start's backfill): that one counts.
        Ok(records::Backfilled::Existed) => match records::load(paths, id)? {
            Loaded::Known(r) => Ok(Some(r.definition)),
            Loaded::Newer { .. } => Err("record_newer".into()),
            Loaded::Legacy { .. } => Err("record_legacy".into()),
            Loaded::Missing => Ok(Some(rec.definition)),
        },
        Err(e) => {
            crate::log(paths, &format!("record backfill {id}: save failed: {e}"));
            Ok(Some(rec.definition))
        }
    }
}

/// What routing and health checks need of an installed app. A newer record still serves; a legacy
/// one does not (its layout is refused). Only a record knows the app's port: a missing one, or one
/// without a port, serves nothing (port 0 never reaches Caddy or the panel). An unreadable one
/// serves from its `definition` when its JSON still reads (`records::serve_lenient`), else what it
/// served last in this process: a read that fails a moment never drops the route (and restarts
/// Caddy and mDNS for it).
pub fn serve(paths: &Paths, id: &str) -> Option<Serve> {
    static LAST: std::sync::Mutex<Vec<(std::path::PathBuf, String, Serve)>> = std::sync::Mutex::new(Vec::new());
    let mut last = LAST.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let slot = |l: &(std::path::PathBuf, String, Serve)| l.0 == paths.home && l.1 == id;
    let got = match records::load(paths, id) {
        Ok(Loaded::Known(r)) => Some(Serve::from(&r.definition)),
        Ok(Loaded::Newer { serve, .. }) => Some(serve),
        Ok(Loaded::Legacy { .. } | Loaded::Missing) => None,
        Err(_) => return records::serve_lenient(paths, id).or_else(|| last.iter().find(|l| slot(l)).map(|l| l.2.clone())).filter(|s| s.port != 0),
    }
    .filter(|s| s.port != 0);
    last.retain(|l| !slot(l));
    if let Some(s) = &got {
        last.push((paths.home.clone(), id.to_string(), s.clone()));
    }
    got
}

fn installed(paths: &Paths, id: &str) -> Result<InstalledApp, String> {
    State::try_load(paths)?.apps.into_iter().find(|a| a.id == id).ok_or_else(|| "not_installed".into())
}

/// The definition `install` renders `id` from, and the record to save once it is up (`None`: keep
/// the record there is). A repair renders from the install record. An app removed with "keep data"
/// still has its record: the reinstall renders from it (the kept data belongs to that definition)
/// and keeps it, with its content folders; a `chosen` folder that differs from them is refused
/// (`install_kept_folder`), so the folder a user approved is never silently replaced. Otherwise a new install
/// renders from the catalog, with the `chosen` content folders (`new_record`) and a port Konak
/// assigns now (`port_for`; its lease is returned, to hold until the record is saved). A record a
/// newer Konak wrote (`record_newer`) or that cannot be read (`record_unreadable`) refuses the
/// install before anything runs.
fn install_definition(paths: &Paths, state: &State, id: &str, chosen: &BTreeMap<String, String>) -> Result<(Manifest, Option<records::InstallRecord>, Option<PortLease>), String> {
    if state.apps.iter().any(|a| a.id == id) {
        return Ok((definition(paths, id)?, None, None));
    }
    match records::load(paths, id)? {
        Loaded::Known(rec) => {
            let kept = records::content_folders(paths, &rec.definition, &rec.storage_paths);
            if chosen.iter().any(|(var, folder)| kept.get(var) != Some(folder)) {
                return Err("install_kept_folder".into());
            }
            // A kept folder that holds Windows or app secrets now (allowed before that rule) is never
            // mounted again: the way out is Start afresh.
            kept_folders_allowed(&kept)?;
            Ok((rec.definition, None, None))
        }
        Loaded::Newer { .. } => Err("record_newer".into()),
        Loaded::Legacy { .. } => Err("record_legacy".into()),
        Loaded::Missing => {
            let mut rec = new_record(paths, manifest(id)?, chosen)?;
            let lease = port_for(paths, id, None)?;
            rec.definition = rec.definition.with_port(lease.port);
            Ok((rec.definition.clone(), Some(rec), Some(lease)))
        }
    }
}

/// `Ok` when none of an app's kept content `folders` holds Windows or app secrets
/// (`records::sensitive_folder`): else `install_folder_sensitive: <folder>`, or
/// `folder_sensitive_unknown` when those folders cannot be found.
pub(crate) fn kept_folders_allowed(folders: &BTreeMap<String, String>) -> Result<(), String> {
    for folder in folders.values() {
        match records::sensitive_folder(folder) {
            Some(false) => {}
            Some(true) => return Err(format!("install_folder_sensitive: {folder}")),
            None => return Err("folder_sensitive_unknown".into()),
        }
    }
    Ok(())
}

/// What the user chose for a new install in the panel. The default is the install MCP and the
/// startup re-render ask for: default content folders, the first free name, backups unchanged.
#[derive(Deserialize, Default)]
#[serde(default)]
pub struct InstallChoices {
    /// Content storage variable -> the Windows folder chosen for it; an entry not named keeps its default.
    pub content: BTreeMap<String, String>,
    /// The app's name; `None` takes the first free one from its default name (`pick_name`).
    pub name: Option<String>,
    /// Whether the app's content folders are backed up (`settings.backup.include.content`) once it
    /// is installed: `Some(true)` adds the app, `Some(false)` takes it out (a removal leaves it
    /// there), `None` leaves the setting as it is.
    pub backup_content: Option<bool>,
}

/// Installs an app with the user's `choices`, or re-renders and restarts an installed one under its
/// current name (repair).
pub fn install(paths: &Paths, id: &str, choices: &InstallChoices) -> Result<Installed, String> {
    // `--stop` (a Konak update) and an uninstall wait for it instead of cutting it in the middle.
    let _marker = crate::backup::InstallMarker::new(paths);
    install_with(
        paths,
        id,
        choices,
        &|state, name, exact| if exact { take_name(paths, id, name) } else { pick_name(paths, state, id, name) },
        // The mounts are started, then written in as the app's user, before the containers start. A
        // definition without a port is refused first, as `run_install` does, before any unit changes.
        &|m, name, claimed, ports, folders| {
            port_of(m)?;
            write_mounts(paths, m, true, folders)?;
            probe_mounts(paths, m, folders, &|script, args| shell::distro_script(&paths.distro, script, args))?;
            render_app(paths, m, name, claimed, None, ports, true)
        },
        &|script, args| shell::distro_script(&paths.distro, script, args),
        &|m, h| run_hook(paths, m, h),
    )
}

/// Writes in each of app `$1`'s content mounts (`/mnt/konak/<id>/<var>`, vars `$4...`) as its user
/// (uid `$2`, gid `$3`, no other group): a folder with a random name (mktemp), and in it two new
/// files with random names that differ only in case, which must stay two; all removed again. A probe
/// folder a killed run left (`.konak-write-test-*`, never a link) is removed first. Nothing is made
/// through a link: the first file's name must not exist yet, the second's must not be a link, and
/// both are made relative to the new folder with noclobber. Exit 7 with `not writable: <var>`, or `no case: <var>` when only the two names
/// became one, for the first mount that fails. The Windows-side check runs with Konak's rights, the
/// mount writes with the distro user's, so a folder an elevated program made can pass the one and
/// fail the other. KONAK_MNT only exists so the script can be tested outside the distro.
pub(crate) const PROBE_SH: &str = r#"set -euo pipefail
id="$1" uid="$2" gid="$3"
shift 3
[[ "$id" =~ ^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$ ]] || { echo "bad app id: $id" >&2; exit 2; }
[[ "$uid" =~ ^[0-9]{1,9}$ && "$gid" =~ ^[0-9]{1,9}$ ]] || { echo "bad user: $uid:$gid" >&2; exit 2; }
for v in "$@"; do [[ "$v" =~ ^[a-z][a-z0-9_]*$ ]] || { echo "bad variable: $v" >&2; exit 2; }; done
for v in "$@"; do
  d="${KONAK_MNT:-/mnt/konak}/$id/$v"
  rc=0
  # coreutils' chroot into / only to switch user: setpriv is not in every Debian.
  chroot --userspec="$uid:$gid" --groups="$gid" / bash -c '
    set -eu
    cd -- "$1"
    for old in .konak-write-test-*; do
      if [ -d "$old" ] && [ ! -L "$old" ]; then rm -rf -- "$old" 2>/dev/null || true; fi
    done
    t=$(mktemp -d ./.konak-write-test-XXXXXX)
    trap "cd / && rm -rf -- \"$1/$t\"" EXIT
    cd -- "$t"
    n=$(od -An -N8 -tx1 /dev/urandom | tr -d " 
")
    set -o noclobber
    if [ -e "k$n" ] || [ -L "k$n" ]; then echo "k$n is there already" >&2; exit 1; fi
    : > "./k$n"
    if [ -L "K$n" ]; then echo "K$n is a link" >&2; exit 1; fi
    if [ ! -e "K$n" ]; then : > "./K$n"; fi
    [ "$(ls -A | wc -l)" -eq 2 ] || { echo "two names that differ only in case are one file in $1" >&2; exit 3; }
  ' probe "$d" </dev/null 2>&1 || rc=$?
  if [ "$rc" -eq 3 ]; then
    echo "no case: $v"
    exit 7
  elif [ "$rc" -ne 0 ]; then
    echo "not writable: $v"
    exit 7
  fi
done
echo writable
"#;

/// Runs `PROBE_SH` for definition `m`'s content mounts as its `runs_as` user, once they are
/// started and before its containers are: `install_folder_not_writable: <folder>` (`folders`, the
/// new install's, else its record's or the default) when the app could not write in one, and
/// `install_folder_no_case: <folder>` when it could but two names that differ only in case became one.
fn probe_mounts(paths: &Paths, m: &Manifest, folders: &BTreeMap<String, String>, run: &Run) -> Result<(), String> {
    let vars: Vec<String> = m.storage().iter().filter(|(_, s)| matches!(s, Storage::Content { .. })).map(|(v, _)| v.to_lowercase()).collect();
    let Some((uid, gid)) = m.runs_as().filter(|_| !vars.is_empty()) else { return Ok(()) };
    let (uid, gid) = (uid.to_string(), gid.to_string());
    let mut args = vec![m.id(), uid.as_str(), gid.as_str()];
    args.extend(vars.iter().map(String::as_str));
    let out = run(PROBE_SH, &args);
    crate::log(paths, &format!("install {}: write check of its content folders: {}", m.id(), Redactor::new(vec![]).apply(&tail(&out.text, 3))));
    if out.ok {
        return Ok(());
    }
    let failed = out.text.lines().map(str::trim).find_map(|l| {
        l.strip_prefix("not writable: ").map(|v| ("install_folder_not_writable", v)).or_else(|| l.strip_prefix("no case: ").map(|v| ("install_folder_no_case", v)))
    });
    let Some((code, var)) = failed.filter(|_| out.code == Some(7)) else { return Err(redacted(paths, &format!("install of {} failed: the write check of its folders failed: {}", m.id(), tail(&out.text, 4)))) };
    let mut shown = records::local_storage_paths(paths, m);
    shown.extend(folders.clone());
    let folder = shown.into_iter().find(|(v, _)| v.to_lowercase() == var).map(|(_, f)| f).unwrap_or_else(|| var.to_string());
    Err(format!("{code}: {folder}"))
}

/// Reserves `name` for app `id` when no other app or operation holds it (`reserve`) and no other
/// device on the LAN answers to it (`name_taken_on_lan`).
fn take_name(paths: &Paths, id: &str, name: &str) -> Result<(String, Reservation), String> {
    let r = reserve(paths, id, name)?;
    if !name_free_on_lan(paths, name)? {
        return Err("name_taken_on_lan".into());
    }
    Ok((name.to_string(), r))
}

/// The install wizard's check of a name for a new app: the local checks against every installed
/// app (`validate_name`), the names other operations hold, then the LAN (`name_free_on_lan`).
/// Nothing is reserved; the install takes the name again (`take_name`).
pub fn check_name(paths: &Paths, name: &str) -> Result<(), String> {
    validate_name(&State::try_load(paths)?, "", name)?;
    if reserved_by_other(&RESERVED.lock().unwrap_or_else(|e| e.into_inner()), "", name) {
        return Err("name_in_use".into());
    }
    if !name_free_on_lan(paths, name)? {
        return Err("name_taken_on_lan".into());
    }
    Ok(())
}

/// The install wizard's first name for a new app: the first of `base`, `base-2` ... `base-5` that
/// `check_name` accepts, like `pick_name` but with nothing reserved. `None` when all are taken or
/// a check fails for another reason (no LAN address): the wizard keeps the default name, and its
/// own check of it then says why.
pub fn suggest_name(paths: &Paths, base: &str) -> Option<String> {
    suggest_name_with(base, &|n| check_name(paths, n))
}

fn suggest_name_with(base: &str, check: &dyn Fn(&str) -> Result<(), String>) -> Option<String> {
    for i in 1..=5 {
        let name = if i == 1 { base.to_string() } else { format!("{base}-{i}") };
        match check(&name) {
            Ok(()) => return Some(name),
            Err(e) if matches!(e.as_str(), "name_in_use" | "name_taken_on_lan" | "name_reserved") => {}
            Err(_) => break,
        }
    }
    None
}

/// Reserves a name: with `exact`, that one (`take_name`), else the first free one from a base
/// (`pick_name`); both ask the LAN.
type PickName<'a> = dyn Fn(&State, &str, bool) -> Result<(String, Reservation), String> + 'a;
/// Writes the mount units and renders and starts an app: definition, name, claimed, web ports, the
/// content folders of a new install (`write_mounts`, `render_app`).
type Render<'a> = dyn Fn(&Manifest, &str, bool, WebPorts, &BTreeMap<String, String>) -> Result<(), String> + 'a;
/// Runs a script in the distro with its arguments (`shell::distro_script`).
type Run<'a> = dyn Fn(&str, &[&str]) -> shell::Out + 'a;
/// Runs a definition hook for an app that is up (`run_hook`).
type Hook<'a> = dyn Fn(&Manifest, &str) -> Result<String, String> + 'a;

/// `install` with the name pick (a LAN check), the render and the distro script runner passed in,
/// so it is tested without a network or a distro.
///
/// A new install first makes the app's subvolume and cache folder (`storage.sh app-create`); a
/// repair keeps them. When a new install fails, what it made goes again: everything (containers,
/// volumes, mount units, subvolume, cache) for a fresh app; for an app removed with its data kept,
/// only what the reinstall started, so the kept data stays. A failed repair changes nothing.
/// Windows folders are never deleted, except a content folder this new install made that is
/// still empty once its cleanup worked.
///
/// `choices` apply to a new install: its content folders (`new_record`; a reinstall over kept
/// data keeps the record's), its name (checked like a rename, never another one) and whether its
/// content goes in backups, saved only once the install succeeded.
///
/// A repair brings a stopped app up like `start`: a pending `after_state_rewind` runs then
/// (`start_with_pending_rewind`).
fn install_with(paths: &Paths, id: &str, choices: &InstallChoices, pick: &PickName, render: &Render, run: &Run, hook: &Hook) -> Result<Installed, String> {
    // The running restore brings this app (or its files) back: its turn would find it installed, and
    // its files would land in a folder the installed app does not use.
    if crate::restore::restoring_app(paths, id) {
        return Err("restore_running_for_app".into());
    }
    refuse_unfinished(paths, id)?;
    let state = State::try_load(paths)?;
    let (m, new_record, _port) = install_definition(paths, &state, id, &choices.content)?;
    let m = &m;
    // Held until this function returns: past the record's save, or the failure's cleanup (the port too).
    let _claim = new_record.as_ref().map(|rec| claim_folders(paths, m, &choices.content, rec)).transpose()?;
    let (name, claimed, reservation) = match state.apps.iter().find(|a| a.id == id) {
        Some(a) => (a.name.clone(), a.claimed, None),
        None => {
            let (name, r) = match choices.name.as_deref() {
                Some(chosen) => {
                    validate_name(&state, id, chosen)?;
                    pick(&state, chosen, true)?
                }
                None => pick(&state, m.default_name(), false)?,
            };
            (name, false, Some(r))
        }
    };
    let repair = reservation.is_none();
    // Whether this install made the app's subvolume (app-create says `created`); only then may its
    // failure delete it.
    let mut made_subvolume = false;
    if !repair {
        let out = run(crate::installer::STORAGE_SH, &["app-create", id]);
        crate::log(paths, &format!("install {id}: app storage: {}", redacted(paths, &tail(&out.text, 2))));
        if let Some(code) = store_code(&out) {
            return Err(code.into());
        }
        if !out.ok {
            return Err(redacted(paths, &format!("install of {id} failed: its app storage could not be made: {}", tail(&out.text, 4))));
        }
        made_subvolume = out.text.lines().map(str::trim).any(|l| l == "created");
    }
    // A new install's content folders, and those of them this install is about to make.
    let folders = new_record.as_ref().map(|r| r.storage_paths.clone()).unwrap_or_default();
    // Each missing content folder and the missing folders above it, deepest first.
    let mut absent: Vec<std::path::PathBuf> = folders.values().flat_map(|f| std::path::Path::new(f).ancestors().take_while(|a| !a.exists()).map(std::path::Path::to_path_buf).collect::<Vec<_>>()).collect();
    absent.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    absent.dedup();
    let rendered = match state.apps.iter().find(|a| a.id == id) {
        Some(a) => start_with_pending_rewind(paths, a, &|m| render(m, &name, claimed, render_ports(paths)?, &folders), hook)
            .and_then(|pending| if pending { Ok(()) } else { render(m, &name, claimed, render_ports(paths)?, &folders) }),
        // Freeze the definition once the app is up, before it is listed as installed.
        // A reinstall over kept data runs the hook a removal kept for it, once the app is up.
        None => render(m, &name, claimed, render_ports(paths)?, &folders)
            .and_then(|()| new_record.as_ref().map_or(Ok(()), |rec| records::save(paths, rec)))
            .and_then(|()| if State::load(paths).rewind.iter().any(|r| r == id) { run_pending_rewind(paths, m, hook) } else { Ok(()) }),
    };
    if let Err(e) = rendered {
        if !repair {
            // The containers may already run, holding the port and RAM, while the panel shows the app
            // as not installed. A fresh app (no record, subvolume made just now) loses what this
            // install made; a subvolume that was there before (kept data, a leftover) stays.
            let fresh = new_record.is_some() && made_subvolume;
            match run_remove_steps(paths, id, fresh, run, "failed install cleanup") {
                Ok(()) => {
                    crate::log(paths, &format!("install of {id} failed; {}", if fresh { "what it made is removed" } else { "containers removed, kept data stays" }));
                    // Only an empty one goes (`remove_dir` refuses any other): files put there stay.
                    // Deepest first, so a parent it made is empty once its child went.
                    for f in &absent {
                        if std::fs::remove_dir(f).is_ok() {
                            crate::log(paths, &format!("install of {id} failed; the empty folder it made is removed: {}", f.display()));
                        }
                    }
                }
                Err(c) => crate::log(paths, &format!("install of {id} failed, and so did its cleanup: {c}")),
            }
        }
        return Err(e);
    }
    let mut result = None;
    update_state(paths, |s| {
        s.rerender.retain(|r| r != id);
        result = match s.apps.iter_mut().find(|a| a.id == id) {
            // `up -d` has started it, so a repaired app is no longer stopped.
            Some(a) => {
                a.stopped = false;
                Some(a.clone())
            }
            // Removed while it was being repaired: a repair never brings an app back.
            None if repair => None,
            None => {
                // New apps stay off the LAN until the user has created the admin account (`claim`).
                let a = InstalledApp { id: id.into(), name: name.clone(), installed_unix: now(), claimed: false, stopped: false, last_update: None, skipped_revision: None };
                s.apps.push(a.clone());
                Some(a)
            }
        };
    })?;
    let app = result.ok_or_else(|| "not_installed".to_string())?;
    let mut note = None;
    // A repair never applies it: the choice is the wizard's, for a new install.
    if let Some(on) = choices.backup_content.filter(|_| !repair) {
        // The app is installed now: a settings file that cannot be saved does not undo that.
        // Under the save lock: a panel save meanwhile is never undone (the lists are deduplicated).
        // Content is backed up only with its app: a selection of apps (empty = all) gets this one too.
        // Taken out, only its content goes: the app's settings and databases stay as they were.
        let include = |s: &mut crate::settings::Settings| {
            if on {
                s.backup.include.content.push(id.to_string());
                if !s.backup.include.apps.is_empty() {
                    s.backup.include.apps.push(id.to_string());
                }
            } else {
                s.backup.include.content.retain(|c| c != id);
            }
        };
        // Written only when the choice changes them, and never over a file that cannot be read
        // (saving would put the defaults in place of the user's settings).
        let current = crate::settings::load(paths).backup.include;
        let mut changed = crate::settings::Settings::default();
        changed.backup.include = current.clone();
        include(&mut changed);
        let differs = |a: &[String], b: &[String]| a.iter().collect::<std::collections::BTreeSet<_>>() != b.iter().collect();
        if differs(&changed.backup.include.content, &current.content) || differs(&changed.backup.include.apps, &current.apps) {
            if let Err(e) = crate::settings::readable(paths).and_then(|()| crate::settings::update(paths, include).map(|_| ())) {
                crate::log(paths, &format!("install {id}: its backup choice for its content folders was not saved: {e}"));
                note = Some("install_backup_choice_not_saved".to_string());
            }
        }
    }
    if !repair && m.claim_at_install() {
        // The same claim as the panel's, with its LAN name check; when it fails the app stays
        // unclaimed and the panel offers the claim again.
        match claim(paths, id) {
            Ok(()) => return installed(paths, id).map(|app| Installed { app, note }),
            Err(e) => crate::log(paths, &format!("install {id}: claim at install failed, left unclaimed: {e}")),
        }
    }
    Ok(Installed { app, note })
}

/// What an install did: the app as listed, and a note when part of the user's choices was not
/// applied (`install_backup_choice_not_saved`: the app is installed, its backup choice is not).
#[derive(Debug, PartialEq)]
pub struct Installed {
    pub app: InstalledApp,
    pub note: Option<String>,
}

/// `update_unfinished` while an update or Undo of the app did not finish (`update-inflight.json`
/// names it): its recovery at the next start puts the pre-update copy back, which would overwrite
/// a fresh install or a repair. Removing the app cancels that recovery instead (`remove`).
/// `restore_unfinished` while a restore of the app did not finish (`restore-inflight.json` names
/// it; its rollback failed): the next start's rollback would replace whatever the app wrote
/// meanwhile. Panel and MCP both come through here (install, start, stop, restart, rename, claim).
fn refuse_unfinished(paths: &Paths, id: &str) -> Result<(), String> {
    // An update at its commit whose record could not be saved at start is finished first, when
    // the save works now (`retry_commit`).
    if crate::update::inflight_app(paths).as_deref() == Some(id) && !crate::update::retry_commit(paths, id) {
        return Err("update_unfinished".into());
    }
    if crate::restore::inflight_app(paths).as_deref() == Some(id) {
        return Err("restore_unfinished".into());
    }
    Ok(())
}

/// Removes the app's containers (`remove_steps`); `delete_data` also deletes its data in the distro.
/// Windows folders (content and libraries) are never deleted. An update or Undo of the app that did not finish is cancelled
/// once it is removed with its data (`update::cancel_for_removal`): the way out when its recovery
/// keeps failing. Keeping the data is refused meanwhile (`remove_update_unfinished`).
/// The caller resumes its route.
pub fn remove(paths: &Paths, id: &str, delete_data: bool) -> Result<(), String> {
    remove_with(paths, id, delete_data, &|script, args| shell::distro_script(&paths.distro, script, args))
}

/// The scripts that remove app `id`, in order, with their arguments. Keep data: the containers go,
/// the mount units are disabled (kept on disk) and the cache (rebuildable) is deleted; the
/// subvolume stays. Delete data:
/// containers and volumes go, the mount units are removed (unmounted first), then the subvolume,
/// its snapshots and the cache (`app-delete`). Neither deletes anything in a Windows folder.
pub(crate) fn remove_steps(id: &str, delete_data: bool) -> Vec<(&'static str, Vec<String>)> {
    let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let storage = crate::installer::STORAGE_SH;
    if delete_data {
        vec![(REMOVE_SH, args(&[id, "--delete-data"])), (storage, args(&["mounts-remove", id])), (storage, args(&["app-delete", id]))]
    } else {
        vec![(REMOVE_SH, args(&[id, "keep"])), (storage, args(&["mounts-disable", id])), (storage, args(&["cache-delete", id]))]
    }
}

/// Runs `remove_steps`; the first that fails stops the rest (no subvolume is deleted while its
/// mount units could not be removed) and is the error.
fn run_remove_steps(paths: &Paths, id: &str, delete_data: bool, run: &Run, what: &str) -> Result<(), String> {
    for (script, args) in remove_steps(id, delete_data) {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = run(script, &args);
        crate::log(paths, &format!("{what} {id} ({}): {}", args.join(" "), redacted(paths, &tail(&out.text, 2))));
        if let Some(code) = store_code(&out) {
            return Err(code.into());
        }
        if !out.ok {
            return Err(redacted(paths, &format!("{what} of {id} failed: {}", tail(&out.text, 6))));
        }
    }
    Ok(())
}

/// `remove` with the distro script runner passed in, so it is tested without a distro.
pub(crate) fn remove_with(paths: &Paths, id: &str, delete_data: bool, run: &Run) -> Result<(), String> {
    if catalog::get(id).is_none() && !State::try_load(paths)?.apps.iter().any(|a| a.id == id) {
        return Err("unknown_app".into());
    }
    // An update or Undo of the app did not finish: its state may be half migrated (or missing, when
    // Konak ended inside the revert) and its only good copy is the snapshot the cancel would leave
    // to the prune. The way out is the rollback at the next start, or a removal with the data.
    if !delete_data && crate::update::inflight_app(paths).as_deref() == Some(id) {
        return Err("remove_update_unfinished".into());
    }
    run_remove_steps(paths, id, delete_data, run, "remove")?;
    update_state(paths, |s| {
        s.apps.retain(|a| a.id != id);
        s.rerender.retain(|r| r != id);
        // A pending `after_state_rewind` belongs to the data: kept with it for the reinstall.
        if delete_data {
            s.rewind.retain(|r| r != id);
        }
    })?;
    crate::update::cancel_for_removal(paths, id);
    // "Keep data" keeps the record too: the kept data belongs to that definition, and a reinstall
    // renders from it (`install_definition`). With the data the record goes.
    // The containers and the state are gone: a record file that cannot be deleted is only logged,
    // so the app does not stay half removed in the panel's eyes.
    if delete_data {
        crate::restore::cancel_for_removal(paths, id);
        if let Err(e) = records::remove(paths, id) {
            crate::log(paths, &format!("remove {id}: the install record was not deleted: {e}"));
        }
    }
    Ok(())
}

/// "Start afresh": deletes what Konak kept of app `id`, removed earlier with its data kept, so the
/// next install is a new one with the default folders. It runs the delete-data removal steps
/// (`remove_steps`: containers and volumes, mount units, the subvolume with its snapshots and
/// leftovers, the cache), then deletes the pending rewind, the app's backup-include entries and,
/// last, the install record. Windows folders are never touched: every script gets the app id only.
/// Refused for an installed app (`forget_installed`), while an update or a restore of it did not
/// finish or a marker of one cannot be read (`forget_pending`: its recovery at the next start works
/// on that data), and when settings.json cannot be read or saved (`forget_settings_failed: <why>`).
/// A failed step stops the rest and keeps the record, so the user can try again.
pub fn forget_kept(paths: &Paths, id: &str) -> Result<(), String> {
    // A run like a backup, a restore or an update: never at the same time as one of them (a restore
    // fixes where a kept app's files go from its record at its start).
    let _guard = crate::backup::Guard::acquire("forget").map_err(|_| forget_refusal(crate::backup::running_op().as_deref()).to_string())?;
    forget_kept_with(paths, id, &|script, args| shell::distro_script(&paths.distro, script, args))
}

/// Why Start afresh is refused while `op` holds the run guard: Konak's own upkeep
/// (`backup_housekeeping`), else a backup, restore or update (`forget_run_running`).
fn forget_refusal(op: Option<&str>) -> &'static str {
    if op == Some(crate::backup::RECOVER_OP) {
        "backup_housekeeping"
    } else {
        "forget_run_running"
    }
}

/// An app removed with its data kept, for the panel's "Start afresh".
#[derive(Serialize, Debug, PartialEq)]
pub struct KeptApp {
    pub id: String,
    /// Its content folders in Windows, which stay; empty when its record cannot be read.
    pub folders: Vec<String>,
    /// Those of `folders` that a new install suggests again (they are its default), with the earlier
    /// files still in them.
    pub default_folders: Vec<String>,
}

/// Every app that is not installed but has an install record (removed with its data kept).
pub fn kept_apps(paths: &Paths) -> Vec<KeptApp> {
    let installed: Vec<String> = State::load(paths).apps.into_iter().map(|a| a.id).collect();
    let Ok(dir) = std::fs::read_dir(paths.records_dir()) else { return vec![] };
    let mut kept: Vec<KeptApp> = dir
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.strip_suffix(".json").map(String::from))
        .filter(|id| catalog::valid_label(id) && !installed.contains(id))
        .map(|id| {
            let (folders, default_folders) = match records::load(paths, &id) {
                Ok(Loaded::Known(r)) => {
                    let kept = records::content_folders(paths, &r.definition, &r.storage_paths);
                    // A new install suggests the catalog's defaults (`wizard_folders`).
                    let fresh = records::content_folders(paths, catalog::get(&id).unwrap_or(&r.definition), &BTreeMap::new());
                    let again = kept.iter().filter(|(var, f)| fresh.get(*var) == Some(*f)).map(|(_, f)| f.clone()).collect();
                    (kept.into_values().collect(), again)
                }
                _ => (vec![], vec![]),
            };
            KeptApp { id, folders, default_folders }
        })
        .collect();
    kept.sort_by(|a, b| a.id.cmp(&b.id));
    kept
}

/// `forget_kept` with the distro script runner passed in, so it is tested without a distro.
pub(crate) fn forget_kept_with(paths: &Paths, id: &str, run: &Run) -> Result<(), String> {
    let has_record = catalog::valid_label(id) && paths.records_dir().join(format!("{id}.json")).exists();
    if !catalog::valid_label(id) || (catalog::get(id).is_none() && !has_record) {
        return Err("unknown_app".into());
    }
    if State::try_load(paths)?.apps.iter().any(|a| a.id == id) {
        return Err("forget_installed".into());
    }
    // A marker that cannot be read may name this app: refused too (fail closed).
    let pending = |marker: &str, app: Option<String>| app.as_deref() == Some(id) || (app.is_none() && paths.home.join(marker).exists());
    if pending("update-inflight.json", crate::update::inflight_app(paths)) || pending("restore-inflight.json", crate::restore::inflight_app(paths)) {
        return Err("forget_pending".into());
    }
    // The confirmation says the backup choices go: settings that cannot be read refuse before
    // anything is deleted, and one that cannot be saved fails the run while the record stays (retryable).
    let settings_failed = |e: String| format!("forget_settings_failed: {e}");
    crate::settings::readable(paths).map_err(settings_failed)?;
    run_remove_steps(paths, id, true, run, "forget")?;
    update_state(paths, |s| {
        s.rewind.retain(|r| r != id);
        s.rerender.retain(|r| r != id);
    })?;
    // An app selection is never emptied by this (empty means every app).
    let include = |s: &mut crate::settings::Settings| {
        s.backup.include.content.retain(|c| c != id);
        if s.backup.include.apps.iter().any(|a| a != id) {
            s.backup.include.apps.retain(|a| a != id);
        }
    };
    let current = crate::settings::load(paths).backup.include;
    if current.content.iter().chain(&current.apps).any(|a| a == id) {
        crate::settings::readable(paths).and_then(|()| crate::settings::update(paths, include)).map_err(settings_failed)?;
    }
    records::remove(paths, id)
}

/// Renames an installed app: local checks, LAN conflict check, then re-renders its env (and runs the
/// manifest's `post_rename` hook). On failure the old name is rendered back.
pub fn rename(paths: &Paths, id: &str, new_name: &str) -> Result<(), String> {
    refuse_unfinished(paths, id)?;
    let m = &definition(paths, id)?;
    let app = installed(paths, id)?;
    validate_name(&State::try_load(paths)?, id, new_name)?;
    if app.name == new_name {
        return Ok(());
    }
    let _reservation = reserve(paths, id, new_name)?;
    if !name_free_on_lan(paths, new_name)? {
        return Err("name_taken_on_lan".into());
    }
    let ports = render_ports(paths)?;
    if let Err(e) = run_install(paths, m, new_name, app.claimed, m.hook(Moment::AfterRename), ports, true) {
        if let Err(back) = run_install(paths, m, &app.name, app.claimed, m.hook(Moment::AfterRename), ports, true) {
            // The containers may still carry the new name: render the saved one again at next start.
            crate::log(paths, &format!("rename of {id}: restoring {} failed: {back}", app.name));
            let _ = update_state(paths, |s| {
                if !s.rerender.iter().any(|r| r == id) {
                    s.rerender.push(id.to_string());
                }
            });
            return Err(format!("{e} (could not restore the old name)"));
        }
        return Err(e);
    }
    update_state(paths, |s| {
        if let Some(a) = s.apps.iter_mut().find(|a| a.id == id) {
            a.name = new_name.to_string();
            // The re-render (`up -d`) has started it.
            a.stopped = false;
        }
    })?;
    Ok(())
}

/// Marks an app as claimed (its admin account exists), which gives it its `.local` name and Caddy
/// route at the supervisor's next tick. The app is first re-rendered with its `claimed_env` (e.g.
/// registration closed) and is marked claimed only when that succeeds, so it never reaches the LAN
/// with its pre-claim settings.
///
/// A web-port switch during the render (which can take minutes) re-renders only claimed apps, so it
/// skips this one; the claim then renders it again for the ports Caddy serves on by now. The same for a
/// LAN IP change.
pub fn claim(paths: &Paths, id: &str) -> Result<(), String> {
    refuse_unfinished(paths, id)?;
    let m = &definition(paths, id)?;
    let app = installed(paths, id)?;
    // The first render runs no hook; a follow-up for new ports is a re-render like a port switch's.
    claim_with(paths, id, &|ports, again| run_install(paths, m, &app.name, true, if again { m.hook(Moment::AfterRename) } else { None }, ports, true))
}

/// `claim` with the render passed in (`again` is false for the first render), so the port-switch
/// handling can be tested without a distro.
fn claim_with(paths: &Paths, id: &str, render: &dyn Fn(WebPorts, bool) -> Result<(), String>) -> Result<(), String> {
    let ports = render_ports(paths)?;
    let lan_ip = crate::services::render_lan_ip(paths)?;
    render(ports, false)?;
    update_state(paths, |s| {
        if let Some(a) = s.apps.iter_mut().find(|a| a.id == id) {
            a.claimed = true;
            // The re-render (`up -d`) has started it.
            a.stopped = false;
        }
    })?;
    // A port or LAN IP change during the render: the supervisor's re-render for it skipped this app,
    // still unclaimed then, and may record the new value after this point. The claim renders it again
    // itself, so the app ends with the values of now whatever that run records.
    let (now, lan_now) = match (render_ports(paths), crate::services::render_lan_ip(paths)) {
        (Ok(now), Ok(lan_now)) if now == ports && lan_now == lan_ip => return Ok(()),
        (Ok(now), Ok(lan_now)) => (now, lan_now),
        (Err(e), _) | (_, Err(e)) => return claim_follow_up_failed(paths, id, ports, &e),
    };
    if now != ports {
        crate::log(paths, &format!("claim of {id}: the web ports changed to {}/{} during the render; rendering it again", now.http, now.https));
    }
    if lan_now != lan_ip {
        crate::log(paths, &format!("claim of {id}: the LAN IP changed during the render; rendering it again"));
        if let Err(e) = update_state(paths, |s| s.rendered_lan_ip = None) {
            crate::log(paths, &format!("claim of {id}: the LAN IP record was not cleared: {e}"));
        }
    }
    match render(now, true) {
        Ok(()) => Ok(()),
        Err(e) => {
            // A run that left this app out may have recorded the new IP meanwhile: clear it again, so
            // the supervisor renders the app at its next tick.
            if lan_now != lan_ip {
                if let Err(e) = update_state(paths, |s| s.rendered_lan_ip = None) {
                    crate::log(paths, &format!("claim of {id}: the LAN IP record was not cleared: {e}"));
                }
            }
            claim_follow_up_failed(paths, id, ports, &e)
        }
    }
}

/// The claim stands (the app answers, with its claimed settings), but carries the settings of
/// `rendered_for`. Recording those ports as the apps' rendered ports makes the supervisor re-render
/// every claimed app, this one included, and retry that until it succeeds.
fn claim_follow_up_failed(paths: &Paths, id: &str, rendered_for: WebPorts, e: &str) -> Result<(), String> {
    crate::log(paths, &format!("claim of {id}: rendered for ports {}/{}, the supervisor re-renders it: {e}", rendered_for.http, rendered_for.https));
    update_state(paths, |s| s.rendered_ports = rendered_for)
}

/// Re-renders every claimed app for the web ports Caddy now serves on, so the settings that embed
/// the app's own address (Nextcloud's OVERWRITEHOST and OVERWRITECLIURL, Vaultwarden's DOMAIN,
/// Forgejo's ROOT_URL) carry the port on the fallback and drop it on 80/443. The same render as a
/// rename, `post_rename` hook included: a running app's changed containers are recreated. A stopped
/// app only gets its files rewritten and stays stopped; `start` brings it up with them.
///
/// Idempotent: nothing happens when the apps were last rendered for `ports`, and `ports` is
/// recorded only once every app succeeded, so a failure is retried as a whole. Unclaimed apps are
/// left alone; `claim` renders them for the ports of that moment. `on_app` hears each app's result.
pub fn rerender_for_ports(paths: &Paths, ports: WebPorts, on_app: &dyn Fn(&str, &Result<(), String>)) -> Result<(), String> {
    rerender_for_ports_with(
        paths,
        ports,
        on_app,
        &|i| records::read_installed_compose(paths, i),
        &|m, a, ports| run_install(paths, m, &a.name, true, m.hook(Moment::AfterRename), ports, !a.stopped),
    )
}

/// `rerender_for_ports` with the reader of an installed compose file and the render of one app passed
/// in, so it is tested without a distro.
fn rerender_for_ports_with(
    paths: &Paths,
    ports: WebPorts,
    on_app: &dyn Fn(&str, &Result<(), String>),
    read_compose: &records::ReadCompose,
    render: &dyn Fn(&Manifest, &InstalledApp, WebPorts) -> Result<(), String>,
) -> Result<(), String> {
    let state = State::try_load(paths)?;
    if state.rendered_ports == ports {
        return Ok(());
    }
    rerender_claimed(paths, &state, on_app, read_compose, &|_| true, &|m, a| render(m, a, ports), &|s| s.rendered_ports = ports)
}

/// Re-renders for a new LAN IP the claimed apps whose settings carry their LAN address
/// (`uses_lan_url`), the way `rerender_for_ports` re-renders for new web ports: the render reads the
/// IP from the supervisor's heartbeat (`services::render_lan_ip`), which holds `ip` by then. Idempotent;
/// `ip` is recorded only once every such app succeeded.
pub fn rerender_for_lan_ip(paths: &Paths, ip: &str, on_app: &dyn Fn(&str, &Result<(), String>)) -> Result<(), String> {
    rerender_for_lan_ip_with(paths, ip, on_app, &|i| records::read_installed_compose(paths, i), &|m, a| {
        run_install(paths, m, &a.name, true, m.hook(Moment::AfterRename), render_ports(paths)?, !a.stopped)
    })
}

/// `rerender_for_lan_ip` with the reader of an installed compose file and the render of one app
/// passed in, so it is tested without a distro.
fn rerender_for_lan_ip_with(
    paths: &Paths,
    ip: &str,
    on_app: &dyn Fn(&str, &Result<(), String>),
    read_compose: &records::ReadCompose,
    render: &dyn Fn(&Manifest, &InstalledApp) -> Result<(), String>,
) -> Result<(), String> {
    let state = State::try_load(paths)?;
    if state.rendered_lan_ip.as_deref() == Some(ip) {
        return Ok(());
    }
    // Recorded only while the PC still has `ip`: a render after it dropped wrote another address (or
    // none), and the record clears for the next run (`note_lan_ip_rendered`).
    let record = |s: &mut State| match crate::services::render_lan_ip(paths) {
        Ok(Some(now)) if now == ip => s.rendered_lan_ip = Some(ip.to_string()),
        _ => crate::log(paths, &format!("re-render for LAN IP {ip}: the LAN IP changed meanwhile; not recorded")),
    };
    rerender_claimed(paths, &state, on_app, read_compose, &uses_lan_url, render, &record)
}

/// The claimed apps whose definition reads `${KONAK_LAN_URL}`: the ones a LAN IP re-render renders,
/// marked busy meanwhile. An app whose definition cannot be read is listed, so it is held while the
/// re-render tries it.
pub fn lan_url_users(paths: &Paths, state: &State) -> Vec<String> {
    state.apps.iter().filter(|a| a.claimed && definition(paths, &a.id).map_or(true, |m| uses_lan_url(&m))).map(|a| a.id.clone()).collect()
}

/// Renders the claimed apps `wanted` picks with `render` and, once every one succeeded, `record`s
/// what they were rendered for; a failure leaves it unrecorded, so the supervisor retries the whole.
fn rerender_claimed(
    paths: &Paths,
    state: &State,
    on_app: &dyn Fn(&str, &Result<(), String>),
    read_compose: &records::ReadCompose,
    wanted: &dyn Fn(&Manifest) -> bool,
    render: &dyn Fn(&Manifest, &InstalledApp) -> Result<(), String>,
    record: &dyn Fn(&mut State),
) -> Result<(), String> {
    let mut failed = vec![];
    // An app an update holds (or left half done) is not rendered from its record meanwhile: listed
    // in `rerender` instead, and rendered when the update's route resumes (`rerender_postponed`),
    // or repaired at the next start. The other apps go on.
    let updating = crate::update::inflight_app(paths);
    let mut postponed = None;
    for a in state.apps.iter().filter(|a| a.claimed) {
        if updating.as_deref() == Some(a.id.as_str()) {
            // An app the run does not render (one that does not use the LAN IP) needs no postponing.
            if definition_with(paths, &a.id, read_compose).is_ok_and(|m| !wanted(&m)) {
                continue;
            }
            crate::log(paths, &format!("re-render of {} postponed: an update of it did not finish", a.id));
            postponed = Some(a.id.clone());
            continue;
        }
        let m = match definition_with(paths, &a.id, read_compose) {
            Ok(m) => m,
            // A record that cannot be read may be a passing fault: the supervisor retries it.
            Err(e) if e == "record_unreadable" => {
                crate::log(paths, &format!("re-render of {} failed: {e}", a.id));
                failed.push(format!("re-render of {} failed: {e}", a.id));
                continue;
            }
            // A newer record is left to a newer Konak; there is nothing to retry.
            Err(e) => {
                crate::log(paths, &format!("re-render of {} skipped: {e}", a.id));
                continue;
            }
        };
        if !wanted(&m) {
            continue;
        }
        let result = render(&m, a);
        on_app(&a.id, &result);
        if let Err(e) = result {
            failed.push(e);
        }
    }
    if !failed.is_empty() {
        return Err(failed.join("; "));
    }
    update_state(paths, |s| {
        record(s);
        if let Some(id) = postponed.filter(|id| !s.rerender.contains(id)) {
            s.rerender.push(id);
        }
    })
}

/// Renders an app a web-port re-render postponed (listed in `rerender` by `rerender_for_ports`
/// while an update held it) for the ports of now; called when that update's route resumes. A
/// failure is logged and the app stays listed, so the next start repairs it.
pub fn rerender_postponed(paths: &Paths, id: &str) {
    rerender_postponed_with(paths, id, &|m, a| run_install(paths, m, &a.name, a.claimed, m.hook(Moment::AfterRename), render_ports(paths)?, !a.stopped))
}

/// `rerender_postponed` with the render of the app passed in, so it is tested without a distro.
fn rerender_postponed_with(paths: &Paths, id: &str, render: &dyn Fn(&Manifest, &InstalledApp) -> Result<(), String>) {
    let state = State::load(paths);
    let Some(a) = state.apps.iter().find(|a| a.id == id).filter(|_| state.rerender.iter().any(|r| r == id)) else { return };
    match definition(paths, id).and_then(|m| render(&m, a)) {
        Ok(()) => match update_state(paths, |s| s.rerender.retain(|r| r != id)) {
            Ok(()) => crate::log(paths, &format!("re-render of {id} for the web ports done")),
            Err(e) => crate::log(paths, &format!("re-render of {id} done, but it stays listed for the next start: {e}")),
        },
        Err(e) => crate::log(paths, &format!("re-render of {id} failed, repaired at the next start: {}", redacted(paths, &e))),
    }
}

/// Runs a docker-compose command for an installed app in its directory.
pub(crate) fn compose(paths: &Paths, id: &str, args: &str) -> shell::Out {
    shell::distro_script(&paths.distro, &compose_script(args), &[id])
}

/// The script behind `compose`: only the compose.yml Konak rendered (`-f`), never a compose.yaml or
/// compose.override.yml next to it, nor a file the environment names.
pub(crate) fn compose_script(args: &str) -> String {
    format!("set -e\ncd /var/lib/konak/apps/\"$1\"\nexport DOCKER_HOST=unix:///run/podman/podman.sock\nunset COMPOSE_FILE COMPOSE_PATH_SEPARATOR\ndocker-compose -f compose.yml -p \"$1\" {args}\n")
}

fn set_stopped(paths: &Paths, id: &str, stopped: bool) -> Result<(), String> {
    update_state(paths, |s| {
        if let Some(a) = s.apps.iter_mut().find(|a| a.id == id) {
            a.stopped = stopped;
        }
    })
}

/// Stops an app so that it stays stopped. Its containers are removed (`down`; data, volumes and the
/// rendered files are kept): konak-boot.service starts every container with a restart policy at each
/// boot of the distro, and Podman does not remember a manual stop across boots, so a container that
/// is merely stopped would come back after a distro restart or a reboot. With none left there is
/// nothing to start, and this needs no change to the boot unit already written into existing distros.
pub fn stop(paths: &Paths, id: &str) -> Result<(), String> {
    // Another app's update may be running this app's recovery outside the busy set.
    refuse_unfinished(paths, id)?;
    installed(paths, id)?;
    let out = shell::distro_script(&paths.distro, REMOVE_SH, &[id, "keep"]);
    crate::log(paths, &format!("stop {id}: {}", redacted(paths, &tail(&out.text, 2))));
    if !out.ok {
        return Err(redacted(paths, &format!("stop of {id} failed: {}", tail(&out.text, 6))));
    }
    set_stopped(paths, id, true)
}

/// Starts app `id`'s mount units (`storage.sh mounts-start`), so its containers never start on
/// empty mount points: `storage_folder_missing: <folder>` when a Windows folder is missing.
/// Its mounts up, konak-boot's reason for skipping the app is void (storage.sh removes it too).
pub(crate) fn mounts_start(paths: &Paths, id: &str) -> Result<(), String> {
    mounts_result(&shell::distro_script(&paths.distro, crate::installer::STORAGE_SH, &["mounts-start", id])).inspect(|()| clear_boot_skipped(id))
}

/// The apps konak-boot skipped at the distro's last boot, as `list` last read them: the supervisor
/// leaves their routes out (nothing answers there) until their mounts start.
static BOOT_SKIPPED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

pub(crate) fn note_boot_skipped(ids: &[String]) {
    *BOOT_SKIPPED.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = ids.to_vec();
}

pub(crate) fn clear_boot_skipped(id: &str) {
    BOOT_SKIPPED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).retain(|s| s != id);
}

pub(crate) fn boot_skipped(id: &str) -> bool {
    BOOT_SKIPPED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().any(|s| s == id)
}

/// The name of a snapshot of an app's state: `<kind>-<unix>` (`update` or `backup`).
pub(crate) fn snapshot_name(kind: &str, unix: u64) -> String {
    format!("{kind}-{unix}")
}

/// storage.sh's answer to a snapshot command: exit 5 is the store not mounted, exit 9 (with its
/// line) the store mounted read-only, any other failure is the script's own message.
fn snapshot_result(what: &str, out: &shell::Out) -> Result<(), String> {
    match out.code {
        _ if out.ok => Ok(()),
        Some(5) => Err("storage_not_ready".into()),
        Some(9) if out.text.contains("storage_read_only: ") => Err("storage_read_only".into()),
        _ => Err(format!("{what} failed: {}", tail(&out.text, 3))),
    }
}

fn snapshot_call(paths: &Paths, what: &str, sub: &str, id: &str, name: &str) -> Result<(), String> {
    snapshot_result(&format!("{what} of {id}"), &shell::distro_script(&paths.distro, crate::installer::STORAGE_SH, &[sub, id, name]))
}

/// A read-only snapshot of app `id`'s state, named `name` (`snapshot_name`): `storage.sh snapshot`.
pub(crate) fn snapshot(paths: &Paths, id: &str, name: &str) -> Result<(), String> {
    snapshot_call(paths, "snapshot", "snapshot", id, name)
}

/// The start of storage.sh revert's line for each nested subvolume it deleted with the state it
/// replaced (then the subvolume's path in the app's folder, shell-quoted).
pub(crate) const NESTED_DELETED: &str = "nested subvolume deleted with the replaced state: ";

/// App `id`'s state replaced by a writable copy of its snapshot `name`, which stays. Each nested
/// subvolume (one a container made) deleted with the replaced state gets a log line.
pub(crate) fn revert(paths: &Paths, id: &str, name: &str) -> Result<(), String> {
    let out = shell::distro_script(&paths.distro, crate::installer::STORAGE_SH, &["revert", id, name]);
    for line in out.text.lines().filter(|l| l.starts_with(NESTED_DELETED)) {
        crate::log(paths, &format!("revert of {id} to {name}: {line}"));
    }
    snapshot_result(&format!("revert of {id}"), &out)
}

/// Deletes snapshot `name` of app `id`; none there is fine.
pub(crate) fn snapshot_delete(paths: &Paths, id: &str, name: &str) -> Result<(), String> {
    snapshot_call(paths, "snapshot delete", "snapshot-delete", id, name)
}

/// The names of app `id`'s snapshots, sorted.
pub(crate) fn snapshots(paths: &Paths, id: &str) -> Result<Vec<String>, String> {
    shell::distro_read_coded(&paths.distro, crate::installer::STORAGE_SH, &["snapshots", id], |out| {
        let mut text = String::new();
        out.read_to_string(&mut text).map_err(|e| e.to_string())?;
        Ok(text.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect())
    })
    // As `snapshot_result`: by the exit code, with exit 9's line.
    .map_err(|(code, e)| match code {
        Some(5) => "storage_not_ready".to_string(),
        Some(9) if e.contains("storage_read_only: ") => "storage_read_only".to_string(),
        _ => format!("snapshots of {id} failed: {e}"),
    })
}

/// Runs the docker-compose command `args` that starts app `id`'s containers (`up`, `start`,
/// `restart`) once its mount units are started (`mounts_start`). Every path that starts an app's
/// containers outside an install render (which starts the units itself) goes through here. The
/// error is `storage_folder_missing: <folder>` or `<what> of <id> failed: ...` (not redacted).
pub(crate) fn compose_start(paths: &Paths, id: &str, args: &str, what: &str) -> Result<(), String> {
    mounts_start(paths, id).map_err(|e| if e.starts_with(FOLDER_MISSING) { e } else { format!("{what} of {id} failed: {e}") })?;
    let out = compose(paths, id, args);
    if !out.ok {
        return Err(format!("{what} of {id} failed: {}", tail(&out.text, 6)));
    }
    Ok(())
}

/// Code errors (`storage_folder_missing: <folder>`) as they are, other text redacted.
fn redacted_unless_code(paths: &Paths, e: String) -> String {
    if e.starts_with(FOLDER_MISSING) {
        e
    } else {
        redacted(paths, &e)
    }
}

/// Recreates a stopped app's containers from its rendered compose file and `.env`. An app whose
/// state went back in time while it was stopped (listed in `rewind`) is rendered and started with
/// the health checks instead, and its `after_state_rewind` runs before it counts as running.
pub fn start(paths: &Paths, id: &str) -> Result<(), String> {
    refuse_unfinished(paths, id)?;
    let a = installed(paths, id)?;
    // Never on empty mount points: a missing folder refuses the start with its name.
    mounts_start(paths, id).map_err(|e| redacted_unless_code(paths, if e.starts_with(FOLDER_MISSING) { e } else { format!("start of {id} failed: {e}") }))?;
    let up = |m: &Manifest| run_install(paths, m, &a.name, a.claimed, None, render_ports(paths)?, true);
    if !start_with_pending_rewind(paths, &a, &up, &|m, h| run_hook(paths, m, h))? {
        compose_start(paths, id, "up -d --remove-orphans", "start").map_err(|e| redacted_unless_code(paths, e))?;
    }
    set_stopped(paths, id, false)
}

/// A stopped app has no containers to restart, so restarting it starts it: the user asked for it to
/// run, and a silent no-op would leave it stopped. `compose restart` also starts exited containers
/// (an app konak-boot skipped), so the mount units are started first.
pub fn restart(paths: &Paths, id: &str) -> Result<(), String> {
    restart_with(paths, id, &|| compose_start(paths, id, "restart", "restart").map_err(|e| redacted_unless_code(paths, e)), &|m, h| run_hook(paths, m, h))
}

/// `restart` with the containers' restart and the hook runner passed in. A running app listed in
/// `rewind` (an Undo or a restore left it a pending `after_state_rewind`) runs it once restarted.
fn restart_with(paths: &Paths, id: &str, restart: &dyn Fn() -> Result<(), String>, hook: &Hook) -> Result<(), String> {
    refuse_unfinished(paths, id)?;
    if installed(paths, id)?.stopped {
        return start(paths, id);
    }
    restart()?;
    if State::load(paths).rewind.iter().any(|r| r == id) {
        run_pending_rewind(paths, &definition(paths, id)?, hook)?;
    }
    Ok(())
}

/// Last `lines` log lines of all the app's containers together (at most `MAX_LOG_LINES`), redacted.
pub fn logs(paths: &Paths, id: &str, lines: u32) -> Result<String, String> {
    logs_within(paths, id, lines, shell::STATUS_LIMIT)
}

/// `logs` with the read and the secret values it is redacted with each limited to `limit`, as a
/// status read: a hung distro fails the call (`distro_not_responding`), and nothing is returned
/// unredacted.
fn logs_within(paths: &Paths, id: &str, lines: u32, limit: std::time::Duration) -> Result<String, String> {
    installed(paths, id)?;
    let n = lines.clamp(1, MAX_LOG_LINES);
    // `--tail` counts per container, so the merged output is cut to `n` here.
    let out = shell::distro_script_within(&paths.distro, &compose_script(&format!("logs --no-color --timestamps --tail {n}")), &[id], limit);
    if !out.ok && out.text == "distro_not_responding" {
        return Err("distro_not_responding".into());
    }
    let text = Redactor::load_within(paths, limit)?.apply(&out.text);
    if !out.ok {
        return Err(format!("logs of {id} failed: {}", tail(&text, 6)));
    }
    Ok(last_lines(&text, n as usize))
}

/// Sort key of a `docker-compose logs --timestamps` line (`svc-1  | 2026-11-22T10:00:00.5Z msg`):
/// the time with its fraction padded to nanoseconds, so keys compare as text. `None` without one.
fn time_key(line: &str) -> Option<String> {
    let ts = line.split_once("| ")?.1.split_whitespace().next()?;
    let b = ts.as_bytes();
    if b.len() < 19 || !b[0].is_ascii_digit() || b[10] != b'T' {
        return None;
    }
    let frac: String = ts[19..].strip_prefix('.').unwrap_or("").chars().take_while(char::is_ascii_digit).collect();
    Some(format!("{}{frac:0<9}", &ts[..19]))
}

/// Merges the containers' lines by time and keeps the last `n`. A line without a timestamp stays
/// with the line before it; without any timestamps, this only keeps the last `n` lines.
pub fn last_lines(text: &str, n: usize) -> String {
    let mut key = String::new();
    let mut lines: Vec<(String, &str)> = text
        .lines()
        .map(|l| {
            if let Some(k) = time_key(l) {
                key = k;
            }
            (key.clone(), l)
        })
        .collect();
    lines.sort_by(|a, b| a.0.cmp(&b.0));
    lines[lines.len().saturating_sub(n)..].iter().map(|(_, l)| *l).collect::<Vec<_>>().join("
")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn state_with(apps: &[(&str, &str)]) -> State {
        let s = State { apps: apps.iter().map(|(id, name)| InstalledApp { id: id.to_string(), name: name.to_string(), installed_unix: 0, claimed: true, stopped: false, last_update: None, skipped_revision: None }).collect(), ..State::default() };
        s
    }

    fn write_record(paths: &Paths, id: &str, json: &str) {
        std::fs::create_dir_all(paths.records_dir()).unwrap();
        std::fs::write(paths.records_dir().join(format!("{id}.json")), json).unwrap();
    }

    fn write_newer_record(paths: &Paths, id: &str) {
        let json = format!(r#"{{"format":{},"definition":{{"port":17150,"health_path":"/h"}}}}"#, records::FORMAT + 1);
        write_record(paths, id, &json);
    }

    fn ran_ok() -> shell::Out {
        shell::Out { ok: true, code: Some(0), text: String::new() }
    }

    /// What a script runner was asked to run: "remove", "storage" or "install", and its arguments.
    type Calls = std::cell::RefCell<Vec<(String, Vec<String>)>>;

    fn script_name(script: &str) -> &'static str {
        if script == REMOVE_SH {
            "remove"
        } else if script == crate::installer::STORAGE_SH {
            "storage"
        } else if script == INSTALL_SH {
            "install"
        } else {
            "other"
        }
    }

    /// A runner that records each call and answers with `answer(name, args)`.
    fn recorder<'a>(calls: &'a Calls, answer: &'a dyn Fn(&str, &[&str]) -> shell::Out) -> impl Fn(&str, &[&str]) -> shell::Out + 'a {
        move |script, args| {
            let name = script_name(script);
            calls.borrow_mut().push((name.to_string(), args.iter().map(|a| a.to_string()).collect()));
            answer(name, args)
        }
    }

    fn call(name: &str, args: &[&str]) -> (String, Vec<String>) {
        (name.to_string(), args.iter().map(|a| a.to_string()).collect())
    }

    /// Keep data: containers down and the mount units disabled; the subvolume, the cache and the
    /// record stay. Delete data: containers and volumes down, units removed, then the subvolume, its
    /// snapshots and the cache (`app-delete`), and the record. A failed step stops the rest.
    /// Ledger 04 Tier 1 #9: what the distro prints reaches `install.log` (which users attach to bug
    /// reports) only through the redactor, or as a hook's output, which `run_hook` redacts.
    #[test]
    fn distro_output_is_redacted_before_it_is_logged() {
        let src = include_str!("apps.rs");
        let src = &src[..src.find("#[cfg(test)]").unwrap()];
        let raw: Vec<&str> = src.lines().filter(|l| l.contains("crate::log(") && l.contains("tail(&out.text") && !l.contains("redacted(") && !l.contains("Redactor::") && !l.contains("redactor.apply(")).collect();
        assert!(raw.is_empty(), "{raw:#?}");
        assert!(src.contains("let text = Redactor::load_with(paths, m.secrets()).apply(&tail(&out.text, 6));"), "run_hook redacts its output");
    }

    #[test]
    fn remove_keep_data_keeps_subvolume_and_record() {
        for (tag, delete_data) in [("keep", false), ("delete", true)] {
            let paths = crate::settings::tests::temp_paths(&format!("remove-record-{tag}"));
            state_with(&[("jellyfin", "media")]).save(&paths);
            let mut rec = crate::records::from_catalog(catalog::get("jellyfin").unwrap());
            crate::records::save(&paths, &rec).unwrap();
            rec.definition.definition_mut().compose.push_str("\n# second\n");
            crate::records::save(&paths, &rec).unwrap();
            let file = paths.records_dir().join("jellyfin.json");
            let prev = paths.records_dir().join("jellyfin.json.prev");
            let calls = Calls::default();
            let r = remove_with(&paths, "jellyfin", delete_data, &recorder(&calls, &|_, _| ran_ok()));
            let (left, prev_left) = (crate::records::load(&paths, "jellyfin"), prev.is_file());
            let still_listed = State::try_load(&paths).unwrap().apps.iter().any(|a| a.id == "jellyfin");
            let _ = std::fs::remove_dir_all(&paths.home);
            assert_eq!(r, Ok(()), "{tag}");
            assert!(!still_listed, "{tag}");
            if delete_data {
                assert_eq!(*calls.borrow(), [call("remove", &["jellyfin", "--delete-data"]), call("storage", &["mounts-remove", "jellyfin"]), call("storage", &["app-delete", "jellyfin"])]);
                assert_eq!(left, Ok(Loaded::Missing), "the record goes with the data");
                assert!(!prev_left && !file.exists());
            } else {
                assert_eq!(*calls.borrow(), [call("remove", &["jellyfin", "keep"]), call("storage", &["mounts-disable", "jellyfin"]), call("storage", &["cache-delete", "jellyfin"])], "the subvolume is kept, the cache (rebuildable) goes");
                assert_eq!(left, Ok(Loaded::Known(rec)), "the record stays with the data");
                assert!(prev_left);
            }
        }
        // Units that cannot be removed (a folder still in use): the subvolume is not deleted, the
        // app stays listed with its record.
        let paths = crate::settings::tests::temp_paths("remove-units-fail");
        state_with(&[("jellyfin", "media")]).save(&paths);
        crate::records::save(&paths, &crate::records::from_catalog(catalog::get("jellyfin").unwrap())).unwrap();
        let calls = Calls::default();
        let fail = |name: &str, args: &[&str]| if name == "storage" && args[0] == "mounts-remove" { shell::Out { ok: false, code: Some(1), text: "busy".into() } } else { ran_ok() };
        let r = remove_with(&paths, "jellyfin", true, &recorder(&calls, &fail));
        let listed = State::try_load(&paths).unwrap().apps.iter().any(|a| a.id == "jellyfin");
        let record = crate::records::load(&paths, "jellyfin");
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(r.as_ref().is_err_and(|e| e.contains("busy")), "{r:?}");
        assert!(!calls.borrow().iter().any(|(_, a)| a[0] == "app-delete"), "{:?}", calls.borrow());
        assert!(listed && matches!(record, Ok(Loaded::Known(_))));
    }

    /// A failed new install removes what it made: containers and volumes, mount units, subvolume and
    /// cache; never a Windows folder. A subvolume it did not make (app-create says `existed`), or a
    /// reinstall over kept data, only goes back to the removed-with-kept-data state, and a failed
    /// repair changes nothing.
    #[test]
    fn a_failed_new_install_removes_only_what_it_made() {
        let paths = crate::settings::tests::temp_paths("install-failed-cleanup");
        let mut st = state_with(&[("immich", "photos")]);
        st.done = true;
        st.save(&paths);
        // jellyfin was removed with its data kept.
        crate::records::save(&paths, &crate::records::from_catalog(catalog::get("jellyfin").unwrap())).unwrap();
        let p = &paths;
        let pick = |id: &'static str| move |_: &State, base: &str, _: bool| Ok((base.to_string(), reserve(p, id, base)?));
        let failing = |_: &Manifest, _: &str, _: bool, _: WebPorts, _: &BTreeMap<String, String>| -> Result<(), String> { Err("nextcloud did not answer on / within 300 seconds".into()) };
        let ok = |_: &Manifest, _: &str, _: bool, _: WebPorts, _: &BTreeMap<String, String>| -> Result<(), String> { Ok(()) };
        // app-create says whether it made the subvolume now.
        let run_ok = |_: &str, args: &[&str]| if args.first() == Some(&"app-create") { shell::Out { ok: true, code: Some(0), text: "created\n".into() } } else { ran_ok() };
        let existed = |_: &str, args: &[&str]| if args.first() == Some(&"app-create") { shell::Out { ok: true, code: Some(0), text: "existed\n".into() } } else { ran_ok() };

        let fresh = Calls::default();
        let r_fresh = install_with(&paths, "nextcloud", &InstallChoices::default(), &pick("nextcloud"), &failing, &recorder(&fresh, &run_ok), &no_hook);
        let fresh_record = crate::records::load(&paths, "nextcloud");
        // No record, but the subvolume was there before this install (a leftover): never deleted.
        let leftover = Calls::default();
        let r_leftover = install_with(&paths, "nextcloud", &InstallChoices::default(), &pick("nextcloud"), &failing, &recorder(&leftover, &existed), &no_hook);
        let kept = Calls::default();
        let r_kept = install_with(&paths, "jellyfin", &InstallChoices::default(), &pick("jellyfin"), &failing, &recorder(&kept, &run_ok), &no_hook);
        let kept_record = crate::records::load(&paths, "jellyfin");
        let repair = Calls::default();
        let r_repair = install_with(&paths, "immich", &InstallChoices::default(), &pick("immich"), &failing, &recorder(&repair, &run_ok), &no_hook);
        // The subvolume cannot be made: nothing renders, nothing is deleted.
        let refused = Calls::default();
        let rendered = std::cell::Cell::new(false);
        let r_refused = install_with(&paths, "vaultwarden", &InstallChoices::default(), &pick("vaultwarden"), &|_, _, _, _, _| { rendered.set(true); Ok(()) }, &recorder(&refused, &|_, _| shell::Out { ok: false, code: Some(1), text: "the state store is not mounted token=s3cr3t-value".into() }), &no_hook);
        // The store not mounted (storage.sh's exit 5 with its line) is the gate's code, for the panel.
        let r_not_ready = install_with(&paths, "vaultwarden", &InstallChoices::default(), &pick("vaultwarden"), &|_, _, _, _, _| Ok(()), &|_, _| shell::Out { ok: false, code: Some(5), text: "storage_not_ready: the state store is not mounted at /var/lib/konak/apps".into() }, &no_hook);
        let good = Calls::default();
        let r_good = install_with(&paths, "nextcloud", &InstallChoices::default(), &pick("nextcloud"), &ok, &recorder(&good, &run_ok), &no_hook);
        let listed: Vec<String> = State::try_load(&paths).unwrap().apps.iter().map(|a| a.id.clone()).collect();
        let _ = std::fs::remove_dir_all(&paths.home);

        assert!(r_fresh.is_err());
        assert_eq!(
            *fresh.borrow(),
            [call("storage", &["app-create", "nextcloud"]), call("remove", &["nextcloud", "--delete-data"]), call("storage", &["mounts-remove", "nextcloud"]), call("storage", &["app-delete", "nextcloud"])]
        );
        assert_eq!(fresh_record, Ok(Loaded::Missing));
        assert!(r_leftover.is_err());
        assert!(!leftover.borrow().iter().any(|(_, a)| a[0] == "app-delete"), "{:?}", leftover.borrow());
        assert_eq!(
            *leftover.borrow(),
            [call("storage", &["app-create", "nextcloud"]), call("remove", &["nextcloud", "keep"]), call("storage", &["mounts-disable", "nextcloud"]), call("storage", &["cache-delete", "nextcloud"])]
        );
        assert!(r_kept.is_err());
        assert_eq!(
            *kept.borrow(),
            [call("storage", &["app-create", "jellyfin"]), call("remove", &["jellyfin", "keep"]), call("storage", &["mounts-disable", "jellyfin"]), call("storage", &["cache-delete", "jellyfin"])],
            "kept data is never deleted"
        );
        assert!(matches!(kept_record, Ok(Loaded::Known(_))));
        assert!(r_repair.is_err());
        assert!(repair.borrow().is_empty(), "a repair deletes nothing: {:?}", repair.borrow());
        assert!(r_refused.as_ref().is_err_and(|e| e.contains("not mounted") && !e.contains("s3cr3t-value")), "{r_refused:?}");
        assert!(!rendered.get());
        assert_eq!(*refused.borrow(), [call("storage", &["app-create", "vaultwarden"])]);
        assert_eq!(r_not_ready.map(|_| ()), Err("storage_not_ready".to_string()));
        assert!(r_good.is_ok(), "{r_good:?}");
        assert_eq!(*good.borrow(), [call("storage", &["app-create", "nextcloud"])]);
        assert_eq!(listed, ["immich", "nextcloud"]);
    }

    /// The Windows folders an app uses, which a removal (any mode) keeps: its content folders from
    /// the record and the libraries it mounts, each described by its own entry.
    #[test]
    fn windows_folders_come_from_the_record_and_libraries() {
        let paths = crate::settings::tests::temp_paths("windows-folders");
        let m = with_all_roles();
        let mut rec = crate::records::from_catalog(&m);
        rec.storage_paths = [("NC_FILES".to_string(), r"E:\Cloud".to_string())].into_iter().collect();
        crate::records::save(&paths, &rec).unwrap();
        let got = windows_folders(&paths, "nextcloud");
        let none = windows_folders(&paths, "no-such-app");
        let _ = std::fs::remove_dir_all(&paths.home);
        let content = AppFolder { var: "NC_FILES".into(), role: "content", library: None, access: None, path: r"E:\Cloud".into() };
        let media = AppFolder { var: "MEDIA_DIR".into(), role: "library", library: Some("media".into()), access: Some(catalog::Access::Ro), path: paths.media.to_string_lossy().into_owned() };
        assert_eq!(got, [content, media]);
        assert!(none.is_empty());
    }

    /// Two content variables and two libraries, a library mounted by two variables and a content
    /// folder that is a library's folder: content first, each in variable order, each path once, each
    /// entry's own role and access (the panel pairs nothing by position).
    #[test]
    fn windows_folders_list_each_entry_once_in_variable_order() {
        use catalog::{Access, Storage};
        let paths = crate::settings::tests::temp_paths("windows-folders-many");
        let mut m = catalog::get("nextcloud").unwrap().clone();
        let lib = |library: &str, access| Storage::Library { library: library.into(), access, owner: 1000, mode: "0750".into() };
        m.definition_mut().storage = [
            ("B_FILES", Storage::Content { owner: 33, mode: "0770".into() }),
            ("A_FILES", Storage::Content { owner: 33, mode: "0770".into() }),
            ("Z_PHOTOS", lib("photos", Access::Rw)),
            ("M_MEDIA", lib("media", Access::Ro)),
            ("N_MEDIA", lib("media", Access::Rw)),
            ("STATE_DIR", Storage::State { path: "state".into() }),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        let mut rec = crate::records::from_catalog(&m);
        // B_FILES is the Media folder itself: both Media entries then repeat it.
        rec.storage_paths = [("B_FILES".to_string(), paths.media.to_string_lossy().into_owned())].into_iter().collect();
        crate::records::save(&paths, &rec).unwrap();
        let got = windows_folders(&paths, "nextcloud");
        let _ = std::fs::remove_dir_all(&paths.home);
        let seen: Vec<(&str, &str, Option<&str>)> = got.iter().map(|f| (f.var.as_str(), f.role, f.library.as_deref())).collect();
        assert_eq!(seen, [("A_FILES", "content", None), ("B_FILES", "content", None), ("Z_PHOTOS", "library", Some("photos"))]);
        assert_eq!(got[2].access, Some(Access::Rw));
        assert_eq!(got[2].path, paths.library("photos").unwrap().to_string_lossy());
    }

    /// While a restore of the app did not finish (its rollback failed; the next start tries it again),
    /// install, start, restart, rename and claim refuse it before anything runs: the rollback would
    /// replace what they wrote. Other apps are not affected.
    #[test]
    fn an_unfinished_restore_refuses_the_apps_operations() {
        let paths = crate::settings::tests::temp_paths("unfinished-restore");
        let mut st = state_with(&[("jellyfin", "media")]);
        st.done = true;
        st.save(&paths);
        std::fs::write(paths.home.join("restore-inflight.json"), r#"{"app":"jellyfin","had_old":true,"old":null,"phase":"restore"}"#).unwrap();
        let ran = std::cell::Cell::new(0);
        let render = |_: &Manifest, _: &str, _: bool, _: WebPorts, _: &BTreeMap<String, String>| -> Result<(), String> {
            ran.set(ran.get() + 1);
            Ok(())
        };
        let install = |id: &str| install_with(&paths, id, &InstallChoices::default(), &|_, base, _| Ok((base.to_string(), reserve(&paths, id, base)?)), &render, &|_, _| ran_ok(), &no_hook);
        let repaired = install("jellyfin");
        let other = install("nextcloud");
        let ran_other = ran.get();
        let refused = [start(&paths, "jellyfin"), restart(&paths, "jellyfin"), rename(&paths, "jellyfin", "films"), claim(&paths, "jellyfin")];
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(repaired.unwrap_err(), "restore_unfinished");
        assert!(other.is_ok(), "{other:?}");
        assert_eq!(ran_other, 1, "only the other app's install ran");
        for r in refused {
            assert_eq!(r.unwrap_err(), "restore_unfinished");
        }
    }

    /// Stop is refused too while an update of the app did not finish: another app's update runs
    /// that recovery outside the busy set, and a stop would take the containers down under its
    /// render or rewind. Other apps are not affected (their stop reaches the distro).
    #[test]
    fn an_unfinished_update_refuses_the_apps_stop() {
        let paths = crate::settings::tests::temp_paths("unfinished-update-stop");
        let mut st = state_with(&[("jellyfin", "media")]);
        st.done = true;
        st.save(&paths);
        let body = serde_json::json!({"id": "jellyfin", "from": 1, "to": 2, "steps_done": [], "phase": "rendered", "snapshot": "update-1", "old_record": null});
        std::fs::write(paths.home.join("update-inflight.json"), serde_json::to_vec(&body).unwrap()).unwrap();
        let refused = stop(&paths, "jellyfin");
        std::fs::write(paths.home.join("restore-inflight.json"), r#"{"app":"jellyfin","had_old":true,"old":null,"phase":"restore"}"#).unwrap();
        std::fs::remove_file(paths.home.join("update-inflight.json")).unwrap();
        let refused_restore = stop(&paths, "jellyfin");
        let stopped = State::load(&paths).apps[0].stopped;
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(refused.unwrap_err(), "update_unfinished");
        assert_eq!(refused_restore.unwrap_err(), "restore_unfinished");
        assert!(!stopped);
    }

    /// Audit X4: an update of the app at its commit, whose record could not be saved at start, is
    /// finished by the next operation on the app when the save works now; it is not refused.
    #[test]
    fn an_operation_finishes_an_update_whose_commit_record_was_not_saved() {
        let paths = crate::settings::tests::temp_paths("unfinished-commit-retried");
        let mut st = state_with(&[("jellyfin", "media")]);
        st.done = true;
        st.save(&paths);
        let def = catalog::get("jellyfin").unwrap();
        let old = serde_json::to_value(crate::records::from_catalog(def)).unwrap();
        let body = serde_json::json!({"id": "jellyfin", "from": def.revision(), "to": def.revision(), "steps_done": [], "phase": "commit", "snapshot": null, "old_record": old});
        std::fs::write(paths.home.join("update-inflight.json"), serde_json::to_vec(&body).unwrap()).unwrap();
        // The run guard is the whole process's: other tests take it for a moment.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let guard = loop {
            match crate::backup::Guard::acquire("update") {
                Ok(g) => break g,
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
            assert!(std::time::Instant::now() < deadline, "the run guard stays held");
        };
        // Another app's update may be finishing this one right now (item 33): still refused.
        let during_a_run = refuse_unfinished(&paths, "jellyfin");
        let kept = paths.home.join("update-inflight.json").exists();
        drop(guard);
        let allowed = loop {
            let r = refuse_unfinished(&paths, "jellyfin");
            if r.is_ok() || std::time::Instant::now() >= deadline {
                break r;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let left = paths.home.join("update-inflight.json").exists();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(during_a_run, Err("update_unfinished".into()));
        assert!(kept);
        assert_eq!(allowed, Ok(()));
        assert!(!left);
    }

    /// Removing an app with its data (the way out of a restore whose rollback failed) cancels that
    /// restore's recovery: the next start never puts the app's old `state.json` entry back over an
    /// app that is gone. A keep-data removal leaves the recovery to the next start.
    #[test]
    fn a_delete_data_removal_cancels_an_unfinished_restore() {
        let paths = crate::settings::tests::temp_paths("unfinished-restore-removed");
        let mut st = state_with(&[("jellyfin", "media")]);
        st.done = true;
        st.save(&paths);
        let old = serde_json::to_value(&st.apps[0]).unwrap();
        let marker = paths.home.join("restore-inflight.json");
        let body = serde_json::json!({"app": "jellyfin", "had_old": true, "old": old, "phase": "restore"});
        std::fs::write(&marker, serde_json::to_vec(&body).unwrap()).unwrap();
        let kept = remove_with(&paths, "jellyfin", false, &|_, _| ran_ok());
        let left_after_keep = marker.is_file();
        let removed = remove_with(&paths, "jellyfin", true, &|_, _| ran_ok());
        let left = marker.is_file();
        // No marker: the next start's `restore::recover` has nothing to put back.
        let listed = State::load(&paths).apps.iter().any(|a| a.id == "jellyfin");
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(kept.is_ok() && removed.is_ok(), "{kept:?} {removed:?}");
        assert!(left_after_keep, "a keep-data removal leaves the recovery");
        assert!(!left, "the delete-data removal cancels it");
        assert!(!listed, "the app does not come back");
    }

    /// While an update of the app did not finish, install (repair too) refuses before anything runs;
    /// other apps are not affected. A removal that keeps the data is refused; removing it with its
    /// data cancels the unfinished update once the removal worked (a failed removal leaves it); then
    /// the app installs again.
    #[test]
    fn install_refuses_an_app_an_unfinished_update_names_and_remove_cancels_it() {
        let paths = crate::settings::tests::temp_paths("unfinished-update");
        let mut st = state_with(&[("jellyfin", "media")]);
        st.done = true;
        st.save(&paths);
        let inflight = paths.home.join("update-inflight.json");
        let body = serde_json::json!({"id": "jellyfin", "from": 1, "to": 2, "steps_done": [], "phase": "rendered", "snapshot": "update-1", "old_record": null});
        std::fs::write(&inflight, serde_json::to_vec(&body).unwrap()).unwrap();
        let ran = std::cell::Cell::new(0);
        let render = |_: &Manifest, _: &str, _: bool, _: WebPorts, _: &BTreeMap<String, String>| -> Result<(), String> {
            ran.set(ran.get() + 1);
            Ok(())
        };
        let install = |id: &str| install_with(&paths, id, &InstallChoices::default(), &|_, base, _| Ok((base.to_string(), reserve(&paths, id, base)?)), &render, &|_, _| ran_ok(), &no_hook);
        let repaired = install("jellyfin");
        let other = install("nextcloud");
        let ran_before_remove = ran.get();
        // "Keep data" would keep the half-migrated state (or none, when Konak ended inside the
        // revert) under the old record, and the prune would later delete the only good copy.
        let kept_ran = std::cell::Cell::new(0);
        let keep = remove_with(&paths, "jellyfin", false, &|_, _| {
            kept_ran.set(kept_ran.get() + 1);
            ran_ok()
        });
        let left_after_keep = inflight.is_file();
        let still_installed = State::load(&paths).apps.iter().any(|a| a.id == "jellyfin");
        let failed_remove = remove_with(&paths, "jellyfin", true, &|_, _| shell::Out { ok: false, code: Some(1), text: "no".into() });
        let left_after_failure = inflight.is_file();
        let removed = remove_with(&paths, "jellyfin", true, &|_, _| ran_ok());
        let left = inflight.is_file();
        let reinstalled = install("jellyfin");
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(repaired.unwrap_err(), "update_unfinished");
        assert!(other.is_ok(), "{other:?}");
        assert_eq!(ran_before_remove, 1, "only the other app's install ran");
        assert_eq!(keep.unwrap_err(), "remove_update_unfinished");
        assert!(left_after_keep && still_installed && kept_ran.get() == 0, "a refused removal runs and cancels nothing");
        assert!(failed_remove.is_err() && left_after_failure, "a failed removal cancels nothing");
        assert_eq!(removed, Ok(()));
        assert!(!left, "the update is cancelled");
        assert!(reinstalled.is_ok(), "{reinstalled:?}");
    }

    #[test]
    fn reinstall_renders_kept_record() {
        let paths = crate::settings::tests::temp_paths("reinstall-kept");
        let state = state_with(&[]);
        // Removed with "keep data": not in state.json, its record kept.
        let mut kept = crate::records::from_catalog(catalog::get("jellyfin").unwrap());
        kept.definition.definition_mut().compose.push_str("\n# kept\n");
        crate::records::save(&paths, &kept).unwrap();
        let reinstall = install_definition(&paths, &state, "jellyfin", &BTreeMap::new());
        let fresh = install_definition(&paths, &state, "vaultwarden", &BTreeMap::new());
        write_newer_record(&paths, "immich");
        write_record(&paths, "nextcloud", "{oops");
        let (newer, unreadable) = (install_definition(&paths, &state, "immich", &BTreeMap::new()), install_definition(&paths, &state, "nextcloud", &BTreeMap::new()));
        let _ = std::fs::remove_dir_all(&paths.home);
        let (reinstall, fresh) = (reinstall.map(|(m, r, l)| (m, r, l.is_some())), fresh.map(|(m, r, l)| (m, r, l.map(|l| l.port))));
        assert_eq!(reinstall, Ok((kept.definition.clone(), None, false)), "rendered from the kept record, which is kept as it is");
        let Ok((_, _, Some(port))) = fresh else { panic!("no port: {fresh:?}") };
        // A new install renders and saves the catalog's definition with the port it was given.
        let cat = catalog::get("vaultwarden").unwrap().with_port(port);
        assert_eq!(fresh, Ok((cat.clone(), Some(crate::records::from_catalog(&cat)), Some(port))));
        assert_eq!(newer.map(|_| ()), Err("record_newer".to_string()));
        assert_eq!(unreadable.map(|_| ()), Err("record_unreadable".to_string()));
    }

    #[test]
    fn install_over_a_kept_record_does_not_save_it_again() {
        let paths = crate::settings::tests::temp_paths("reinstall-not-resaved");
        let mut st = state_with(&[]);
        st.done = true;
        st.save(&paths);
        let mut kept = crate::records::from_catalog(catalog::get("jellyfin").unwrap());
        kept.definition.definition_mut().compose.push_str("\n# kept\n");
        crate::records::save(&paths, &kept).unwrap();
        let file = paths.records_dir().join("jellyfin.json");
        let before = std::fs::read(&file).unwrap();
        let rendered = std::cell::RefCell::new(vec![]);
        let r = install_with(&paths, "jellyfin", &InstallChoices::default(), &|_, base, _| Ok((base.to_string(), reserve(&paths, "jellyfin", base)?)), &|m, name, _, _, _| {
            rendered.borrow_mut().push((m.compose().to_string(), name.to_string()));
            Ok(())
        }, &|_, _| ran_ok(), &no_hook);
        let after = std::fs::read(&file).unwrap();
        let prev = paths.records_dir().join("jellyfin.json.prev").exists();
        let listed = State::try_load(&paths).unwrap().apps.iter().any(|a| a.id == "jellyfin");
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(*rendered.borrow(), [(kept.definition.compose().to_string(), "jellyfin".to_string())]);
        assert_eq!(after, before, "the kept record is not written again");
        assert!(!prev && listed);
    }

    /// A folder outside the Konak home (and the libraries) of `temp_paths`, as a user picks one.
    fn outside(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("konak-chosen-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn content_choice(var: &str, folder: &std::path::Path) -> InstallChoices {
        InstallChoices { content: [(var.to_string(), folder.to_string_lossy().into_owned())].into_iter().collect(), ..Default::default() }
    }

    /// The Konak home of a finished setup with no app installed.
    fn set_up(tag: &str) -> Paths {
        let paths = crate::settings::tests::temp_paths(tag);
        let mut st = state_with(&[]);
        st.done = true;
        st.save(&paths);
        paths
    }

    /// A name pick that takes the name it is given, without the LAN.
    fn take<'a>(paths: &'a Paths, id: &'static str) -> impl Fn(&State, &str, bool) -> Result<(String, Reservation), String> + 'a {
        move |_, name, _| Ok((name.to_string(), reserve(paths, id, name)?))
    }

    /// The distro scripts of a new install, all working; app-create makes the subvolume.
    fn created(_: &str, args: &[&str]) -> shell::Out {
        if args.first() == Some(&"app-create") {
            shell::Out { ok: true, code: Some(0), text: "created\n".into() }
        } else {
            ran_ok()
        }
    }

    #[test]
    fn install_uses_the_chosen_content_folder() {
        crate::records::tests::no_sensitive_folders();
        let paths = set_up("chosen-folder");
        let chosen = outside("chosen-folder").join("Cloud files");
        let folder = chosen.to_string_lossy().into_owned();
        let seen = std::cell::RefCell::new(BTreeMap::new());
        let r = install_with(&paths, "nextcloud", &content_choice("NC_FILES", &chosen), &take(&paths, "nextcloud"), &|_, _, _, _, f| {
            *seen.borrow_mut() = f.clone();
            Ok(())
        }, &created, &no_hook);
        let rec = records::load(&paths, "nextcloud");
        // The mounts of a new install (no record on disk before it) use the folders it was given.
        let spec = mount_spec(&paths, catalog::get("nextcloud").unwrap(), None, &seen.borrow(), true);
        let made = chosen.is_dir();
        let _ = std::fs::remove_dir_all(&paths.home);
        let _ = std::fs::remove_dir_all(chosen.parent().unwrap());
        assert!(r.is_ok(), "{r:?}");
        let want: BTreeMap<String, String> = [("NC_FILES".to_string(), folder.clone())].into_iter().collect();
        let Ok(Loaded::Known(rec)) = rec else { panic!("no record: {rec:?}") };
        assert_eq!(rec.storage_paths, want);
        assert_eq!(*seen.borrow(), want);
        assert_eq!(spec, Ok(format!("NC_FILES\t33\t0770\trw\t{folder}\n")));
        assert!(made, "the install makes the chosen folder");
    }

    /// A reinstall over kept data whose folder now holds Windows or app secrets is refused before
    /// anything runs (`install_folder_sensitive: <folder>`), and when those folders cannot be found
    /// (`folder_sensitive_unknown`): an approved agent install never mounts such a folder.
    #[test]
    fn a_kept_folder_that_holds_secrets_refuses_the_reinstall() {
        let paths = set_up("kept-sensitive");
        let base = outside("kept-sensitive");
        let ssh = base.join("Users").join("me").join(".ssh");
        let mut rec = records::from_catalog(catalog::get("nextcloud").unwrap());
        rec.storage_paths.insert("NC_FILES".into(), ssh.to_string_lossy().into_owned());
        records::save(&paths, &rec).unwrap();
        let calls = std::cell::RefCell::new(0);
        let try_install = || {
            install_with(&paths, "nextcloud", &InstallChoices::default(), &take(&paths, "nextcloud"), &|_, _, _, _, _| {
                *calls.borrow_mut() += 1;
                Ok(())
            }, &|s, a| {
                *calls.borrow_mut() += 1;
                created(s, a)
            }, &no_hook)
            .map(|_| ())
        };
        records::set_sensitive_places(records::tests::fake_windows(&base));
        let refused = try_install();
        records::set_sensitive_places(None);
        let unknown = try_install();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(refused, Err(format!("install_folder_sensitive: {}", ssh.display())));
        assert_eq!(unknown, Err("folder_sensitive_unknown".to_string()));
        assert_eq!(*calls.borrow(), 0, "nothing ran");
    }

    /// Start afresh is a run like a backup, a restore or an update: refused while one holds the run
    /// guard (`forget_run_running`), and it holds the guard itself, so those refuse it meanwhile.
    #[test]
    fn start_afresh_is_refused_while_a_run_holds_the_guard() {
        // Konak's own upkeep says so; any other run is a backup, restore or update.
        assert_eq!(forget_refusal(Some("recover")), "backup_housekeeping");
        assert_eq!(forget_refusal(Some("backup")), "forget_run_running");
        assert_eq!(forget_refusal(Some("update")), "forget_run_running");
        let paths = set_up("forget-guard");
        let guard = crate::backup::tests::test_guard();
        let refused = forget_kept(&paths, "nextcloud");
        drop(guard);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(refused, Err("forget_run_running".to_string()));
    }

    /// An install of an app the running restore brings back (itself or its files) is refused
    /// (`restore_running_for_app`) before anything runs; once the restore ends it is not.
    #[test]
    fn an_install_of_an_app_a_restore_is_bringing_back_is_refused() {
        crate::records::tests::no_sensitive_folders();
        let paths = set_up("install-during-restore");
        let calls = std::cell::RefCell::new(0);
        let try_install = || {
            install_with(&paths, "nextcloud", &InstallChoices::default(), &take(&paths, "nextcloud"), &|_, _, _, _, _| {
                *calls.borrow_mut() += 1;
                Ok(())
            }, &|s, a| {
                *calls.borrow_mut() += 1;
                created(s, a)
            }, &no_hook)
            .map(|_| ())
        };
        let restoring = crate::restore::Restoring::new(&paths, &["nextcloud".to_string()]);
        let refused = try_install();
        let ran_during = *calls.borrow();
        drop(restoring);
        let after = try_install();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(refused, Err("restore_running_for_app".to_string()));
        assert_eq!(ran_during, 0, "nothing ran");
        assert_ne!(after, Err("restore_running_for_app".to_string()));
    }

    /// A reinstall over kept data mounts the record's folder: a chosen folder that differs is refused
    /// (`install_kept_folder`) before anything runs, the same folder passes, and the chosen name and
    /// backup choice still apply.
    #[test]
    fn a_kept_record_reinstall_keeps_its_folder_and_applies_name_and_backup() {
        // Its kept folder lies in the temp folder (the local app data): not the rule tested here.
        crate::records::tests::no_sensitive_folders();
        let paths = set_up("kept-choices");
        let base = outside("kept-choices");
        let folder = base.join("Kept").to_string_lossy().into_owned();
        let mut kept = records::from_catalog(catalog::get("nextcloud").unwrap());
        kept.storage_paths = [("NC_FILES".to_string(), folder.clone())].into_iter().collect();
        records::save(&paths, &kept).unwrap();
        let ran = std::cell::RefCell::new(vec![]);
        let render = |_: &Manifest, _: &str, _: bool, _: WebPorts, f: &BTreeMap<String, String>| -> Result<(), String> {
            ran.borrow_mut().push(f.clone());
            Ok(())
        };
        let other = install_with(&paths, "nextcloud", &content_choice("NC_FILES", &base.join("Other")), &take(&paths, "nextcloud"), &render, &created, &no_hook);
        let ran_after_refusal = ran.borrow().len();
        let choices = InstallChoices { name: Some("my-cloud".into()), backup_content: Some(true), ..content_choice("NC_FILES", &base.join("Kept")) };
        let same = install_with(&paths, "nextcloud", &choices, &take(&paths, "nextcloud"), &render, &created, &no_hook);
        let rec = records::load(&paths, "nextcloud");
        let content = crate::settings::load(&paths).backup.include.content;
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(other.map(|a| a.app.name), Err("install_kept_folder".to_string()));
        assert_eq!(ran_after_refusal, 0, "refused before anything runs");
        assert_eq!(same.map(|a| a.app.name), Ok("my-cloud".to_string()));
        assert_eq!(*ran.borrow(), [BTreeMap::new()], "no new folders: the mounts come from the kept record");
        assert_eq!(rec, Ok(Loaded::Known(kept)), "the kept record stays as it is");
        assert_eq!(content, ["nextcloud"]);
    }

    /// The install refuses a folder that holds Windows or app secrets, as the wizard does.
    #[test]
    fn a_folder_with_windows_or_app_secrets_is_refused_at_install() {
        let paths = crate::settings::tests::temp_paths("chosen-sensitive");
        let base = outside("chosen-sensitive");
        let profile = base.join("Users").join("me");
        std::fs::create_dir_all(profile.join("Documents")).unwrap();
        records::set_sensitive_places(records::tests::fake_windows(&base));
        let m = with_all_roles();
        let try_folder = |p: &std::path::Path| new_record(&paths, &m, &content_choice("NC_FILES", p).content).map(|_| ());
        let ssh = profile.join(".ssh");
        let refused = try_folder(&ssh);
        let fine = try_folder(&profile.join("Documents").join("Cloud"));
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(refused, Err(format!("install_folder_sensitive: {}", ssh.display())));
        assert_eq!(fine, Ok(()));
        records::set_sensitive_places(None);
        let unknown = try_folder(&profile.join("Documents").join("Cloud"));
        assert_eq!(unknown, Err("folder_sensitive_unknown".to_string()));
    }

    #[test]
    fn two_entries_on_one_folder_are_refused() {
        crate::records::tests::no_sensitive_folders();
        let paths = crate::settings::tests::temp_paths("chosen-twice");
        let mut m = with_all_roles();
        m.definition_mut().storage.insert("UPLOADS".into(), catalog::Storage::Content { owner: 33, mode: "0770".into() });
        let base = outside("chosen-twice");
        let folder = |p: &std::path::Path| p.to_string_lossy().into_owned();
        let choose = |a: &std::path::Path, b: &std::path::Path| -> BTreeMap<String, String> { [("NC_FILES".to_string(), folder(a)), ("UPLOADS".to_string(), folder(b))].into_iter().collect() };
        let same = new_record(&paths, &m, &choose(&base.join("Files"), &base.join("files")));
        let nested = new_record(&paths, &m, &choose(&base.join("Files"), &base.join("Files").join("up")));
        let apart = new_record(&paths, &m, &choose(&base.join("Files"), &base.join("Uploads")));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(same.map(|r| r.storage_paths), Err(format!("install_folder_conflict: {}", folder(&base.join("Files")))));
        assert!(nested.as_ref().is_err_and(|e| e.starts_with("install_folder_conflict: ")), "{nested:?}");
        assert_eq!(apart.map(|r| r.storage_paths), Ok(choose(&base.join("Files"), &base.join("Uploads"))));
    }

    #[test]
    fn a_folder_inside_a_library_or_the_konak_home_is_refused() {
        crate::records::tests::no_sensitive_folders();
        let mut paths = crate::settings::tests::temp_paths("chosen-overlap");
        let base = outside("chosen-overlap");
        paths.media = base.join("Media");
        // Another installed app keeps its files in `<base>\Other`.
        state_with(&[("vaultwarden", "git")]).save(&paths);
        let mut other = records::from_catalog(catalog::get("vaultwarden").unwrap());
        other.definition.definition_mut().storage.insert("FILES".into(), catalog::Storage::Content { owner: 1000, mode: "0750".into() });
        other.storage_paths = [("FILES".to_string(), base.join("Other").to_string_lossy().into_owned())].into_iter().collect();
        records::save(&paths, &other).unwrap();
        // Backups go to `<base>\Store\Backups`: a content folder holding them breaks every backup run.
        let location = base.join("Store").join("Backups");
        std::fs::create_dir_all(&location).unwrap();
        crate::settings::update(&paths, |s| s.backup.location = Some(location.to_string_lossy().into_owned())).unwrap();
        let m = with_all_roles();
        let try_folder = |p: &std::path::Path| new_record(&paths, &m, &content_choice("NC_FILES", p).content).map(|_| ());
        let conflict = |p: &std::path::Path| Err(format!("install_folder_conflict: {}", p.display()));
        let cases = [
            (location.clone(), "the backup location"),
            (base.join("Store"), "above the backup location"),
            (location.join("x"), "inside the backup location"),
            (paths.media.join("Films"), "inside a library"),
            (base.clone(), "above a library"),
            (paths.home.join("files"), "inside Konak's home"),
            (std::env::temp_dir(), "above Konak's home"),
            (base.join("Other"), "another app's folder"),
            (base.join("Other").join("sub"), "inside another app's folder"),
        ];
        let got: Vec<_> = cases.iter().map(|(p, why)| (try_folder(p), conflict(p), *why)).collect();
        let fine = try_folder(&base.join("Cloud"));
        let relative = new_record(&paths, &m, &[("NC_FILES".to_string(), r"Cloud\files".to_string())].into_iter().collect()).map(|_| ());
        let not_content = new_record(&paths, &m, &content_choice("MEDIA_DIR", &base.join("Cloud")).content).map(|_| ());
        // A drive root, and a path at or below a file, are no folder for an app (the wizard's
        // check refuses both; the install refuses them too).
        let root = new_record(&paths, &m, &[("NC_FILES".to_string(), r"C:\".to_string())].into_iter().collect()).map(|_| ());
        std::fs::write(base.join("a-file"), "x").unwrap();
        let file = try_folder(&base.join("a-file"));
        let below_file = try_folder(&base.join("a-file").join("sub"));
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&paths.home);
        for (got, want, why) in got {
            assert_eq!(got, want, "{why}");
        }
        assert_eq!(fine, Ok(()));
        assert_eq!(relative, Err(r"install_folder_invalid: Cloud\files".to_string()));
        assert_eq!(not_content, Err(format!("install_folder_invalid: {}", base.join("Cloud").display())));
        assert_eq!(root, Err(r"install_folder_invalid: C:\".to_string()));
        assert_eq!(file, Err(format!("install_folder_invalid: {}", base.join("a-file").display())));
        assert_eq!(below_file, Err(format!("install_folder_invalid: {}", base.join("a-file").join("sub").display())));
    }

    /// The content root itself, a folder above it, and another catalog app's default folder (or a
    /// folder inside it) are refused, installed or not: that app's later default install would
    /// share the files. A folder of its own under the root is fine, as is the app's own default.
    #[test]
    fn a_folder_on_the_content_root_or_another_apps_default_is_refused() {
        crate::records::tests::no_sensitive_folders();
        let mut paths = crate::settings::tests::temp_paths("chosen-root");
        let base = outside("chosen-root");
        paths.data = base.join("Data");
        let m = with_all_roles();
        let other = paths.data.join(catalog::get("vaultwarden").unwrap().default_name());
        let try_folder = |p: &std::path::Path| new_record(&paths, &m, &content_choice("NC_FILES", p).content).map(|_| ());
        let conflict = |p: &std::path::Path| Err(format!("install_folder_conflict: {}", p.display()));
        let cases = [(paths.data.clone(), "the content root"), (base.clone(), "above the content root"), (other.clone(), "another app's default folder"), (other.join("sub"), "inside another app's default folder")];
        let got: Vec<_> = cases.iter().map(|(p, why)| (try_folder(p), conflict(p), *why)).collect();
        let own_name = try_folder(&paths.data.join("My Cloud"));
        let own_default = try_folder(&paths.data.join("nextcloud"));
        let _ = std::fs::remove_dir_all(&paths.home);
        for (got, want, why) in got {
            assert_eq!(got, want, "{why}");
        }
        assert_eq!(own_name, Ok(()));
        assert_eq!(own_default, Ok(()));
    }

    /// An app removed with its data kept is not installed, but its record keeps its folder, where
    /// its files still are and where a reinstall mounts it again: no other app may get it.
    #[test]
    fn a_kept_apps_folder_is_refused() {
        crate::records::tests::no_sensitive_folders();
        let paths = crate::settings::tests::temp_paths("chosen-kept");
        let base = outside("chosen-kept");
        let mut kept = records::from_catalog(catalog::get("vaultwarden").unwrap());
        kept.definition.definition_mut().storage.insert("FILES".into(), catalog::Storage::Content { owner: 1000, mode: "0750".into() });
        kept.storage_paths = [("FILES".to_string(), base.join("Kept").to_string_lossy().into_owned())].into_iter().collect();
        records::save(&paths, &kept).unwrap();
        let m = with_all_roles();
        let got = new_record(&paths, &m, &content_choice("NC_FILES", &base.join("Kept").join("x")).content).map(|_| ());
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(got, Err(format!("install_folder_conflict: {}", base.join("Kept").join("x").display())));
    }

    /// The missing folders above a chosen one get no case-sensitive flag; only the chosen folder
    /// gets it (`create_dirs_case_sensitive` with the folder as its top).
    /// A chosen folder that is already there and empty (the folder picker's "New folder") gets the
    /// case-sensitive flag as well; one holding files is left as it is.
    #[test]
    fn an_existing_empty_chosen_folder_is_made_case_sensitive() {
        let paths = crate::settings::tests::temp_paths("chosen-existing-empty");
        let base = outside("chosen-existing-empty");
        let (empty, used) = (base.join("New folder"), base.join("Used"));
        std::fs::create_dir_all(&empty).unwrap();
        std::fs::create_dir_all(&used).unwrap();
        std::fs::write(used.join("a.txt"), "user file").unwrap();
        let m = with_all_roles();
        std::fs::create_dir_all(&paths.media).unwrap();
        let _ = crate::paths::take_case_flag_failure();
        let spec = mount_spec(&paths, &m, None, &content_choice("NC_FILES", &empty).content, true);
        let used_spec = mount_spec(&paths, &m, None, &content_choice("NC_FILES", &used).content, true);
        // Settable here at all? A fresh folder tells (the dev PC's temp dir is NTFS).
        let probe = base.join("probe");
        std::fs::create_dir_all(&probe).unwrap();
        let settable = crate::paths::set_case_sensitive(&probe);
        let files = |dir: &std::path::Path| {
            std::fs::write(dir.join("X"), "upper").unwrap();
            std::fs::write(dir.join("x"), "lower").unwrap();
            std::fs::read_dir(dir).unwrap().flatten().filter(|e| e.path().is_file() && e.file_name().len() == 1).count()
        };
        let (empty_files, used_files) = (files(&empty), files(&used));
        let _ = std::fs::remove_dir_all(&paths.home);
        let _ = std::fs::remove_dir_all(&base);
        assert!(spec.is_ok() && used_spec.is_ok(), "{spec:?} {used_spec:?}");
        if settable.is_ok() {
            assert_eq!(empty_files, 2, "the empty chosen folder is case-sensitive");
        } else {
            eprintln!("case flag not settable here: {settable:?}");
        }
        assert_eq!(used_files, 1, "a folder holding files is left as it is");
    }

    /// G2: a new install's chosen content folder that is empty (the picker's "New folder") gets the
    /// private permissions in place of its own; one holding files keeps its permissions.
    #[test]
    fn an_empty_chosen_folder_is_made_private_and_a_used_one_is_not() {
        let paths = crate::settings::tests::temp_paths("chosen-private");
        let base = outside("chosen-private");
        let (empty, used) = (base.join("New folder"), base.join("Used"));
        std::fs::create_dir_all(&empty).unwrap();
        std::fs::create_dir_all(&used).unwrap();
        std::fs::write(used.join("a.txt"), "user file").unwrap();
        let used_before = crate::paths::dacl(&used);
        let m = with_all_roles();
        std::fs::create_dir_all(&paths.media).unwrap();
        let spec = mount_spec(&paths, &m, None, &content_choice("NC_FILES", &empty).content, true);
        let used_spec = mount_spec(&paths, &m, None, &content_choice("NC_FILES", &used).content, true);
        let (empty_acl, used_after) = (crate::paths::dacl(&empty), crate::paths::dacl(&used));
        let _ = std::fs::remove_dir_all(&paths.home);
        let _ = std::fs::remove_dir_all(&base);
        assert!(spec.is_ok() && used_spec.is_ok(), "{spec:?} {used_spec:?}");
        let u = crate::pipe::written_sid(&crate::pipe::current_user_sid().unwrap());
        assert_eq!(empty_acl, format!("D:PAI(A;OICI;FA;;;{u})(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"));
        assert_eq!(used_before, used_after, "a folder holding files keeps its permissions");
    }

    /// Only the PC's own memory refuses an install; WSL's smaller share (about half by default) is a
    /// warning, and an unknown measure lets it go on.
    #[test]
    fn memory_is_refused_only_by_the_pcs_own_memory() {
        assert_eq!(memory_fit(8192, Some(12_000), Some(6_000)), MemoryFit::WslShort, "a 12 GB PC, WSL at half");
        assert_eq!(memory_fit(8192, Some(6_000), Some(3_000)), MemoryFit::Low);
        assert_eq!(memory_fit(8192, Some(16_000), Some(9_000)), MemoryFit::Fits);
        assert_eq!(memory_fit(8192, None, None), MemoryFit::Fits);
        assert_eq!(memory_fit(8192, Some(12_000), None), MemoryFit::Fits);
        let paths = crate::settings::tests::temp_paths("memory-allows");
        let installed = State::load(&paths).apps.is_empty();
        let r = memory_allows(&paths, "jellyfin");
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(installed && r.is_ok(), "this PC has the memory jellyfin needs: {r:?}");
    }

    /// Two new installs that run at once never take folders that share files: the second sees the
    /// first one's folders while it runs (its record is not saved yet), and is free once it ended.
    #[test]
    fn a_running_install_holds_its_folders() {
        crate::records::tests::no_sensitive_folders();
        let paths = crate::settings::tests::temp_paths("install-claims");
        let base = outside("install-claims");
        // Ids of their own: the claims are process-wide, and other tests install the catalog apps.
        let mut m = with_all_roles();
        m.definition_mut().id = "claims-first".into();
        let mut other = m.clone();
        other.definition_mut().id = "claims-other".into();
        let first = new_record(&paths, &m, &content_choice("NC_FILES", &base.join("Shared")).content).unwrap();
        let second = new_record(&paths, &other, &content_choice("NC_FILES", &base.join("Shared").join("inner")).content).unwrap();
        let (first_choice, second_choice) = (content_choice("NC_FILES", &base.join("Shared")).content, content_choice("NC_FILES", &base.join("Shared").join("inner")).content);
        let held = claim_folders(&paths, &m, &first_choice, &first).unwrap();
        let clash = claim_folders(&paths, &other, &second_choice, &second).map(|_| ());
        drop(held);
        let free = claim_folders(&paths, &other, &second_choice, &second).map(|_| ());
        let _ = std::fs::remove_dir_all(&paths.home);
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(clash, Err(format!("install_folder_conflict: {}", base.join("Shared").join("inner").display())));
        assert_eq!(free, Ok(()));
    }

    /// A junction swapped in at a new install's chosen folder between its checks and its mount is
    /// refused before anything is made (`install_folder_moved`). An installed app is never refused
    /// for where its folder leads: a later re-point of the junction mounts at start.
    #[test]
    fn a_folder_swapped_for_a_junction_during_its_install_is_not_mounted() {
        crate::records::tests::no_sensitive_folders();
        let paths = crate::settings::tests::temp_paths("chosen-swapped");
        let base = outside("chosen-swapped");
        let (chosen, elsewhere) = (base.join("Cloud"), base.join("Secrets"));
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::create_dir_all(&paths.media).unwrap();
        // An id of its own: the claims are process-wide, and other tests install the catalog apps.
        let mut m = with_all_roles();
        m.definition_mut().id = "swapped-test".into();
        let choice = content_choice("NC_FILES", &chosen).content;
        let rec = new_record(&paths, &m, &choice).unwrap();
        let claim = claim_folders(&paths, &m, &choice, &rec).unwrap();
        let made = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&chosen).arg(&elsewhere).output().unwrap();
        let at_install = mount_spec(&paths, &m, None, &choice, true);
        drop(claim);
        let at_start = mount_spec(&paths, &m, Some(&choice), &BTreeMap::new(), true);
        let _ = std::fs::remove_dir(&chosen);
        let _ = std::fs::remove_dir_all(&paths.home);
        let _ = std::fs::remove_dir_all(&base);
        assert!(made.status.success(), "{made:?}");
        assert_eq!(at_install, Err(format!("install_folder_moved: {}", chosen.display())));
        assert!(at_start.is_ok(), "a re-pointed junction is not refused at start: {at_start:?}");
    }

    /// The pinned places an earlier build kept are deleted at start, so no app stays locked out.
    #[test]
    fn an_old_folder_places_file_is_deleted() {
        let paths = crate::settings::tests::temp_paths("places-dropped");
        let file = paths.home.join("folder-places.json");
        std::fs::write(&file, "{}").unwrap();
        records::drop_places_file(&paths);
        let gone = !file.exists();
        records::drop_places_file(&paths);
        let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(gone);
        assert_eq!(log.matches("folder-places.json").count(), 1, "one log line, only when there was a file: {log}");
    }

    #[test]
    fn missing_parents_of_a_chosen_folder_are_made_plainly() {
        let paths = crate::settings::tests::temp_paths("chosen-parents");
        let base = outside("chosen-parents");
        let chosen = base.join("New").join("Deep").join("Files");
        let m = with_all_roles();
        std::fs::create_dir_all(&paths.media).unwrap();
        let _ = crate::paths::take_case_flag_failure();
        let spec = mount_spec(&paths, &m, None, &content_choice("NC_FILES", &chosen).content, true);
        let failure = crate::paths::take_case_flag_failure();
        let files = |dir: &std::path::Path| {
            std::fs::write(dir.join("X"), "upper").unwrap();
            std::fs::write(dir.join("x"), "lower").unwrap();
            std::fs::read_dir(dir).unwrap().flatten().filter(|e| e.path().is_file()).count()
        };
        let (new, deep, leaf) = (files(&base.join("New")), files(&base.join("New").join("Deep")), files(&chosen));
        let _ = std::fs::remove_dir_all(&paths.home);
        let _ = std::fs::remove_dir_all(&base);
        assert!(spec.is_ok(), "{spec:?}");
        assert_eq!((new, deep), (1, 1), "parents are plain Windows folders");
        if failure.is_none() {
            assert_eq!(leaf, 2, "the chosen folder is case-sensitive");
        } else {
            eprintln!("case flag not settable here: {failure:?}");
        }
    }

    #[test]
    fn a_chosen_name_is_validated_and_kept() {
        let paths = set_up("chosen-name");
        let asked = std::cell::RefCell::new(vec![]);
        let pick = |_: &State, name: &str, exact: bool| {
            asked.borrow_mut().push((name.to_string(), exact));
            Ok((name.to_string(), reserve(&paths, "nextcloud", name)?))
        };
        let named = |name: &str| InstallChoices { name: Some(name.into()), ..Default::default() };
        let ok = |_: &Manifest, _: &str, _: bool, _: WebPorts, _: &BTreeMap<String, String>| Ok(());
        let bad = install_with(&paths, "nextcloud", &named("Media-Box"), &pick, &ok, &created, &no_hook);
        let reserved = install_with(&paths, "nextcloud", &named("konak"), &pick, &ok, &created, &no_hook);
        let kept = install_with(&paths, "nextcloud", &named("media-box"), &pick, &ok, &created, &no_hook);
        let listed = State::try_load(&paths).unwrap().apps;
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(bad.map(|a| a.app.name), Err("invalid_name".to_string()));
        assert_eq!(reserved.map(|a| a.app.name), Err("name_reserved".to_string()));
        assert_eq!(kept.map(|a| a.app.name), Ok("media-box".to_string()));
        assert_eq!(*asked.borrow(), [("media-box".to_string(), true)], "only a valid name is asked for, as it is");
        assert_eq!(listed.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), ["media-box"]);
    }

    #[test]
    fn backup_content_is_saved_only_after_success() {
        let paths = set_up("chosen-backup");
        let choices = InstallChoices { backup_content: Some(true), ..Default::default() };
        let failing = |_: &Manifest, _: &str, _: bool, _: WebPorts, _: &BTreeMap<String, String>| Err("nextcloud did not answer on / within 300 seconds".to_string());
        let ok = |_: &Manifest, _: &str, _: bool, _: WebPorts, _: &BTreeMap<String, String>| Ok(());
        let failed = install_with(&paths, "nextcloud", &choices, &take(&paths, "nextcloud"), &failing, &created, &no_hook);
        let after_failure = paths.home.join("settings.json").exists();
        let done = install_with(&paths, "nextcloud", &choices, &take(&paths, "nextcloud"), &ok, &created, &no_hook);
        let content = crate::settings::load(&paths).backup.include.content;
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(failed.is_err());
        assert!(!after_failure, "a failed install leaves the settings untouched");
        assert!(done.is_ok(), "{done:?}");
        assert_eq!(content, ["nextcloud"]);
    }

    /// A repair (the app is installed) never applies a backup choice: the wizard is for new installs,
    /// and the user's settings for an installed app are changed in Settings only.
    #[test]
    fn a_repair_leaves_the_backup_choice_alone() {
        let paths = set_up("repair-backup");
        let ok = |_: &Manifest, _: &str, _: bool, _: WebPorts, _: &BTreeMap<String, String>| Ok(());
        install_with(&paths, "nextcloud", &InstallChoices::default(), &take(&paths, "nextcloud"), &ok, &created, &no_hook).unwrap();
        let repaired = install_with(&paths, "nextcloud", &InstallChoices { backup_content: Some(true), ..Default::default() }, &take(&paths, "nextcloud"), &ok, &created, &no_hook);
        let content = crate::settings::load(&paths).backup.include.content;
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(repaired.is_ok(), "{repaired:?}");
        assert!(content.is_empty(), "{content:?}");
    }

    /// The wizard's box starts ticked when the app's files are already in backups (a removal leaves
    /// the setting): unticked, they go out again, so the summary's "Not included" is true. No choice
    /// (MCP, the startup re-render) leaves the setting as it is.
    #[test]
    fn backup_content_false_takes_the_app_out_and_none_leaves_it() {
        let ok = |_: &Manifest, _: &str, _: bool, _: WebPorts, _: &BTreeMap<String, String>| Ok(());
        let run = |tag: &str, choice: Option<bool>| {
            let paths = set_up(tag);
            crate::settings::update(&paths, |s| s.backup.include.content = vec!["jellyfin".into(), "nextcloud".into()]).unwrap();
            let done = install_with(&paths, "nextcloud", &InstallChoices { backup_content: choice, ..Default::default() }, &take(&paths, "nextcloud"), &ok, &created, &no_hook);
            let content = crate::settings::load(&paths).backup.include.content;
            let _ = std::fs::remove_dir_all(&paths.home);
            assert!(done.is_ok(), "{done:?}");
            content
        };
        assert_eq!(run("chosen-backup-off", Some(false)), ["jellyfin"]);
        assert_eq!(run("chosen-backup-none", None), ["jellyfin", "nextcloud"]);
    }

    /// The install writes the settings only when its backup choice changes them, and never over a
    /// settings file it cannot read: saving the defaults would lose the user's location, schedule
    /// and selection, which could still be fixed by hand. The install itself succeeds.
    #[test]
    fn backup_content_writes_only_a_change_and_never_over_unreadable_settings() {
        let ok = |_: &Manifest, _: &str, _: bool, _: WebPorts, _: &BTreeMap<String, String>| Ok(());
        let paths = set_up("chosen-backup-same");
        let unchanged = install_with(&paths, "nextcloud", &InstallChoices { backup_content: Some(false), ..Default::default() }, &take(&paths, "nextcloud"), &ok, &created, &no_hook);
        let written = paths.home.join("settings.json").exists();
        let _ = std::fs::remove_dir_all(&paths.home);
        let paths = set_up("chosen-backup-damaged");
        std::fs::write(paths.home.join("settings.json"), b"{\"backup\": {\"location\": \"D:\\\\Backups\"").unwrap();
        let damaged = install_with(&paths, "nextcloud", &InstallChoices { backup_content: Some(true), ..Default::default() }, &take(&paths, "nextcloud"), &ok, &created, &no_hook);
        let left = std::fs::read(paths.home.join("settings.json")).unwrap();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(unchanged.is_ok() && damaged.is_ok(), "{unchanged:?} {damaged:?}");
        assert!(!written, "nothing to change, nothing written");
        assert_eq!(left, b"{\"backup\": {\"location\": \"D:\\\\Backups\"", "the damaged file stays as it was");
    }

    /// A backup choice whose save fails (the settings file cannot be written) does not undo or fail
    /// an install that succeeded: the app is installed, and the choice can be made in Settings.
    #[test]
    fn a_failed_settings_save_after_the_install_still_succeeds() {
        let ok = |_: &Manifest, _: &str, _: bool, _: WebPorts, _: &BTreeMap<String, String>| Ok(());
        let paths = set_up("chosen-backup-unwritable");
        crate::settings::update(&paths, |s| s.backup.include.content = vec!["jellyfin".into()]).unwrap();
        let file = paths.home.join("settings.json");
        let before = std::fs::read(&file).unwrap();
        let mut perms = std::fs::metadata(&file).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&file, perms.clone()).unwrap();
        let done = install_with(&paths, "nextcloud", &InstallChoices { backup_content: Some(true), ..Default::default() }, &take(&paths, "nextcloud"), &ok, &created, &no_hook);
        let after = std::fs::read(&file).unwrap();
        let listed = State::try_load(&paths).unwrap().apps.iter().map(|a| a.id.clone()).collect::<Vec<_>>();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        let _ = std::fs::set_permissions(&file, perms);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(done.map(|d| d.note), Ok(Some("install_backup_choice_not_saved".to_string())), "the install says the choice was not saved");
        assert_eq!(listed, ["nextcloud"]);
        assert_eq!(after, before, "the save failed, so the file is as it was");
    }

    /// Before the containers start, the install writes in each content folder as the app's user
    /// (inside the distro, through its mount): a folder the app cannot write in (one an elevated
    /// program made at C:\ root) stops the install with `install_folder_not_writable: <folder>`,
    /// where the Windows-side check had said it was fine.
    #[test]
    fn a_content_folder_the_app_cannot_write_in_stops_the_install() {
        let paths = set_up("probe-mounts");
        let m = catalog::get("nextcloud").unwrap();
        let chosen: BTreeMap<String, String> = [("NC_FILES".to_string(), r"C:\KonakTest".to_string())].into();
        let calls = std::cell::RefCell::new(vec![]);
        let answer = |ok: bool| {
            let calls = &calls;
            move |script: &str, args: &[&str]| {
                calls.borrow_mut().push((script == PROBE_SH, args.iter().map(|a| a.to_string()).collect::<Vec<_>>()));
                if ok { ran_ok() } else { shell::Out { ok: false, code: Some(7), text: "mkdir: Permission denied\nnot writable: nc_files\n".into() } }
            }
        };
        let refused = probe_mounts(&paths, m, &chosen, &answer(false));
        let fine = probe_mounts(&paths, m, &chosen, &answer(true));
        // A drive that writes but keeps no case (exFAT, a share) is told apart.
        let no_case = probe_mounts(&paths, m, &chosen, &|_: &str, _: &[&str]| shell::Out { ok: false, code: Some(7), text: "no case: nc_files
".into() });
        let no_content = probe_mounts(&paths, catalog::get("vaultwarden").unwrap(), &BTreeMap::new(), &answer(false));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(refused, Err(r"install_folder_not_writable: C:\KonakTest".to_string()));
        assert_eq!(fine, Ok(()));
        assert_eq!(no_case, Err(r"install_folder_no_case: C:\KonakTest".to_string()));
        assert_eq!(no_content, Ok(()), "nothing to probe");
        let calls = calls.borrow();
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert!(calls[0].0);
        assert_eq!(calls[0].1, ["nextcloud", "33", "33", "nc_files"]);
    }

    #[test]
    fn backup_content_joins_a_selection_of_apps_but_leaves_all_apps_alone() {
        let ok = |_: &Manifest, _: &str, _: bool, _: WebPorts, _: &BTreeMap<String, String>| Ok(());
        let choices = InstallChoices { backup_content: Some(true), ..Default::default() };
        let run = |tag: &str, apps: &[&str]| {
            let paths = set_up(tag);
            crate::settings::update(&paths, |s| s.backup.include.apps = apps.iter().map(|a| a.to_string()).collect()).unwrap();
            let done = install_with(&paths, "nextcloud", &choices, &take(&paths, "nextcloud"), &ok, &created, &no_hook);
            let include = crate::settings::load(&paths).backup.include;
            let _ = std::fs::remove_dir_all(&paths.home);
            assert!(done.is_ok(), "{done:?}");
            (include.apps, include.content)
        };
        let (all, all_content) = run("chosen-backup-all", &[]);
        let (some, some_content) = run("chosen-backup-some", &["jellyfin"]);
        assert_eq!((all, all_content), (Vec::<String>::new(), vec!["nextcloud".to_string()]));
        assert_eq!((some, some_content), (vec!["jellyfin".to_string(), "nextcloud".to_string()], vec!["nextcloud".to_string()]));
    }

    #[test]
    fn a_failed_install_removes_only_an_empty_folder_it_made() {
        crate::records::tests::no_sensitive_folders();
        let paths = set_up("chosen-cleanup");
        let base = outside("chosen-cleanup");
        let failing_with = |file: bool| {
            move |_: &Manifest, _: &str, _: bool, _: WebPorts, f: &BTreeMap<String, String>| -> Result<(), String> {
                // As `mount_spec` makes the folder; the app may write into it before it fails.
                let dir = std::path::Path::new(&f["NC_FILES"]);
                std::fs::create_dir_all(dir).unwrap();
                if file {
                    std::fs::write(dir.join("photo.jpg"), "user file").unwrap();
                }
                Err("nextcloud did not answer on / within 300 seconds".into())
            }
        };
        let install = |folder: &std::path::Path, file: bool| install_with(&paths, "nextcloud", &content_choice("NC_FILES", folder), &take(&paths, "nextcloud"), &failing_with(file), &created, &no_hook);
        let (empty, used, existing) = (base.join("Empty"), base.join("Used"), base.join("Existing"));
        std::fs::create_dir_all(&existing).unwrap();
        // Folders made above the chosen one go too, while empty; the parent that was there stays.
        let deep = base.join("New").join("Deeper").join("Files");
        let results = [install(&empty, false), install(&used, true), install(&existing, false), install(&deep, false)];
        let left = (empty.exists(), used.join("photo.jpg").is_file(), existing.is_dir());
        let parents = (base.join("New").exists(), base.is_dir());
        let _ = std::fs::remove_dir_all(&paths.home);
        let _ = std::fs::remove_dir_all(&base);
        assert!(results.iter().all(Result::is_err), "{results:?}");
        assert_eq!(left, (false, true, true), "only the empty folder it made goes; files and a folder that was there stay");
        assert_eq!(parents, (false, true), "the empty parents it made go");
    }

    #[test]
    fn defaults_without_choices_match_today() {
        let paths = set_up("chosen-none");
        let asked = std::cell::RefCell::new(vec![]);
        let seen = std::cell::RefCell::new(BTreeMap::new());
        let pick = |_: &State, name: &str, exact: bool| {
            asked.borrow_mut().push((name.to_string(), exact));
            Ok((name.to_string(), reserve(&paths, "nextcloud", name)?))
        };
        let r = install_with(&paths, "nextcloud", &InstallChoices::default(), &pick, &|_, _, _, _, f| {
            *seen.borrow_mut() = f.clone();
            Ok(())
        }, &created, &no_hook);
        let rec = records::load(&paths, "nextcloud");
        let settings_written = paths.home.join("settings.json").exists();
        let _ = std::fs::remove_dir_all(&paths.home);
        let default: BTreeMap<String, String> = [("NC_FILES".to_string(), paths.data.join("nextcloud").to_string_lossy().into_owned())].into_iter().collect();
        assert_eq!(r.map(|a| a.app.name), Ok("nextcloud".to_string()));
        assert_eq!(*asked.borrow(), [("nextcloud".to_string(), false)], "the first free name from the default one");
        let Ok(Loaded::Known(rec)) = rec else { panic!("no record: {rec:?}") };
        assert_eq!(rec.storage_paths, default);
        assert_eq!(*seen.borrow(), default);
        assert!(!settings_written);
    }

    #[test]
    fn definition_prefers_the_record() {
        let paths = crate::settings::tests::temp_paths("def-record");
        let mut rec = crate::records::from_catalog(catalog::get("jellyfin").unwrap());
        rec.definition.definition_mut().compose = "services: {frozen: {}}".into();
        crate::records::save(&paths, &rec).unwrap();
        assert_eq!(definition(&paths, "jellyfin").unwrap().compose(), "services: {frozen: {}}");
    }

    #[test]
    fn definition_without_record_is_the_catalog() {
        let paths = crate::settings::tests::temp_paths("def-catalog");
        assert_eq!(definition(&paths, "jellyfin").unwrap(), catalog::get("jellyfin").unwrap().clone());
        assert_eq!(definition(&paths, "no-such-app"), Err("unknown_app".to_string()));
    }

    #[test]
    fn definition_of_an_installed_app_without_record_freezes_the_compose_it_runs() {
        let paths = crate::settings::tests::temp_paths("def-backfill");
        state_with(&[("jellyfin", "media")]).save(&paths);
        let installed = "services: {installed: {}}\n".to_string();
        let def = definition_with(&paths, "jellyfin", &|_| Ok((installed.clone(), Some(17150))));
        let rec = crate::records::load(&paths, "jellyfin");
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(def.map(|m| (m.compose().to_string(), m.port())), Ok((installed.clone(), 17150)));
        let Ok(Loaded::Known(rec)) = rec else { panic!("no record: {rec:?}") };
        assert_eq!((rec.revision, rec.definition.compose(), rec.definition.port()), (None, installed.as_str(), 17150));
    }

    /// The `.env`'s port is another record's (here a kept app's) or a running install's lease: no
    /// record, so no two record files hold one port; the catalog's entry, never rendered.
    #[test]
    fn definition_of_an_installed_app_makes_no_record_on_a_held_port() {
        let _t = port_test();
        let paths = crate::settings::tests::temp_paths("def-backfill-held");
        state_with(&[("jellyfin", "media")]).save(&paths);
        save_with_port(&paths, "nextcloud", 17181);
        let read = |port: u16| move |_: &str| -> Result<(String, Option<u16>), String> { Ok(("services: {installed: {}}
".to_string(), Some(port))) };
        let by_record = definition_with(&paths, "jellyfin", &read(17181));
        let by_lease = {
            let _lease = port_for_with(&paths, "immich", Some(17182), &high).unwrap();
            definition_with(&paths, "jellyfin", &read(17182))
        };
        let rec = crate::records::load(&paths, "jellyfin");
        let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(by_record.map(|m| m.port()), Ok(0));
        assert_eq!(by_lease.map(|m| m.port()), Ok(0));
        assert_eq!(rec, Ok(Loaded::Missing));
        assert!(log.contains("read failed: port 17181 held by nextcloud") && log.contains("port 17182 held by an install or restore that runs"), "{log}");
    }

    /// Without the port its `.env` holds there is no record: the catalog's entry, which has no port,
    /// so it is never rendered (`port_of`).
    #[test]
    fn definition_of_an_installed_app_without_a_port_makes_no_record() {
        let paths = crate::settings::tests::temp_paths("def-backfill-no-port");
        state_with(&[("jellyfin", "media")]).save(&paths);
        let def = definition_with(&paths, "jellyfin", &|_| Ok(("services: {installed: {}}\n".to_string(), None)));
        let rec = crate::records::load(&paths, "jellyfin");
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(def.as_ref().map(|m| m.port()), Ok(0));
        assert_eq!(def.and_then(|m| port_of(&m)), Err("install_no_port".to_string()));
        assert_eq!(rec, Ok(Loaded::Missing));
    }

    #[test]
    fn definition_of_an_installed_app_falls_back_to_the_catalog_when_the_read_fails() {
        let paths = crate::settings::tests::temp_paths("def-backfill-fail");
        state_with(&[("jellyfin", "media")]).save(&paths);
        let def = definition_with(&paths, "jellyfin", &|_| Err("distro down".into()));
        let rec = crate::records::load(&paths, "jellyfin");
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(def, Ok(catalog::get("jellyfin").unwrap().clone()));
        assert_eq!(rec, Ok(Loaded::Missing));
    }

    #[test]
    fn definition_refuses_newer_and_unreadable() {
        let paths = crate::settings::tests::temp_paths("def-refuse");
        write_newer_record(&paths, "jellyfin");
        write_record(&paths, "nextcloud", "{oops");
        assert_eq!(definition(&paths, "jellyfin"), Err("record_newer".to_string()));
        assert_eq!(definition(&paths, "nextcloud"), Err("record_unreadable".to_string()));
    }

    /// Item 45.15 (T6-b): an app whose record a newer Konak wrote can still be stopped, started,
    /// read (logs) and removed, offline (a fake distro): none of them needs its definition. Keep
    /// data leaves the record byte for byte; delete data removes it.
    #[test]
    fn a_newer_record_can_be_stopped_started_read_and_removed() {
        let paths = crate::settings::tests::temp_paths("newer-ops");
        state_with(&[("jellyfin", "movies")]).save(&paths);
        write_newer_record(&paths, "jellyfin");
        let file = paths.records_dir().join("jellyfin.json");
        let before = std::fs::read(&file).unwrap();
        let calls: std::rc::Rc<std::cell::RefCell<Vec<String>>> = Default::default();
        let c = calls.clone();
        let fake = shell::fake::distro(move |script, args| {
            if script != REMOVE_SH && script != crate::installer::STORAGE_SH && !args.is_empty() {
                c.borrow_mut().push(format!("compose {}", args.join(" ")));
            } else if !args.is_empty() {
                c.borrow_mut().push(format!("{} {}", script_name(script), args.join(" ")));
            }
            shell::Out { ok: true, code: Some(0), text: "web-1  | 2026-11-22T10:00:00Z hello\n".into() }
        });
        let stopped = stop(&paths, "jellyfin").map(|()| State::load(&paths).apps[0].stopped);
        let started = start(&paths, "jellyfin").map(|()| State::load(&paths).apps[0].stopped);
        let log = logs(&paths, "jellyfin", 10);
        let kept = remove(&paths, "jellyfin", false).map(|()| (State::load(&paths).apps.len(), std::fs::read(&file).ok()));
        let ran_before_delete = calls.borrow().len();
        state_with(&[("jellyfin", "movies")]).save(&paths);
        let deleted = remove(&paths, "jellyfin", true).map(|()| file.exists());
        drop(fake);
        let calls = calls.borrow().clone();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(stopped, Ok(true));
        assert_eq!(started, Ok(false));
        assert_eq!(log, Ok("web-1  | 2026-11-22T10:00:00Z hello".to_string()));
        assert_eq!(kept, Ok((0, Some(before))), "keep data keeps the newer record as it is");
        assert_eq!(deleted, Ok(false), "delete data removes it");
        assert_eq!(&calls[..2], ["remove jellyfin keep", "storage mounts-start jellyfin"], "{calls:?}");
        assert!(calls[..ran_before_delete].iter().any(|c| c.starts_with("compose jellyfin")), "{calls:?}");
        assert_eq!(&calls[ran_before_delete..], ["remove jellyfin --delete-data", "storage mounts-remove jellyfin", "storage app-delete jellyfin"], "{calls:?}");
    }

    #[test]
    fn serve_survives_newer_and_unreadable() {
        let paths = crate::settings::tests::temp_paths("serve-survive");
        write_newer_record(&paths, "jellyfin");
        write_record(&paths, "nextcloud", "{oops");
        assert_eq!(serve(&paths, "jellyfin").unwrap().port, 17150);
        // Its port cannot be read: nothing to route to (the catalog's entry has no port).
        assert_eq!(serve(&paths, "nextcloud"), None);
        assert_eq!(serve(&paths, "no-such-app"), None);
    }

    /// A record that turns unreadable keeps its app's route: a transient read error (a file another
    /// program holds a moment) must not drop the site and restart Caddy and mDNS twice. One whose
    /// JSON still reads but no longer decodes serves from its `definition`, as a newer record does.
    /// A record that is gone, or legacy, serves nothing.
    #[test]
    fn an_unreadable_record_keeps_its_route() {
        let paths = crate::settings::tests::temp_paths("serve-keeps");
        crate::records::save(&paths, &crate::records::from_catalog(&catalog::get("jellyfin").unwrap().with_port(17124))).unwrap();
        let good = serve(&paths, "jellyfin");
        write_record(&paths, "jellyfin", "{oops");
        let broken = serve(&paths, "jellyfin");
        crate::records::remove(&paths, "jellyfin").unwrap();
        let gone = serve(&paths, "jellyfin");
        write_record(&paths, "jellyfin", "{oops");
        let after_gone = serve(&paths, "jellyfin");
        let undecodable = format!(r#"{{"format":{},"revision":1,"definition":{{"port":17125,"health_path":"/h","https":true,"not_a_field":1}}}}"#, records::FORMAT);
        write_record(&paths, "nextcloud", &undecodable);
        let lenient = serve(&paths, "nextcloud");
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(good.as_ref().map(|s| s.port), Some(17124));
        assert_eq!(broken, good, "the route stays");
        assert_eq!((gone, after_gone), (None, None), "a removed record forgets it");
        assert_eq!(lenient.map(|s| (s.port, s.https)), Some((17125, true)));
    }

    /// Port 0 never reaches Caddy or the panel: a record without a port, or no record (the catalog's
    /// entry has none), serves nothing.
    #[test]
    fn serve_needs_a_port() {
        let paths = crate::settings::tests::temp_paths("serve-port");
        crate::records::save(&paths, &crate::records::from_catalog(catalog::get("jellyfin").unwrap())).unwrap();
        crate::records::save(&paths, &crate::records::from_catalog(&catalog::get("nextcloud").unwrap().with_port(17123))).unwrap();
        let got = (serve(&paths, "jellyfin"), serve(&paths, "immich"), serve(&paths, "nextcloud").map(|s| s.port));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(got, (None, None, Some(17123)));
    }

    #[test]
    fn health_failures_are_told_from_other_install_errors() {
        assert!(INSTALL_SH.contains(r#"echo "$id did not answer on $health within $timeout seconds""#), "the message health_failed looks for");
        assert!(health_failed("install of immich failed: curl: (7) ...\nimmich did not answer on /api/server/ping within 300 seconds"));
        assert!(health_failed(&windows_side_check("immich", 1, std::time::Duration::ZERO).unwrap_err()));
        assert!(!health_failed("install of immich failed: Error response from daemon: pull access denied"));
        assert!(rate_limited("Error response from daemon: toomanyrequests: You have reached your unauthenticated pull rate limit."));
        assert!(rate_limited("pulling image: 429 Too Many Requests"));
        assert!(!rate_limited("Error response from daemon: pull access denied"));
    }

    #[test]
    fn name_validation() {
        let s = state_with(&[("jellyfin", "movies"), ("immich", "photos")]);
        assert!(validate_name(&s, "jellyfin", "films").is_ok());
        assert!(validate_name(&s, "jellyfin", "movies").is_ok(), "keeping its own name");
        assert_eq!(validate_name(&s, "jellyfin", "photos").unwrap_err(), "name_in_use");
        assert_eq!(validate_name(&s, "jellyfin", "konak").unwrap_err(), "name_reserved");
        for bad in ["", "Movies", "-a", "a-", "a.b", "a b", &"x".repeat(64)] {
            assert_eq!(validate_name(&s, "jellyfin", bad).unwrap_err(), "invalid_name", "{bad}");
        }
    }

    #[test]
    fn check_name_refuses_an_installed_apps_name() {
        let paths = crate::settings::tests::temp_paths("check-name");
        state_with(&[("jellyfin", "movies")]).save(&paths);
        let taken = check_name(&paths, "movies");
        let invalid = check_name(&paths, "Movies");
        let reserved = check_name(&paths, HOME_NAME);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(taken.unwrap_err(), "name_in_use");
        assert_eq!(invalid.unwrap_err(), "invalid_name");
        assert_eq!(reserved.unwrap_err(), "name_reserved");
    }

    #[test]
    fn the_suggested_name_is_the_first_free_one() {
        let taken = |n: &str| match n {
            "cloud" => Err("name_taken_on_lan".to_string()),
            "cloud-2" => Err("name_in_use".to_string()),
            _ => Ok(()),
        };
        assert_eq!(suggest_name_with("cloud", &taken).as_deref(), Some("cloud-3"));
        assert_eq!(suggest_name_with("git", &taken).as_deref(), Some("git"));
        // All five taken, or the LAN cannot be asked: none (the wizard's check of the default says why).
        assert_eq!(suggest_name_with("cloud", &|_| Err("name_taken_on_lan".into())), None);
        assert_eq!(suggest_name_with("cloud", &|_| Err("no_lan_ip".into())), None);
    }

    #[test]
    fn claim_is_not_recorded_when_the_rerender_fails() {
        let home = std::env::temp_dir().join(format!("konak-claim-test-{}", std::process::id()));
        let paths = Paths { home: home.clone(), distro: "konak-nonexistent".into(), bin: home.join("bin"), media: home.join("m"), photos: home.join("p"), data: home.join("d") };
        let mut s = State::default();
        s.apps.push(InstalledApp { id: "nextcloud".into(), name: "git".into(), installed_unix: 1, claimed: false, stopped: false, last_update: None, skipped_revision: None });
        s.save(&paths);
        let not_installed = claim(&paths, "immich").unwrap_err();
        // Item 45.5: its install record with its port (without one the claim fails before any
        // render, `install_no_port`), and a fake distro whose every script fails with a known text,
        // so the re-render with claimed_env fails for that reason (no wsl.exe runs).
        records::save(&paths, &records::from_catalog(&catalog::get("nextcloud").unwrap().with_port(17110))).unwrap();
        let fake = shell::fake::distro(|_, _| shell::Out { ok: false, code: Some(1), text: "fake distro refused".into() });
        let failed = claim(&paths, "nextcloud");
        drop(fake);
        let after = State::load(&paths);
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(not_installed, "not_installed");
        assert_eq!(failed, Err("storage_mounts_failed: fake distro refused".to_string()));
        assert!(!after.apps[0].claimed, "claimed only after a successful re-render");
    }

    fn heartbeat_on(paths: &Paths, ports: WebPorts) {
        let hb = serde_json::json!({"last_tick_unix": now(), "lan_ip": null, "web_ports": ports});
        std::fs::write(paths.supervisor_file(), hb.to_string()).unwrap();
    }

    /// A LAN IP change while a claim renders: an IP run that started before the claim (the app still
    /// unclaimed, so left out) may record the new IP after it. The claim renders the app again for the
    /// new IP itself, so the app ends with it whatever that run records. Without a change, one render.
    #[test]
    fn a_claimed_app_ends_with_the_new_lan_ip_when_an_ip_run_overlaps_the_claim() {
        let paths = crate::settings::tests::temp_paths("claim-lan-ip");
        let mut s = State { rendered_lan_ip: Some("192.168.1.5".into()), ..State::default() };
        s.apps.push(InstalledApp { id: "nextcloud".into(), name: "cloud".into(), installed_unix: 1, claimed: false, stopped: false, last_update: None, skipped_revision: None });
        s.save(&paths);
        heartbeat_ip(&paths, Some("192.168.1.5"));
        // Each render reads the LAN IP of its moment from the heartbeat, as `render_app` does.
        let renders = std::cell::RefCell::new(vec![]);
        let steady = claim_with(&paths, "nextcloud", &|_, again| {
            renders.borrow_mut().push((crate::services::render_lan_ip(&paths).unwrap(), again));
            Ok(())
        });
        let steady_renders = renders.take();
        let moving = |_: WebPorts, again: bool| {
            renders.borrow_mut().push((crate::services::render_lan_ip(&paths).unwrap(), again));
            if !again {
                // The supervisor sees the new IP and starts its run, with the app still unclaimed.
                heartbeat_ip(&paths, Some("10.0.0.7"));
            }
            Ok(())
        };
        let moved = claim_with(&paths, "nextcloud", &moving);
        // That run ends after the claim and records the new IP.
        update_state(&paths, |s| s.rendered_lan_ip = Some("10.0.0.7".into())).unwrap();
        let after = State::load(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!((steady, moved), (Ok(()), Ok(())));
        assert_eq!(steady_renders, [(Some("192.168.1.5".to_string()), false)]);
        assert!(after.apps[0].claimed);
        let last = renders.borrow().last().cloned();
        assert_eq!(last, Some((Some("10.0.0.7".to_string()), true)), "{:?}", renders.borrow());
        assert_eq!(after.rendered_lan_ip.as_deref(), Some("10.0.0.7"));
    }

    /// The claim's second render for a new LAN IP fails while an IP run records the new IP: the claim
    /// clears the record again, so the supervisor renders the app at its next tick.
    #[test]
    fn a_failed_claim_render_for_a_new_lan_ip_leaves_the_record_stale() {
        let paths = crate::settings::tests::temp_paths("claim-lan-ip-fail");
        let mut s = State { rendered_lan_ip: Some("192.168.1.5".into()), ..State::default() };
        s.apps.push(InstalledApp { id: "nextcloud".into(), name: "cloud".into(), installed_unix: 1, claimed: false, stopped: false, last_update: None, skipped_revision: None });
        s.save(&paths);
        heartbeat_ip(&paths, Some("192.168.1.5"));
        let failing = |_: WebPorts, again: bool| {
            if !again {
                heartbeat_ip(&paths, Some("10.0.0.7"));
                return Ok(());
            }
            // The supervisor's run, without this app, ends meanwhile and records the new IP.
            update_state(&paths, |s| s.rendered_lan_ip = Some("10.0.0.7".into())).unwrap();
            Err("busy".to_string())
        };
        let r = claim_with(&paths, "nextcloud", &failing);
        let after = State::load(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r, Ok(()), "the claim stands");
        assert!(after.apps[0].claimed);
        assert_eq!(after.rendered_lan_ip, None);
    }

    #[test]
    fn a_claim_that_overlaps_a_port_switch_ends_with_the_active_ports() {
        // 02 finding 2: rendered for 18080, the supervisor switches to 80/443 meanwhile and skips
        // the still unclaimed app.
        let home = std::env::temp_dir().join(format!("konak-claim-switch-{}", std::process::id()));
        let paths = Paths { home: home.clone(), distro: "konak-nonexistent".into(), bin: home.join("bin"), media: home.join("m"), photos: home.join("p"), data: home.join("d") };
        let mut s = State { rendered_ports: WebPorts::FALLBACKS[0], ..State::default() };
        s.apps.push(InstalledApp { id: "nextcloud".into(), name: "cloud".into(), installed_unix: 1, claimed: false, stopped: false, last_update: None, skipped_revision: None });
        s.save(&paths);
        heartbeat_on(&paths, WebPorts::FALLBACKS[0]);
        let renders = std::cell::RefCell::new(vec![]);
        let switching = |ports: WebPorts, again: bool| {
            renders.borrow_mut().push((ports, again));
            if !again {
                heartbeat_on(&paths, WebPorts::STANDARD);
                update_state(&paths, |s| s.rendered_ports = WebPorts::STANDARD).unwrap();
            }
            Ok(())
        };
        let r = claim_with(&paths, "nextcloud", &switching);
        let after = State::load(&paths);
        assert_eq!(r, Ok(()));
        assert_eq!(*renders.borrow(), vec![(WebPorts::FALLBACKS[0], false), (WebPorts::STANDARD, true)]);
        assert!(after.apps[0].claimed);

        // No switch: one render only.
        renders.borrow_mut().clear();
        assert_eq!(claim_with(&paths, "nextcloud", &|p, a| { renders.borrow_mut().push((p, a)); Ok(()) }), Ok(()));
        assert_eq!(renders.borrow().len(), 1);

        // The follow-up render fails: the claim stands, and the old ports are recorded so the
        // supervisor re-renders every claimed app for the active ones.
        heartbeat_on(&paths, WebPorts::FALLBACKS[1]);
        let failing = |_: WebPorts, again: bool| {
            if again {
                return Err("busy".to_string());
            }
            heartbeat_on(&paths, WebPorts::STANDARD);
            update_state(&paths, |s| s.rendered_ports = WebPorts::STANDARD).unwrap();
            Ok(())
        };
        let r = claim_with(&paths, "nextcloud", &failing);
        let after = State::load(&paths);
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(r, Ok(()));
        assert_eq!(after.rendered_ports, WebPorts::FALLBACKS[1]);
    }

    /// Answers `HTTP/1.0 200` to up to `max` connections `listener` gets within `window`, and
    /// returns how many it answered. It never waits past `window`: a change that connects fewer
    /// times fails its test instead of hanging `cargo test` in `accept`.
    fn answer_within(listener: std::net::TcpListener, max: usize, window: std::time::Duration) -> usize {
        use std::io::{Read, Write};
        listener.set_nonblocking(true).unwrap();
        let deadline = std::time::Instant::now() + window;
        let mut answered = 0;
        while answered < max && std::time::Instant::now() < deadline {
            match listener.accept() {
                Ok((mut c, _)) => {
                    let _ = c.set_nonblocking(false);
                    let _ = c.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                    let _ = c.read(&mut [0u8; 64]);
                    let _ = c.write_all(b"HTTP/1.0 200 OK\r\n\r\n");
                    answered += 1;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(std::time::Duration::from_millis(20)),
                Err(e) => panic!("accept: {e}"),
            }
        }
        answered
    }

    #[test]
    fn an_install_needs_its_published_port_to_answer_from_windows() {
        // Loopback only: nothing on the LAN, no firewall prompt.
        let answering = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = answering.local_addr().unwrap().port();
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let server = std::thread::spawn(move || answer_within(answering, 1, std::time::Duration::from_secs(30)));
        assert_eq!(windows_side_check("jellyfin", port, std::time::Duration::from_secs(5)), Ok(()));
        assert_eq!(server.join().unwrap(), 1);
        let e = windows_side_check("jellyfin", closed, std::time::Duration::from_millis(1)).unwrap_err();
        assert!(e.contains("runs, but its published port") && e.contains(&format!("127.0.0.1:{closed}")) && e.contains("from Windows"), "{e}");
    }

    #[test]
    fn an_unreadable_heartbeat_never_renders_as_80_and_443() {
        let home = std::env::temp_dir().join(format!("konak-torn-hb-{}", std::process::id()));
        let paths = Paths { home: home.clone(), distro: "konak-nonexistent".into(), bin: home.join("bin"), media: home.join("m"), photos: home.join("p"), data: home.join("d") };
        let mut s = State::default();
        s.apps.push(InstalledApp { id: "nextcloud".into(), name: "cloud".into(), installed_unix: 1, claimed: false, stopped: false, last_update: None, skipped_revision: None });
        s.save(&paths);
        // No heartbeat yet: 80/443, as before the first tick.
        assert_eq!(render_ports(&paths), Ok(WebPorts::STANDARD));
        // A truncated file (a write from a build without the atomic write, caught midway).
        std::fs::write(paths.supervisor_file(), r#"{"last_tick_unix": 5, "web_po"#).unwrap();
        let rendered = std::cell::Cell::new(false);
        let r = claim_with(&paths, "nextcloud", &|_, _| {
            rendered.set(true);
            Ok(())
        });
        let after = State::load(&paths);
        let display = active_ports(&paths);
        let _ = std::fs::remove_dir_all(&home);
        assert!(r.unwrap_err().contains("supervisor.json unreadable"));
        assert!(!rendered.get() && !after.apps[0].claimed);
        assert_eq!(display, WebPorts::STANDARD, "display falls back; rendering does not");
    }

    /// The distro calls a fake answers on this thread, as "storage <args>" (storage.sh), "compose
    /// <args>" (a docker-compose command of `compose`) or "other"; `missing`: mounts-start fails
    /// for a missing folder.
    fn fake_distro(missing: bool) -> (std::rc::Rc<std::cell::RefCell<Vec<String>>>, shell::fake::Guard) {
        let calls = std::rc::Rc::new(std::cell::RefCell::new(vec![]));
        let seen = calls.clone();
        let guard = shell::fake::distro(move |script, args| {
            let call = if script == crate::installer::STORAGE_SH {
                format!("storage {}", args.join(" "))
            } else if let Some(c) = script.lines().last().and_then(|l| l.split_once("-p \"$1\" ")) {
                format!("compose {}", c.1)
            } else {
                "other".to_string()
            };
            seen.borrow_mut().push(call.clone());
            if missing && call.starts_with("storage mounts-start") {
                return shell::Out { ok: false, code: Some(5), text: r"storage_folder_missing: D:\Films".into() };
            }
            ran_ok()
        });
        (calls, guard)
    }

    /// A socket bound (never listening: no firewall prompt) on `ip` at a port of its own, 100 or
    /// more from either end, whose partner port (`partner(port)`: the app port of an IP port, or the
    /// other way round) is free on `partner_ip` now; another port is tried while it is not, so a port
    /// some other program holds never decides the test. The port is returned with it.
    fn hold_port(ip: &str, partner: fn(u16) -> u16, partner_ip: &str) -> (socket2::Socket, u16) {
        use socket2::{Domain, Socket, Type};
        for _ in 0..200 {
            let held = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
            held.bind(&format!("{ip}:0").parse::<std::net::SocketAddr>().unwrap().into()).unwrap();
            let port = held.local_addr().unwrap().as_socket().unwrap().port();
            if port > 1024 + catalog::LAN_PORT_OFFSET && port <= u16::MAX - catalog::LAN_PORT_OFFSET && crate::services::can_bind(partner_ip, partner(port)) {
                return (held, port);
            }
        }
        panic!("no port on {ip} with a free partner port on {partner_ip}");
    }

    /// An IP port held on `ip` whose app port is free on 127.0.0.1.
    fn hold_ip_port(ip: &str) -> (socket2::Socket, u16) {
        hold_port(ip, |p| p - catalog::LAN_PORT_OFFSET, "127.0.0.1")
    }

    /// The app port must be free on 127.0.0.1, where Caddy reaches the app; its IP port (app port +
    /// 100) must be free on the wildcard address, where another program or (in mirrored WSL) a
    /// distro listener holds it. The app port must be free on the wildcard address too (item 42.15):
    /// in mirrored WSL the app's own distro listener takes it off loopback as well. The test holds
    /// ports of its own.
    #[test]
    fn the_ip_port_must_be_free_on_the_wildcard_address() {
        let (held, ip_port) = hold_ip_port("0.0.0.0");
        let app_port = ip_port - catalog::LAN_PORT_OFFSET;
        assert_eq!(catalog::lan_port(app_port), ip_port);
        assert!(!port_free_on(app_port, None), "its IP port {ip_port} is held on 0.0.0.0");
        drop(held);
        assert!(port_free_on(app_port, None));
        let (held, port) = hold_port("0.0.0.0", catalog::lan_port, "0.0.0.0");
        assert!(!port_free_on(port, None), "the app port {port} held on 0.0.0.0");
        drop(held);
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        assert!(!port_free_on(port, None), "the app port {port} held on 127.0.0.1");
    }

    /// An IP port held on the LAN IP alone is not free: only the LAN IP leg of the probe sees it.
    /// The test holds a port of its own on this PC's non-loopback IPv4; without one it skips.
    #[test]
    fn the_ip_port_must_be_free_on_the_lan_ip() {
        let Some(ip) = crate::services::lan_ip() else {
            crate::restore::script_tests::skip_or_fail("this PC has no non-loopback IPv4 address");
            return;
        };
        let (held, ip_port) = hold_ip_port(&ip);
        let app_port = ip_port - catalog::LAN_PORT_OFFSET;
        let without_lan_leg = port_free_on(app_port, None);
        let with_lan_leg = port_free_on(app_port, Some(&ip));
        drop(held);
        assert!(without_lan_leg, "only the LAN IP leg may see {ip}:{ip_port}");
        assert!(!with_lan_leg, "IP port held on {ip}:{ip_port}");
        // The app port held on the LAN IP alone (item 42.15).
        let (held, port) = hold_port(&ip, catalog::lan_port, "0.0.0.0");
        let without_lan_leg = port_free_on(port, None);
        let with_lan_leg = port_free_on(port, Some(&ip));
        drop(held);
        assert!(without_lan_leg, "only the LAN IP leg may see {ip}:{port}");
        assert!(!with_lan_leg, "app port held on {ip}:{port}");
    }

    /// An update's rewind reaches the revert even when the app folder is gone (Konak ended inside
    /// storage.sh revert, between its delete and its rename): stopping the new containers never
    /// needs the folder. The fake fails any script that cds into the app folder unconditionally.
    /// Its order: the new containers down, the revert, the record written back, the render, then
    /// `after_state_rewind`; a failed hook is a note, not an error. A stopped app (`up` false) is
    /// rendered without starting, and its hook is not run.
    #[test]
    fn a_rewind_reaches_the_revert_without_the_app_folder() {
        use crate::update::UpdateTarget as _;
        let paths = crate::settings::tests::temp_paths("rewind-no-folder");
        state_with(&[("jellyfin", "films")]).save(&paths);
        for dir in [&paths.media, &paths.photos, &paths.data] {
            std::fs::create_dir_all(dir).unwrap();
        }
        // The render's check from Windows reaches this port, one of the block (`port_of`).
        let answering = catalog::PORT_RANGE.rev().find_map(|p| std::net::TcpListener::bind(("127.0.0.1", p)).ok()).unwrap();
        let mut old = crate::records::from_catalog(catalog::get("jellyfin").unwrap());
        old.definition.definition_mut().port = answering.local_addr().unwrap().port();
        old.definition.definition_mut().after_state_rewind = Some("true".into());
        // The two renders that start the app check it once each.
        let server = std::thread::spawn(move || answer_within(answering, 2, std::time::Duration::from_secs(60)));
        let hook_fails = std::rc::Rc::new(std::cell::Cell::new(false));
        let calls = std::rc::Rc::new(std::cell::RefCell::new(vec![]));
        let (seen, fails, record) = (calls.clone(), hook_fails.clone(), crate::records::path(&paths, "jellyfin").unwrap());
        let fake = shell::fake::distro(move |script, args| {
            let call = if script == crate::installer::STORAGE_SH && args[0] == "mounts-write" {
                "mounts".into()
            } else if script == crate::installer::STORAGE_SH {
                format!("storage {}", args.join(" "))
            } else if script == crate::update::DOWN_SH {
                "down".into()
            } else if script == INSTALL_SH {
                format!("{} (record {})", args[8], if record.is_file() { "written" } else { "missing" })
            } else if script == HOOK_SH {
                "hook".into()
            } else {
                "other".into()
            };
            seen.borrow_mut().push(call.clone());
            if script.contains("cd /var/lib/konak/apps/\"$1\"
") {
                return shell::Out { ok: false, code: Some(1), text: "cd: /var/lib/konak/apps/jellyfin: No such file or directory".into() };
            }
            if call == "hook" && fails.get() {
                return shell::Out { ok: false, code: Some(1), text: "scan failed".into() };
            }
            ran_ok()
        });
        let target = crate::update::DistroUpdateTarget(&paths, crate::services::Supervisor::new(paths.clone()));
        let take = || std::mem::take(&mut *calls.borrow_mut()).into_iter().filter(|c| c != "other").collect::<Vec<_>>();
        let up = target.rewind("jellyfin", "update-1", &old, "films", true, true);
        let up_calls = take();
        hook_fails.set(true);
        let failed = target.rewind("jellyfin", "update-1", &old, "films", true, true);
        let failed_calls = take();
        let stopped = target.rewind("jellyfin", "update-1", &old, "films", true, false);
        let stopped_calls = take();
        drop(fake);
        let answered = server.join().unwrap();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(answered, 2, "each render that starts the app checks it once");
        assert_eq!(up, Ok(None));
        assert_eq!(up_calls, ["down", "storage revert jellyfin update-1", "mounts", "up (record written)", "hook"], "{up_calls:?}");
        assert_eq!(failed, Ok(Some(crate::update::REWIND_HOOK_FAILED)));
        assert_eq!(failed_calls.last().map(String::as_str), Some("hook"));
        assert_eq!(stopped, Ok(None));
        assert_eq!(stopped_calls, ["down", "storage revert jellyfin update-1", "mounts", "render (record written)"], "not started, no hook: {stopped_calls:?}");
    }

    /// A listing that fails once (Podman's socket refusing a connection while an install starts
    /// containers) is tried again before it counts as failed; two failures are the error.
    #[test]
    fn a_failed_podman_listing_is_tried_once_more() {
        let paths = crate::settings::tests::temp_paths("ps-retry");
        let tries = std::rc::Rc::new(std::cell::Cell::new(0));
        let fails = std::rc::Rc::new(std::cell::Cell::new(1));
        let (t, f) = (tries.clone(), fails.clone());
        let fake = shell::fake::distro(move |script, _| {
            assert_eq!(script, PS_SH);
            t.set(t.get() + 1);
            if t.get() <= f.get() {
                return shell::Out { ok: false, code: Some(125), text: "Cannot connect to Podman: connection attempt failed".into() };
            }
            shell::Out { ok: true, code: Some(0), text: "[]\n## skipped\n".into() }
        });
        let once = podman_ps_with(&paths, std::time::Duration::ZERO).map(|_| ());
        let once_tries = tries.replace(0);
        fails.set(2);
        let twice = podman_ps_with(&paths, std::time::Duration::ZERO).map(|_| ());
        let twice_tries = tries.get();
        drop(fake);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!((once, once_tries), (Ok(()), 2));
        assert!(twice.as_ref().is_err_and(|e| e.starts_with("podman ps failed: ")), "{twice:?}");
        assert_eq!(twice_tries, 2, "tried once more, not more");
    }

    /// The snapshot wrappers call storage.sh with the id and name, and map exit 5 to the not-ready code.
    #[test]
    fn snapshot_wrappers_call_storage_and_map_exit_codes() {
        let home = std::env::temp_dir().join("konak-snap-wrappers");
        let paths = Paths { home: home.clone(), distro: "konak-nonexistent".into(), bin: home.join("bin"), media: home.join("m"), photos: home.join("p"), data: home.join("d") };
        let (calls, _g) = fake_distro(false);
        snapshot(&paths, "a", &snapshot_name("update", 100)).unwrap();
        revert(&paths, "a", "update-100").unwrap();
        snapshot_delete(&paths, "a", "update-100").unwrap();
        assert_eq!(*calls.borrow(), ["storage snapshot a update-100", "storage revert a update-100", "storage snapshot-delete a update-100"]);
        let down = |code, text: &str| shell::Out { ok: false, code: Some(code), text: text.into() };
        assert_eq!(snapshot_result("x", &down(5, "not mounted")), Err("storage_not_ready".into()));
        assert!(snapshot_result("x", &down(6, "exists")).unwrap_err().contains("exists"));
    }

    /// The snapshot listing maps storage.sh's exit code: 5 is the store not mounted, 9 with its
    /// line the store read-only. What the output says never stands in for the code.
    #[test]
    fn the_snapshot_listing_maps_the_exit_code() {
        let paths = crate::settings::tests::temp_paths("snapshots-exit");
        let listed = |code: i32, text: &'static str| {
            let _fake = shell::fake::distro(move |_, _| shell::Out { ok: code == 0, code: Some(code), text: text.into() });
            snapshots(&paths, "jellyfin")
        };
        let got = [
            listed(0, "update-1
backup-2
"),
            listed(5, "store not mounted"),
            listed(9, "storage_read_only: /var/lib/konak"),
            listed(1, "exit Some(5): looks like 5"),
            listed(9, "something else"),
        ];
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(got[0], Ok(vec!["update-1".to_string(), "backup-2".to_string()]));
        assert_eq!(got[1], Err("storage_not_ready".to_string()));
        assert_eq!(got[2], Err("storage_read_only".to_string()));
        assert!(got[3].as_ref().unwrap_err().starts_with("snapshots of jellyfin failed"), "{:?}", got[3]);
        assert!(got[4].as_ref().unwrap_err().starts_with("snapshots of jellyfin failed"), "{:?}", got[4]);
    }

    /// Every path that starts an app's containers starts its mount units first (an app konak-boot
    /// skipped for a missing folder has exited containers that `restart`, `start` or `up` would
    /// start on empty mount points); a missing folder stops it before any container starts.
    #[test]
    fn container_starts_mount_the_folders_first() {
        use crate::backup::Apps as _;
        use crate::restore::Target as _;
        use crate::update::UpdateTarget as _;
        let paths = crate::settings::tests::temp_paths("start-mounts-first");
        state_with(&[("jellyfin", "films")]).save(&paths);
        let update_target = crate::update::DistroUpdateTarget(&paths, crate::services::Supervisor::new(paths.clone()));
        type Start<'a> = (&'static str, &'a dyn Fn() -> Result<(), String>, &'static str);
        let starts: [Start; 4] = [
            ("restart", &|| restart(&paths, "jellyfin"), "compose restart"),
            ("backup start", &|| crate::backup::DistroApps(&paths).start("jellyfin"), "compose start"),
            ("restore start_old", &|| crate::restore::DistroTarget(&paths).start_old("jellyfin"), "compose up -d --remove-orphans"),
            ("update start_old", &|| update_target.start_old("jellyfin"), "compose up -d --remove-orphans"),
        ];
        let mut results = vec![];
        for (what, f, compose) in starts {
            for missing in [false, true] {
                let (calls, fake) = fake_distro(missing);
                let r = f();
                drop(fake);
                let calls: Vec<String> = calls.borrow().iter().filter(|c| *c != "other").cloned().collect();
                results.push((what, missing, compose, r, calls));
            }
        }
        let _ = std::fs::remove_dir_all(&paths.home);
        for (what, missing, compose, r, calls) in results {
            if missing {
                assert_eq!(calls, ["storage mounts-start jellyfin"], "{what}");
                assert_eq!(r, Err(r"storage_folder_missing: D:\Films".to_string()), "{what}");
            } else {
                assert_eq!(calls, ["storage mounts-start jellyfin", compose], "{what}");
                assert_eq!(r, Ok(()), "{what}");
            }
        }
    }

    #[test]
    fn stop_and_start_change_the_flag_only_when_they_succeed() {
        let home = std::env::temp_dir().join(format!("konak-stop-test-{}", std::process::id()));
        let paths = Paths { home: home.clone(), distro: "konak-nonexistent".into(), bin: home.join("bin"), media: home.join("m"), photos: home.join("p"), data: home.join("d") };
        let mut s = State::default();
        s.apps.push(InstalledApp { id: "nextcloud".into(), name: "git".into(), installed_unix: 1, claimed: true, stopped: false, last_update: None, skipped_revision: None });
        s.apps.push(InstalledApp { id: "jellyfin".into(), name: "movies".into(), installed_unix: 1, claimed: true, stopped: true, last_update: None, skipped_revision: None });
        s.save(&paths);
        let not_installed = stop(&paths, "immich").unwrap_err();
        // Item 45.5: a fake distro whose every script fails with a known text, so `down` and
        // `up -d` fail for that reason (no wsl.exe runs).
        let fake = shell::fake::distro(|_, _| shell::Out { ok: false, code: Some(1), text: "fake distro refused".into() });
        let stop_failed = stop(&paths, "nextcloud");
        let start_failed = start(&paths, "jellyfin");
        let restart_failed = restart(&paths, "jellyfin").unwrap_err();
        let failed_state = State::load(&paths);
        drop(fake);
        let fake = shell::fake::distro(|_, _| ran_ok());
        let stop_ok = stop(&paths, "nextcloud");
        let start_ok = start(&paths, "jellyfin");
        drop(fake);
        let after = State::load(&paths);
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(not_installed, "not_installed");
        assert_eq!(stop_failed, Err("stop of nextcloud failed: fake distro refused".to_string()));
        assert_eq!(start_failed, Err("start of jellyfin failed: storage_mounts_failed: fake distro refused".to_string()));
        assert_eq!(restart_failed, "start of jellyfin failed: storage_mounts_failed: fake distro refused", "restart of a stopped app starts it");
        assert!(!failed_state.apps[0].stopped && failed_state.apps[1].stopped, "a failure changes no flag");
        assert_eq!((stop_ok, start_ok), (Ok(()), Ok(())));
        assert!(after.apps[0].stopped && !after.apps[1].stopped, "a success changes it");
    }

    /// The reservations are process-wide: the test's own ids and names, which no other test uses,
    /// keep a concurrent install or restore (of a catalog app) from releasing or taking them.
    #[test]
    fn a_reserved_name_cannot_be_taken_by_another_app() {
        let home = std::env::temp_dir().join(format!("konak-reserve-test-{}", std::process::id()));
        let paths = Paths { home: home.clone(), distro: "konak-nonexistent".into(), bin: home.join("bin"), media: home.join("m"), photos: home.join("p"), data: home.join("d") };
        let mut s = State::default();
        s.apps.push(InstalledApp { id: "reserve-test-c".into(), name: "reserve-test-saved".into(), installed_unix: 1, claimed: true, stopped: false, last_update: None, skipped_revision: None });
        s.save(&paths);
        let r = reserve(&paths, "reserve-test-a", "reserve-test-name").unwrap();
        let clash = reserve(&paths, "reserve-test-b", "reserve-test-name").err();
        let saved_clash = reserve(&paths, "reserve-test-b", "reserve-test-saved").err();
        // The same app may reserve again (a retry); once released, the name is free for others.
        let again = reserve(&paths, "reserve-test-a", "reserve-test-name").map(std::mem::forget).is_ok();
        drop(r);
        let after = reserve(&paths, "reserve-test-b", "reserve-test-name").map(drop).is_ok();
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(clash.as_deref(), Some("name_in_use"));
        assert_eq!(saved_clash.as_deref(), Some("name_in_use"));
        assert!(again && after);
    }

    /// Needs a throwaway distro provisioned with base.sh and engine.sh:
    /// `KONAK_TEST_DISTRO=konak-<name> cargo test live_install -- --ignored --nocapture`.
    /// Installs Forgejo through the real scripts, then checks that its network comes from Konak's
    /// subnet pool and that Windows reaches it on 127.0.0.1.
    #[test]
    #[ignore]
    fn live_install_uses_the_konak_subnet_pool() {
        use std::io::{Read, Write};
        let distro = std::env::var("KONAK_TEST_DISTRO").expect("set KONAK_TEST_DISTRO");
        assert!(distro.starts_with("konak-") && distro != "konak-podman", "only a throwaway Konak distro");
        let home = std::env::temp_dir().join(format!("konak-live-{distro}"));
        let res = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources");
        let paths = Paths { home: home.clone(), distro: distro.clone(), bin: res.join("bin"), media: home.join("m"), photos: home.join("p"), data: home.join("d") };
        let app = install(&paths, "nextcloud", &InstallChoices::default()).unwrap();
        println!("installed as {}", app.app.name);
        let script = "for n in $(podman inspect nextcloud --format '{{range $k, $v := .NetworkSettings.Networks}}{{$k}} {{end}}'); do\n  podman network inspect \"$n\" --format '{{range .Subnets}}{{.Subnet}} gw {{.Gateway}}{{end}}'\ndone\n";
        let net = shell::distro_script(&distro, script, &[]);
        println!("nextcloud networks: {}", net.text.trim());
        assert!(net.ok && net.text.trim().starts_with("10.234."), "{}", net.text);
        let mut s = std::net::TcpStream::connect("127.0.0.1:17105").unwrap();
        s.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
        write!(s, "GET /api/healthz HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").unwrap();
        let mut reply = String::new();
        let _ = s.read_to_string(&mut reply);
        println!("{}", reply.lines().next().unwrap_or(""));
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    }

    /// The log preview and MCP `app_logs` end on a hung distro: the read and the secret values it is
    /// redacted with are both limited, and nothing unredacted is returned.
    #[test]
    fn logs_of_a_hung_distro_end_at_their_limit() {
        let paths = crate::settings::tests::temp_paths("logs-hung");
        let mut s = State::default();
        s.apps.push(InstalledApp { id: "immich".into(), name: "photos".into(), installed_unix: 1, claimed: true, stopped: false, last_update: None, skipped_revision: None });
        s.save(&paths);
        let hang = shell::fake::hanging_wsl("logs");
        let started = std::time::Instant::now();
        let out = std::thread::spawn(move || {
            let _wsl = shell::fake::wsl_program(&hang);
            logs_within(&paths, "immich", 8, std::time::Duration::from_secs(2))
        });
        while !out.is_finished() && started.elapsed() < std::time::Duration::from_secs(10) {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert!(out.is_finished(), "the log read still runs after {:?}", started.elapsed());
        assert_eq!(out.join().unwrap().unwrap_err(), "distro_not_responding");
    }

    #[test]
    fn logs_are_merged_by_time_and_capped_in_total() {
        let text = "db-1      | 2026-11-22T10:00:01Z ready
db-1      | 2026-11-22T10:00:03.5Z checkpoint
server-1  | 2026-11-22T10:00:00.25Z start
server-1  |   continued line
server-1  | 2026-11-22T10:00:01.000000001Z listening
server-1  | 2026-11-22T10:00:04Z request";
        assert_eq!(
            last_lines(text, 10).lines().map(|l| l.rsplit(' ').next().unwrap()).collect::<Vec<_>>(),
            ["start", "line", "ready", "listening", "checkpoint", "request"]
        );
        assert_eq!(last_lines(text, 2), "db-1      | 2026-11-22T10:00:03.5Z checkpoint
server-1  | 2026-11-22T10:00:04Z request");
        // No timestamps (an older engine): still at most n lines.
        assert_eq!(last_lines("a
b
c", 2), "b
c");
        assert_eq!(last_lines("", 5), "");
    }

    /// An app konak-boot skipped shows why, while it does not run and was not stopped by the user.
    #[test]
    fn a_boot_skip_is_read_into_the_app() {
        let text = "[]\n## skipped\nnextcloud\tstorage_folder_missing: D:\\Files\nBAD\tstorage_x\nimmich\tsomething else\n";
        let (_, skipped) = text.split_once("## skipped").unwrap();
        let skipped = parse_skipped(skipped);
        assert_eq!(skipped.len(), 1, "{skipped:?}");
        let app = |stopped| InstalledApp { id: "nextcloud".into(), name: "cloud".into(), installed_unix: 0, claimed: true, stopped, last_update: None, skipped_revision: None };
        let why = Some(r"storage_folder_missing: D:\Files".to_string());
        assert_eq!(blocked(&app(false), "stopped", &skipped), why);
        assert_eq!(blocked(&app(false), "missing", &skipped), why);
        assert_eq!(blocked(&app(false), "running", &skipped), None, "it runs: started since");
        assert_eq!(blocked(&app(true), "stopped", &skipped), None, "stopped by the user");
        assert!(PS_SH.contains("/var/lib/konak/boot-skipped/") && BOOT_SH_SKIPS.contains("boot-skipped"));
    }

    const BOOT_SH_SKIPS: &str = include_str!("../scripts/konak-boot.sh");

    /// F38: the hook runs within its definition's own time limit, not a fixed one.
    #[test]
    fn a_hook_runs_within_its_definitions_time_limit() {
        let paths = crate::settings::tests::temp_paths("hook-timeout");
        let seen: std::rc::Rc<std::cell::RefCell<Vec<String>>> = Default::default();
        let s = seen.clone();
        let fake = shell::fake::distro(move |script, args| {
            if script == HOOK_SH {
                s.borrow_mut().push(args[2].to_string());
            }
            ran_ok()
        });
        let mut m = catalog::get("nextcloud").unwrap().clone();
        let long = run_hook(&paths, &m, "true");
        m.definition_mut().after_state_rewind_timeout_s = 60;
        let short = run_hook(&paths, &m, "true");
        drop(fake);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!((long, short), (Ok(String::new()), Ok(String::new())));
        assert_eq!(*seen.borrow(), ["21600", "60"]);
    }

    /// N16-2: at Konak's start every installed app's mount units are written again from its record
    /// (without starting them). A unit that changed while the app runs is applied the F3 way:
    /// containers stopped, units mounted again, containers started; otherwise nothing else runs.
    #[test]
    fn mounts_are_written_again_at_start_and_a_running_app_is_remounted() {
        let paths = crate::settings::tests::temp_paths("refresh-mounts");
        crate::records::save(&paths, &crate::records::from_catalog(catalog::get("jellyfin").unwrap())).unwrap();
        let run = |changed: bool, id: &str| {
            let calls: std::rc::Rc<std::cell::RefCell<Vec<String>>> = Default::default();
            let c = calls.clone();
            let fake = shell::fake::distro(move |script, args| {
                let what = if script == crate::installer::STORAGE_SH {
                    format!("storage {}", args[0])
                } else if script == compose_script("stop") {
                    "compose stop".into()
                } else if script == compose_script("start") {
                    "compose start".into()
                } else {
                    "other".into()
                };
                c.borrow_mut().push(format!("{what} {}", args.get(1).or(args.first()).copied().unwrap_or_default()));
                let text = if changed && args[0] == "mounts-write" { "changed while jellyfin runs, applies at its next start: konak-mount-jellyfin-media.service
" } else { "" };
                assert!(args[0] != "mounts-write" || args.len() == 3, "written without `start`: {args:?}");
                shell::Out { ok: true, code: Some(0), text: text.into() }
            });
            let r = refresh_mounts(&paths, id);
            drop(fake);
            let calls = calls.borrow().clone();
            (r, calls)
        };
        let unchanged = run(false, "jellyfin");
        let changed = run(true, "jellyfin");
        let no_record = run(false, "immich");
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(unchanged, (Ok(()), vec!["storage mounts-write jellyfin".to_string()]));
        assert_eq!(changed, (Ok(()), ["storage mounts-write jellyfin", "compose stop jellyfin", "storage mounts-start jellyfin", "compose start jellyfin"].map(String::from).to_vec()));
        assert_eq!(no_record, (Ok(()), vec![]));
        assert!(crate::installer::STORAGE_SH.contains(&format!("changed while $id runs, {REMOUNT_PENDING}")));
    }

    /// VM16 review I-1 and M-2: only an app whose units differ is held busy and written again, and
    /// only after konak-boot.service finished starting the containers (a bounded wait; at its end
    /// the write goes on). An app already busy is left to its holder.
    #[test]
    fn only_apps_whose_units_differ_are_written_after_the_boot() {
        use std::sync::{Arc, Mutex};
        let paths = crate::settings::tests::temp_paths("refresh-changed-mounts");
        for id in ["jellyfin", "vaultwarden"] {
            crate::records::save(&paths, &crate::records::from_catalog(catalog::get(id).unwrap())).unwrap();
        }
        let run = |boot_done: bool, held: &[&str]| {
            let busy: Arc<Mutex<std::collections::HashSet<String>>> = Arc::new(Mutex::new(held.iter().map(|s| s.to_string()).collect()));
            let calls: std::rc::Rc<std::cell::RefCell<Vec<String>>> = Default::default();
            let (c, b) = (calls.clone(), busy.clone());
            let fake = shell::fake::distro(move |script, args| {
                let mut text = String::new();
                let mut ok = true;
                if script == BOOT_WAIT_SH {
                    c.borrow_mut().push("wait".into());
                    ok = boot_done;
                } else if script == crate::installer::STORAGE_SH && args.get(3) == Some(&"check") {
                    c.borrow_mut().push(format!("check {}", args[1]));
                    text = if args[1] == "jellyfin" { "units differ
" } else { "units same
" }.into();
                } else if script == crate::installer::STORAGE_SH {
                    let held = b.lock().unwrap().contains(args[1]);
                    c.borrow_mut().push(format!("{} {} busy={held}", args[0], args[1]));
                } else {
                    c.borrow_mut().push("other".into());
                }
                shell::Out { ok, code: Some(if ok { 0 } else { 1 }), text }
            });
            refresh_changed_mounts(&paths, &["jellyfin".to_string(), "vaultwarden".to_string()], &busy);
            drop(fake);
            let left: Vec<String> = busy.lock().unwrap().iter().cloned().collect();
            let calls = calls.borrow().clone();
            (calls, left)
        };
        let done = run(true, &[]);
        let slow = run(false, &[]);
        let held = run(true, &["jellyfin"]);
        // Audit X2: an app whose update or restore did not finish keeps the new revision's units;
        // its record on disk may still be the old one's.
        let mut unfinished = vec![];
        for file in ["update-inflight.json", "restore-inflight.json"] {
            std::fs::write(paths.home.join(file), r#"{"id":"jellyfin","app":"jellyfin"}"#).unwrap();
            unfinished.push(run(true, &[]));
            std::fs::remove_file(paths.home.join(file)).unwrap();
        }
        let _ = std::fs::remove_dir_all(&paths.home);
        let expected = ["check jellyfin", "wait", "mounts-write jellyfin busy=true", "check vaultwarden"].map(String::from).to_vec();
        assert_eq!(done, (expected.clone(), vec![]));
        assert_eq!(slow, (expected, vec![]), "a boot still running at the end of the wait: written anyway");
        assert_eq!(held, (["check jellyfin", "check vaultwarden"].map(String::from).to_vec(), vec!["jellyfin".to_string()]));
        for u in unfinished {
            assert_eq!(u, (vec!["check vaultwarden".to_string()], vec![]));
        }
    }

    #[test]
    fn container_status() {
        let json = r#"[
          {"Names":["jellyfin"],"State":"running","Status":"Up 2 minutes (healthy)","Labels":{"com.docker.compose.project":"jellyfin"}},
          {"Names":["immich_server"],"State":"running","Status":"Up 1 minute (unhealthy)","Labels":{"com.docker.compose.project":"immich"}},
          {"Names":["immich_db"],"State":"running","Status":"Up 1 minute","Labels":{"com.docker.compose.project":"immich"}},
          {"Names":["vw"],"State":"exited","Status":"Exited (0) 1 minute ago","Labels":{"com.docker.compose.project":"vault"}},
          {"Names":["fj"],"State":"running","Status":"Up 3 seconds (starting)","Labels":{"com.docker.compose.project":"nextcloud"}},
          {"Names":["other"],"State":"running","Status":"Up","Labels":null}
        ]"#;
        let p = parse_ps(json).unwrap();
        assert_eq!(p.len(), 4);
        assert_eq!(status_of(&p["jellyfin"]), "running");
        assert_eq!(status_of(&p["immich"]), "unhealthy");
        assert_eq!(status_of(&p["vault"]), "stopped");
        assert_eq!(status_of(&p["nextcloud"]), "starting");
        assert_eq!(status_of(&[]), "missing");
        assert_eq!(p["jellyfin"][0].health.as_deref(), Some("healthy"));
        assert!(parse_ps("[]").unwrap().is_empty());
    }

    #[test]
    fn stats_are_summed_per_app() {
        let ps = parse_ps(
            r#"[
          {"Names":["immich_server"],"State":"running","Labels":{"com.docker.compose.project":"immich"}},
          {"Names":["immich_postgres"],"State":"running","Labels":{"com.docker.compose.project":"immich"}},
          {"Names":["jellyfin"],"State":"running","Labels":{"com.docker.compose.project":"jellyfin"}},
          {"Names":["loose"],"State":"running","Labels":null}
        ]"#,
        )
        .unwrap();
        // Podman 5.4: strings with units, decimal sizes. Trailing stderr text is ignored.
        let podman5 = r#"[
         {"id": "3c816f05c85d", "name": "immich_server", "cpu_percent": "0.13%", "mem_usage": "715.9MB / 67.3GB", "pids": "81"},
         {"id": "0fe1d646cde1", "name": "immich_postgres", "cpu_percent": "1.5%", "mem_usage": "6.009MB / 67.3GB"},
         {"id": "5b8d97b9206d", "name": "jellyfin", "cpu_percent": "0.07%", "mem_usage": "512kB / 67.3GB"},
         {"id": "aaaaaaaaaaaa", "name": "loose", "cpu_percent": "50%", "mem_usage": "1GB / 67.3GB"}
        ]
time="2026-11-24" level=warning msg="something""#;
        let s = aggregate_stats(podman5, &ps).unwrap();
        assert_eq!(s.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["immich", "jellyfin"]);
        assert!((s[0].cpu_percent - 1.63).abs() < 1e-9, "{s:?}");
        assert_eq!(s[0].mem_bytes, 715_900_000 + 6_009_000);
        assert_eq!(s[1].mem_bytes, 512_000);

        // Numbers (percent and bytes) under the Go field names, and binary units.
        let numbers = r#"[{"Name": "jellyfin", "CPU": 2.25, "MemUsage": 1048576}, {"Name": "immich_server", "CPU": 0, "MemUsage": "1.5GiB / 16GiB"}]"#;
        let s = aggregate_stats(numbers, &ps).unwrap();
        assert_eq!(s, vec![AppStats { id: "immich".into(), cpu_percent: 0.0, mem_bytes: 1_610_612_736 }, AppStats { id: "jellyfin".into(), cpu_percent: 2.25, mem_bytes: 1_048_576 }]);

        // Nothing running: no stats output at all.
        assert!(aggregate_stats("", &ps).unwrap().is_empty());
        assert!(aggregate_stats("[]", &ps).unwrap().is_empty());
        assert!(aggregate_stats("not json", &ps).is_err());
        assert_eq!(parse_size("0B"), Some(0.0));
        assert_eq!(parse_size("12XB"), None);
    }

    #[test]
    fn env_is_templated() {
        let mut m = catalog::get("jellyfin").unwrap().with_port(17101);
        m.definition_mut().env.insert("PUBLIC_URL".into(), "${KONAK_URL}/x".into());
        m.definition_mut().env.insert("HOST".into(), "${KONAK_HOST}".into());
        let env = env_lines(&m, "movies", true, WebPorts::STANDARD, None);
        assert!(env.contains("KONAK_HOST=movies.local\nKONAK_HOSTPORT=movies.local\nKONAK_URL=http://movies.local\nKONAK_PORT=17101\nKONAK_PROXY_NET=10.234.0.0/16"));
        assert!(env.contains("PUBLIC_URL=http://movies.local/x"));
        assert!(env.contains("HOST=movies.local"));
    }

    #[test]
    fn env_carries_the_fallback_port() {
        let line = |id: &str, ports: WebPorts, key: &str| {
            let env = env_lines(catalog::get(id).unwrap(), "x", true, ports, None);
            env.lines().find_map(|l| l.strip_prefix(&format!("{key}="))).map(String::from)
        };
        let fb = WebPorts::FALLBACKS[0];
        assert_eq!(line("nextcloud", fb, "OVERWRITEHOST").as_deref(), Some("x.local:18080"));
        assert_eq!(line("nextcloud", fb, "OVERWRITECLIURL").as_deref(), Some("http://x.local:18080"));
        // Nextcloud checks trusted domains without the port.
        assert_eq!(line("nextcloud", fb, "NEXTCLOUD_TRUSTED_DOMAINS").as_deref(), Some("x.local"));
        assert_eq!(line("nextcloud", fb, "KONAK_HOST").as_deref(), Some("x.local"));
        assert_eq!(line("nextcloud", fb, "KONAK_URL").as_deref(), Some("http://x.local:18080"));
        // Vaultwarden is HTTPS: its DOMAIN (KONAK_URL in compose.yml) gets the HTTPS port.
        assert_eq!(line("vaultwarden", fb, "KONAK_URL").as_deref(), Some("https://x.local:18443"));
        assert_eq!(line("vaultwarden", fb, "KONAK_HOSTPORT").as_deref(), Some("x.local:18443"));
        assert!(catalog::get("vaultwarden").unwrap().compose().contains("DOMAIN: ${KONAK_URL}"));
        // Back on 80/443 the port is dropped again.
        let std = WebPorts::STANDARD;
        assert_eq!(line("nextcloud", std, "OVERWRITEHOST").as_deref(), Some("x.local"));
        assert_eq!(line("vaultwarden", std, "KONAK_URL").as_deref(), Some("https://x.local"));
        assert_eq!(url(catalog::get("jellyfin").unwrap(), "movies", fb), "http://movies.local:18080");
        assert_eq!(url(catalog::get("jellyfin").unwrap(), "movies", std), "http://movies.local");
        for m in catalog::all() {
            let env = env_lines(m, "x", true, fb, None);
            assert!(!env.contains(".local:80") && !env.contains(".local:443") && !env.contains("${"), "{}: {env}", m.id());
        }
    }

    /// `${KONAK_LAN_URL}` is the app's address by the PC's LAN IP (`lan_url`), and empty without one.
    #[test]
    fn env_carries_the_lan_url() {
        assert_eq!(lan_url("192.168.1.5", 17103), "http://192.168.1.5:17203", "the IP port: the app port + 100");
        let mut m = catalog::get("jellyfin").unwrap().with_port(17103);
        m.definition_mut().env.insert("ALLOWED".into(), "${KONAK_URL},${KONAK_LAN_URL}".into());
        let env = env_lines(&m, "movies", true, WebPorts::STANDARD, Some("192.168.1.5"));
        assert!(env.lines().any(|l| l == "KONAK_LAN_URL=http://192.168.1.5:17203"), "{env}");
        assert!(env.lines().any(|l| l == "ALLOWED=http://movies.local,http://192.168.1.5:17203"), "{env}");
        let env = env_lines(&m, "movies", true, WebPorts::STANDARD, None);
        assert!(env.lines().any(|l| l == "KONAK_LAN_URL="), "{env}");
        assert!(env.lines().any(|l| l == "ALLOWED=http://movies.local,"), "{env}");
        assert!(uses_lan_url(&m));
        assert!(!uses_lan_url(catalog::get("jellyfin").unwrap()));
        m.definition_mut().env.remove("ALLOWED");
        m.definition_mut().claimed_env.insert("ALLOWED".into(), "${KONAK_LAN_URL}".into());
        assert!(uses_lan_url(&m));
    }

    /// A LAN IP change re-renders exactly the claimed apps whose env or claimed_env uses
    /// `${KONAK_LAN_URL}`, records the IP only once every one of them succeeded, and does nothing
    /// for an IP they were already rendered for.
    #[test]
    fn a_lan_ip_change_rerenders_only_the_claimed_apps_that_use_the_lan_url() {
        let paths = crate::settings::tests::temp_paths("rerender-lan-ip");
        let mut s = state_with(&[("nextcloud", "cloud"), ("jellyfin", "films"), ("immich", "photos"), ("vaultwarden", "vault")]);
        s.apps[3].claimed = false;
        s.save(&paths);
        heartbeat_ip(&paths, Some("192.168.1.5"));
        lan_user(&paths, "nextcloud", false);
        lan_user(&paths, "immich", true);
        // Unclaimed: left alone, as `claim` renders it for the IP of that moment.
        lan_user(&paths, "vaultwarden", false);
        crate::records::save(&paths, &crate::records::from_catalog(&catalog::get("jellyfin").unwrap().with_port(17102))).unwrap();
        let read = |_: &str| -> Result<(String, Option<u16>), String> { Err("no distro in a unit test".into()) };
        let fail = std::cell::Cell::new(true);
        let rendered = std::cell::RefCell::new(vec![]);
        let render = |m: &Manifest, a: &InstalledApp| -> Result<(), String> {
            rendered.borrow_mut().push(a.id.clone());
            assert_eq!(m.id(), a.id);
            if fail.get() { Err("render failed".into()) } else { Ok(()) }
        };
        let seen = std::cell::RefCell::new(vec![]);
        let on_app = |id: &str, _: &Result<(), String>| seen.borrow_mut().push(id.to_string());
        let run = |ip: &str| rerender_for_lan_ip_with(&paths, ip, &on_app, &read, &render);
        let failed = run("192.168.1.5");
        let after_failure = State::load(&paths).rendered_lan_ip;
        fail.set(false);
        let first = rendered.take();
        let ok = run("192.168.1.5");
        let recorded = State::load(&paths).rendered_lan_ip;
        let second = rendered.take();
        let same = run("192.168.1.5");
        let third = rendered.take();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(failed.is_err());
        assert_eq!(after_failure, None, "retried as a whole later");
        assert_eq!(first, ["nextcloud", "immich"]);
        assert!(ok.is_ok() && same.is_ok());
        assert_eq!(recorded.as_deref(), Some("192.168.1.5"));
        assert_eq!(second, ["nextcloud", "immich"]);
        assert!(third.is_empty(), "already rendered for this IP");
        assert_eq!(*seen.borrow(), ["nextcloud", "immich", "nextcloud", "immich"]);
    }

    /// An app's IP address is given only while its Caddy site is live: claimed, not stopped, an
    /// HTTP app with `lan_access`, a LAN IP in the heartbeat, the site not dropped, the LAN not blocked.
    #[test]
    fn the_lan_url_is_given_only_while_its_site_is_live() {
        let app = |claimed: bool, stopped: bool| InstalledApp { id: "movies".into(), name: "movies".into(), installed_unix: 1, claimed, stopped, last_update: None, skipped_revision: None };
        let serve = |lan_access: bool, https: bool| Serve { port: 17101, https, health_path: "/".into(), secrets: vec![], lan_access };
        let beat = |v: serde_json::Value| -> crate::diag::Heartbeat { serde_json::from_value(v).unwrap() };
        let live = beat(serde_json::json!({"last_tick_unix": 1, "lan_ip": "192.168.1.5"}));
        assert_eq!(live_lan_url(&app(true, false), &serve(true, false), Some(&live)).as_deref(), Some("http://192.168.1.5:17201"));
        assert_eq!(live_lan_url(&app(false, false), &serve(true, false), Some(&live)), None, "unclaimed");
        assert_eq!(live_lan_url(&app(true, true), &serve(true, false), Some(&live)), None, "stopped");
        assert_eq!(live_lan_url(&app(true, false), &serve(false, false), Some(&live)), None, "no lan_access");
        assert_eq!(live_lan_url(&app(true, false), &serve(true, true), Some(&live)), None, "HTTPS");
        assert_eq!(live_lan_url(&app(true, false), &serve(true, false), None), None, "no heartbeat");
        let no_ip = beat(serde_json::json!({"last_tick_unix": 1, "lan_ip": null}));
        assert_eq!(live_lan_url(&app(true, false), &serve(true, false), Some(&no_ip)), None, "no LAN IP");
        let dropped = beat(serde_json::json!({"last_tick_unix": 1, "lan_ip": "192.168.1.5", "ip_sites_dropped": ["movies"]}));
        assert_eq!(live_lan_url(&app(true, false), &serve(true, false), Some(&dropped)), None, "dropped by Caddy");
        let blocked = beat(serde_json::json!({"last_tick_unix": 1, "lan_ip": "192.168.1.5", "lan_blocked": true}));
        assert_eq!(live_lan_url(&app(true, false), &serve(true, false), Some(&blocked)), None, "LAN blocked");
    }

    /// The supervisor heartbeat with `ip` as the LAN IP, on 80/443.
    fn heartbeat_ip(paths: &Paths, ip: Option<&str>) {
        let hb = serde_json::json!({"last_tick_unix": now(), "lan_ip": ip, "web_ports": WebPorts::STANDARD});
        std::fs::write(paths.supervisor_file(), hb.to_string()).unwrap();
    }

    /// Saves a record of the catalog app `id` that reads `${KONAK_LAN_URL}` (in `claimed_env` with
    /// `claimed`, else in `env`), with `lan_access`.
    fn lan_user(paths: &Paths, id: &str, claimed: bool) -> Manifest {
        let mut m = catalog::get(id).unwrap().with_port(17101);
        m.definition_mut().lan_access = true;
        let env = if claimed { &mut m.definition_mut().claimed_env } else { &mut m.definition_mut().env };
        env.insert("ALLOWED".into(), "${KONAK_LAN_URL}".into());
        crate::records::save(paths, &crate::records::from_catalog(&m)).unwrap();
        m
    }

    /// The LAN IP drops while a LAN IP run renders: the run does not record the IP, so the apps it
    /// rendered without it are rendered again when it returns.
    #[test]
    fn a_lan_ip_run_records_the_ip_only_while_the_pc_still_has_it() {
        let paths = crate::settings::tests::temp_paths("rerender-lan-ip-drop");
        state_with(&[("nextcloud", "cloud")]).save(&paths);
        lan_user(&paths, "nextcloud", false);
        heartbeat_ip(&paths, Some("192.168.1.5"));
        let read = |_: &str| -> Result<(String, Option<u16>), String> { Err("no distro in a unit test".into()) };
        let dropping = |_: &Manifest, _: &InstalledApp| -> Result<(), String> {
            heartbeat_ip(&paths, None);
            Ok(())
        };
        let dropped = rerender_for_lan_ip_with(&paths, "192.168.1.5", &|_, _| {}, &read, &dropping);
        let after_drop = State::load(&paths).rendered_lan_ip;
        heartbeat_ip(&paths, Some("192.168.1.5"));
        let renders = std::cell::Cell::new(0);
        let back = rerender_for_lan_ip_with(&paths, "192.168.1.5", &|_, _| {}, &read, &|_, _| {
            renders.set(renders.get() + 1);
            Ok(())
        });
        let after_return = State::load(&paths).rendered_lan_ip;
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(dropped.is_ok() && back.is_ok());
        assert_eq!(after_drop, None);
        assert_eq!(renders.get(), 1, "rendered again once the IP is back");
        assert_eq!(after_return.as_deref(), Some("192.168.1.5"));
    }

    /// Any render of a claimed app that uses `${KONAK_LAN_URL}` without the recorded LAN IP (none, while
    /// the PC is off the network) clears the record, so the app is rendered again when the IP returns.
    /// Other renders leave it: a short drop restarts nothing.
    #[test]
    fn a_render_without_the_recorded_lan_ip_has_the_users_rendered_again() {
        let paths = crate::settings::tests::temp_paths("render-no-lan-ip");
        let s = State { rendered_lan_ip: Some("192.168.1.5".into()), ..state_with(&[("nextcloud", "cloud")]) };
        s.save(&paths);
        let user = lan_user(&paths, "nextcloud", false);
        let other = catalog::get("jellyfin").unwrap().with_port(17102);
        let recorded = || State::load(&paths).rendered_lan_ip;
        note_lan_ip_rendered(&paths, &other, true, None).unwrap();
        let after_other = recorded();
        note_lan_ip_rendered(&paths, &user, false, None).unwrap();
        let after_unclaimed = recorded();
        note_lan_ip_rendered(&paths, &user, true, Some("192.168.1.5")).unwrap();
        let after_same = recorded();
        note_lan_ip_rendered(&paths, &user, true, None).unwrap();
        let after_none = recorded();
        // The IP returns: the supervisor's run renders the user again.
        heartbeat_ip(&paths, Some("192.168.1.5"));
        let read = |_: &str| -> Result<(String, Option<u16>), String> { Err("no distro in a unit test".into()) };
        let rendered = std::cell::RefCell::new(vec![]);
        let back = rerender_for_lan_ip_with(&paths, "192.168.1.5", &|_, _| {}, &read, &|_, a| {
            rendered.borrow_mut().push(a.id.clone());
            Ok(())
        });
        let after_return = recorded();
        let _ = std::fs::remove_dir_all(&paths.home);
        for r in [after_other, after_unclaimed, after_same] {
            assert_eq!(r.as_deref(), Some("192.168.1.5"));
        }
        assert_eq!(after_none, None);
        assert!(back.is_ok());
        assert_eq!(*rendered.borrow(), ["nextcloud"]);
        assert_eq!(after_return.as_deref(), Some("192.168.1.5"));
    }

    /// A LAN IP run postpones an app held by an unfinished update only when it uses the variable.
    #[test]
    fn a_lan_ip_run_postpones_only_an_updating_app_that_uses_the_lan_url() {
        let paths = crate::settings::tests::temp_paths("rerender-lan-ip-update");
        state_with(&[("nextcloud", "cloud"), ("jellyfin", "films")]).save(&paths);
        lan_user(&paths, "nextcloud", false);
        crate::records::save(&paths, &crate::records::from_catalog(&catalog::get("jellyfin").unwrap().with_port(17102))).unwrap();
        heartbeat_ip(&paths, Some("192.168.1.5"));
        let read = |_: &str| -> Result<(String, Option<u16>), String> { Err("no distro in a unit test".into()) };
        let rendered = std::cell::RefCell::new(vec![]);
        let render = |_: &Manifest, a: &InstalledApp| -> Result<(), String> {
            rendered.borrow_mut().push(a.id.clone());
            Ok(())
        };
        let inflight = paths.home.join("update-inflight.json");
        std::fs::write(&inflight, r#"{"id":"jellyfin"}"#).unwrap();
        let other = rerender_for_lan_ip_with(&paths, "192.168.1.5", &|_, _| {}, &read, &render);
        let after_other = State::load(&paths).rerender;
        let first = rendered.take();
        std::fs::write(&inflight, r#"{"id":"nextcloud"}"#).unwrap();
        let user = rerender_for_lan_ip_with(&paths, "10.0.0.7", &|_, _| {}, &read, &render);
        let after_user = State::load(&paths).rerender;
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(other.is_ok() && user.is_ok());
        assert!(after_other.is_empty(), "{after_other:?}");
        assert_eq!(first, ["nextcloud"]);
        assert_eq!(after_user, ["nextcloud"]);
        assert!(rendered.borrow().is_empty());
    }

    #[test]
    fn rerender_for_ports_is_a_no_op_when_already_rendered_and_records_only_on_success() {
        let home = std::env::temp_dir().join(format!("konak-rerender-test-{}", std::process::id()));
        let paths = Paths { home: home.clone(), distro: "konak-nonexistent".into(), bin: home.join("bin"), media: home.join("m"), photos: home.join("p"), data: home.join("d") };
        let read = |_: &str| -> Result<(String, Option<u16>), String> { Err("no distro in a unit test".into()) };
        let render = |_: &Manifest, _: &InstalledApp, _: WebPorts| -> Result<(), String> { Err("render failed".into()) };
        let rerender_for_ports = |paths: &Paths, ports: WebPorts, on_app: &dyn Fn(&str, &Result<(), String>)| rerender_for_ports_with(paths, ports, on_app, &read, &render);
        let mut s = State::default();
        s.apps.push(InstalledApp { id: "nextcloud".into(), name: "git".into(), installed_unix: 1, claimed: false, stopped: false, last_update: None, skipped_revision: None });
        s.save(&paths);
        let seen = std::cell::RefCell::new(vec![]);
        let on_app = |id: &str, _: &Result<(), String>| seen.borrow_mut().push(id.to_string());
        // Already rendered for 80/443: nothing runs.
        let same = rerender_for_ports(&paths, WebPorts::STANDARD, &on_app);
        // Only an unclaimed app: nothing to render, the new ports are recorded.
        let none_claimed = rerender_for_ports(&paths, WebPorts::FALLBACKS[0], &on_app);
        let recorded = State::load(&paths).rendered_ports;
        // A claimed app whose render fails (no such distro): the ports are not recorded.
        let mut s = State::load(&paths);
        s.apps[0].claimed = true;
        s.apps[0].stopped = true;
        s.save(&paths);
        let failed = rerender_for_ports(&paths, WebPorts::STANDARD, &on_app);
        let after = State::load(&paths);
        let _ = std::fs::remove_dir_all(&home);
        assert!(same.is_ok() && none_claimed.is_ok());
        assert_eq!(recorded, WebPorts::FALLBACKS[0]);
        assert!(failed.is_err());
        assert_eq!(after.rendered_ports, WebPorts::FALLBACKS[0], "retried as a whole later");
        assert!(after.apps[0].stopped, "a stopped app stays stopped");
        assert_eq!(*seen.borrow(), ["nextcloud"]);
    }

    /// An app a port re-render postponed is rendered when its update's route resumes, and unlisted
    /// only when that worked; an app not listed is left alone.
    #[test]
    fn a_postponed_rerender_runs_once_listed_and_stays_listed_on_failure() {
        let paths = crate::settings::tests::temp_paths("rerender-postponed");
        let mut s = state_with(&[("nextcloud", "git"), ("jellyfin", "films")]);
        s.rerender = vec!["nextcloud".into()];
        s.save(&paths);
        for id in ["nextcloud", "jellyfin"] {
            crate::records::save(&paths, &crate::records::from_catalog(catalog::get(id).unwrap())).unwrap();
        }
        let rendered = std::cell::RefCell::new(vec![]);
        let log = &rendered;
        let render = |ok: bool| {
            move |_: &Manifest, a: &InstalledApp| -> Result<(), String> {
                log.borrow_mut().push(a.id.clone());
                if ok { Ok(()) } else { Err("render failed".into()) }
            }
        };
        rerender_postponed_with(&paths, "jellyfin", &render(true));
        rerender_postponed_with(&paths, "nextcloud", &render(false));
        let failed = State::load(&paths).rerender;
        rerender_postponed_with(&paths, "nextcloud", &render(true));
        let done = State::load(&paths).rerender;
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(*rendered.borrow(), ["nextcloud", "nextcloud"]);
        assert_eq!(failed, ["nextcloud"]);
        assert!(done.is_empty());
    }

    fn no_hook(_: &Manifest, _: &str) -> Result<String, String> {
        Ok(String::new())
    }

    /// A repair of an app listed in `rewind` brings it up, then runs its `after_state_rewind` and
    /// unlists it, as a start does.
    #[test]
    fn a_repair_runs_a_pending_rewind() {
        let paths = crate::settings::tests::temp_paths("repair-rewind");
        let mut s = state_with(&[("nextcloud", "git")]);
        s.done = true;
        s.rewind = vec!["nextcloud".into()];
        s.save(&paths);
        let mut rec = crate::records::from_catalog(catalog::get("nextcloud").unwrap());
        rec.definition.definition_mut().after_state_rewind = Some("rescan".into());
        crate::records::save(&paths, &rec).unwrap();
        let calls = std::cell::RefCell::new(vec![]);
        let render = |m: &Manifest, _: &str, _: bool, _: WebPorts, _: &BTreeMap<String, String>| -> Result<(), String> {
            calls.borrow_mut().push(format!("up {}", m.id()));
            Ok(())
        };
        let hook = |m: &Manifest, h: &str| -> Result<String, String> {
            calls.borrow_mut().push(format!("hook {} {h}", m.id()));
            Ok("done".into())
        };
        let r = install_with(&paths, "nextcloud", &InstallChoices::default(), &|_, _, _| Err("no pick for a repair".into()), &render, &|_, _| ran_ok(), &hook);
        let left = State::load(&paths).rewind;
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(r.is_ok(), "{:?}", r.err());
        assert_eq!(*calls.borrow(), ["up nextcloud", "hook nextcloud rescan"]);
        assert!(left.is_empty());
    }

    /// A restart of a running app listed in `rewind` runs its `after_state_rewind` once the
    /// containers restarted, so the notice need not ask for a stop and a start.
    #[test]
    fn a_restart_runs_a_pending_rewind() {
        let paths = crate::settings::tests::temp_paths("restart-rewind");
        let mut s = state_with(&[("nextcloud", "git")]);
        s.done = true;
        s.rewind = vec!["nextcloud".into()];
        s.save(&paths);
        let mut rec = crate::records::from_catalog(catalog::get("nextcloud").unwrap());
        rec.definition.definition_mut().after_state_rewind = Some("rescan".into());
        crate::records::save(&paths, &rec).unwrap();
        let calls = std::cell::RefCell::new(vec![]);
        let restarted = || -> Result<(), String> {
            calls.borrow_mut().push("restart".to_string());
            Ok(())
        };
        let hook = |m: &Manifest, h: &str| -> Result<String, String> {
            calls.borrow_mut().push(format!("hook {} {h}", m.id()));
            Ok("done".into())
        };
        let r = restart_with(&paths, "nextcloud", &restarted, &hook);
        let left = State::load(&paths).rewind;
        let again = restart_with(&paths, "nextcloud", &restarted, &hook);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(r.is_ok() && again.is_ok(), "{r:?} {again:?}");
        assert_eq!(*calls.borrow(), ["restart", "hook nextcloud rescan", "restart"], "the hook runs once, after the restart");
        assert!(left.is_empty());
    }

    /// A "keep data" removal keeps a pending `after_state_rewind` with the data it belongs to, and
    /// the reinstall over that data runs it once the app is up. A removal with the data drops it.
    #[test]
    fn a_kept_data_reinstall_runs_a_pending_rewind() {
        let paths = crate::settings::tests::temp_paths("reinstall-rewind");
        let mut s = state_with(&[("vaultwarden", "git")]);
        s.done = true;
        s.rewind = vec!["vaultwarden".into()];
        s.save(&paths);
        let mut rec = crate::records::from_catalog(catalog::get("vaultwarden").unwrap());
        rec.definition.definition_mut().after_state_rewind = Some("rescan".into());
        crate::records::save(&paths, &rec).unwrap();
        remove_with(&paths, "vaultwarden", false, &|_, _| ran_ok()).unwrap();
        let kept = State::load(&paths).rewind;
        let calls = std::cell::RefCell::new(vec![]);
        let render = |m: &Manifest, _: &str, _: bool, _: WebPorts, _: &BTreeMap<String, String>| -> Result<(), String> {
            calls.borrow_mut().push(format!("up {}", m.id()));
            Ok(())
        };
        let hook = |m: &Manifest, h: &str| -> Result<String, String> {
            calls.borrow_mut().push(format!("hook {} {h}", m.id()));
            Ok("done".into())
        };
        let r = install_with(&paths, "vaultwarden", &InstallChoices::default(), &take(&paths, "vaultwarden"), &render, &|_, _| ran_ok(), &hook);
        let left = State::load(&paths).rewind;
        update_state(&paths, |s| s.rewind = vec!["vaultwarden".into()]).unwrap();
        remove_with(&paths, "vaultwarden", true, &|_, _| ran_ok()).unwrap();
        let deleted = State::load(&paths).rewind;
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(kept, ["vaultwarden"], "kept with the data");
        assert!(r.is_ok(), "{:?}", r.err());
        assert_eq!(*calls.borrow(), ["up vaultwarden", "hook vaultwarden rescan"]);
        assert!(left.is_empty());
        assert!(deleted.is_empty(), "dropped with the data");
    }

    /// A start of an app listed in `rewind` brings it up with the health checks, then runs its
    /// `after_state_rewind`; it is unlisted only when the hook worked (a failure is retried at the
    /// next start, and the start goes on). An app not listed starts as usual.
    #[test]
    fn a_pending_rewind_runs_at_the_next_start() {
        let paths = crate::settings::tests::temp_paths("rewind-pending");
        let mut s = state_with(&[("nextcloud", "git"), ("jellyfin", "films")]);
        s.rewind = vec!["nextcloud".into()];
        s.save(&paths);
        let mut rec = crate::records::from_catalog(catalog::get("nextcloud").unwrap());
        rec.definition.definition_mut().storage.insert("FILES".into(), Storage::Content { owner: 1000, mode: "0770".into() });
        rec.definition.definition_mut().after_state_rewind = Some("rescan".into());
        crate::records::save(&paths, &rec).unwrap();
        let calls = std::cell::RefCell::new(vec![]);
        let up = |m: &Manifest| -> Result<(), String> {
            calls.borrow_mut().push(format!("up {}", m.id()));
            Ok(())
        };
        let hook = |ok: bool| {
            let calls = &calls;
            move |m: &Manifest, h: &str| -> Result<String, String> {
                calls.borrow_mut().push(format!("hook {} {h}", m.id()));
                if ok { Ok("done".into()) } else { Err("occ failed".into()) }
            }
        };
        let app = |id: &str| State::load(&paths).apps.into_iter().find(|a| a.id == id).unwrap();
        let not_listed = start_with_pending_rewind(&paths, &app("jellyfin"), &up, &hook(true));
        let failed = start_with_pending_rewind(&paths, &app("nextcloud"), &up, &hook(false));
        let still = State::load(&paths).rewind;
        let done = start_with_pending_rewind(&paths, &app("nextcloud"), &up, &hook(true));
        let after = State::load(&paths).rewind;
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!((not_listed, failed, done), (Ok(false), Ok(true), Ok(true)));
        assert_eq!(*calls.borrow(), ["up nextcloud", "hook nextcloud rescan", "up nextcloud", "hook nextcloud rescan"]);
        assert_eq!(still, ["nextcloud"], "a failed hook is tried again");
        assert!(after.is_empty());
    }

    #[test]
    fn rerender_for_ports_counts_an_unreadable_record_as_a_failure_and_skips_a_newer_one() {
        let ok = |_: &Manifest, _: &InstalledApp, _: WebPorts| -> Result<(), String> { Ok(()) };
        let read = |_: &str| -> Result<(String, Option<u16>), String> { Err("no distro in a unit test".into()) };
        let none = |_: &str, _: &Result<(), String>| {};
        let setup = |name: &str, record: Option<&str>| {
            let paths = crate::settings::tests::temp_paths(name);
            state_with(&[("nextcloud", "git")]).save(&paths);
            match record {
                Some("newer") => write_newer_record(&paths, "nextcloud"),
                Some(raw) => write_record(&paths, "nextcloud", raw),
                None => {}
            }
            paths
        };
        let paths = setup("rerender-unreadable", Some("{oops"));
        let before = State::load(&paths).rendered_ports;
        let target = if before == WebPorts::STANDARD { WebPorts::FALLBACKS[0] } else { WebPorts::STANDARD };
        let res = rerender_for_ports_with(&paths, target, &none, &read, &ok);
        assert!(res.as_ref().is_err_and(|e| e.contains("record_unreadable")), "{res:?}");
        assert_eq!(State::load(&paths).rendered_ports, before, "retried by the supervisor");
        assert_eq!(crate::records::load(&paths, "nextcloud"), Err("record_unreadable".to_string()));

        // An app an unfinished update names is not rendered meanwhile, and fails nothing: the
        // others are rendered and the ports recorded; it is listed for `rerender_postponed`.
        let paths = crate::settings::tests::temp_paths("rerender-updating");
        state_with(&[("nextcloud", "git"), ("jellyfin", "films")]).save(&paths);
        std::fs::write(paths.home.join("update-inflight.json"), br#"{"id":"nextcloud"}"#).unwrap();
        let before = State::load(&paths).rendered_ports;
        let target = if before == WebPorts::STANDARD { WebPorts::FALLBACKS[0] } else { WebPorts::STANDARD };
        let rendered = std::cell::RefCell::new(vec![]);
        let res = rerender_for_ports_with(&paths, target, &none, &read, &|_, a, _| {
            rendered.borrow_mut().push(a.id.clone());
            Ok(())
        });
        let after = State::load(&paths);
        assert_eq!(res, Ok(()));
        assert_eq!(*rendered.borrow(), ["jellyfin"]);
        assert_eq!((after.rendered_ports, after.rerender), (target, vec!["nextcloud".to_string()]));

        let paths = setup("rerender-newer", Some("newer"));
        let before = State::load(&paths).rendered_ports;
        let target = if before == WebPorts::STANDARD { WebPorts::FALLBACKS[0] } else { WebPorts::STANDARD };
        assert_eq!(rerender_for_ports_with(&paths, target, &none, &read, &ok), Ok(()));
        assert_eq!(State::load(&paths).rendered_ports, target, "a newer record is a logged skip");
    }

    #[test]
    fn backfill_now_uses_a_record_that_appeared_meanwhile() {
        let paths = crate::settings::tests::temp_paths("backfill-race");
        state_with(&[("jellyfin", "media")]).save(&paths);
        let mut other = crate::records::from_catalog(catalog::get("jellyfin").unwrap());
        other.definition.definition_mut().compose = "services: {written-meanwhile: {}}".into();
        // The reader plays the other thread: its record lands before this one's save_new.
        let known = {
            let read = |_: &str| -> Result<(String, Option<u16>), String> {
                crate::records::save(&paths, &other).unwrap();
                Ok(("services: {mine: {}}\n".to_string(), Some(17150)))
            };
            backfill_now(&paths, "jellyfin", &read)
        };
        assert_eq!(known.map(|m| m.map(|m| m.compose().to_string())), Ok(Some("services: {written-meanwhile: {}}".to_string())));

        let paths = crate::settings::tests::temp_paths("backfill-race-newer");
        state_with(&[("jellyfin", "media")]).save(&paths);
        let read = |_: &str| -> Result<(String, Option<u16>), String> {
            write_newer_record(&paths, "jellyfin");
            Ok(("services: {mine: {}}\n".to_string(), Some(17150)))
        };
        assert_eq!(backfill_now(&paths, "jellyfin", &read).map(|m| m.map(|m| m.id().to_string())), Err("record_newer".to_string()));
    }

    #[test]
    fn apps_trust_only_the_proxy_net() {
        let env = |id: &str| env_lines(catalog::get(id).unwrap(), id, true, WebPorts::STANDARD, None);
        assert!(env("nextcloud").lines().any(|l| l == "TRUSTED_PROXIES=10.234.0.0/16"));
        assert!(env("nextcloud").lines().any(|l| l == "FORWARDED_FOR_HEADERS=HTTP_X_FORWARDED_FOR"));
        assert!(env("immich").lines().any(|l| l == "IMMICH_TRUSTED_PROXIES=10.234.0.0/16"));
        // The trusted range is the subnet pool engine.sh gives Konak's Podman.
        assert!(include_str!("../scripts/engine.sh").contains(&format!("{{\"base\" = \"{PROXY_NET}\", \"size\" = 24}}")));
        let compose = |id: &str| catalog::get(id).unwrap().compose();
        assert!(compose("vaultwarden").contains("IP_HEADER: X-Forwarded-For"));
        for m in catalog::all() {
            assert!(!m.compose().contains("0.0.0.0/0") && !m.env().values().any(|v| v.contains("0.0.0.0/0")), "{}", m.id());
        }
    }

    #[test]
    fn claimed_env_only_after_claim() {
        let m = catalog::get("nextcloud").unwrap();
        assert_eq!(m.claimed_env()["OVERWRITEHOST"], "${KONAK_HOSTPORT}");
        assert!(!env_lines(m, "git", false, WebPorts::STANDARD, None).contains("OVERWRITEHOST"));
        assert!(env_lines(m, "git", true, WebPorts::STANDARD, None).lines().any(|l| l == "OVERWRITEHOST=git.local"));
    }

    #[test]
    fn nextcloud_points_at_its_local_name_only_once_claimed() {
        // Before the claim, the web installer on 127.0.0.1 must not redirect to the .local name,
        // which nothing announces yet. The image applies OVERWRITEHOST per request, and Nextcloud
        // trusts every host once overwritehost is set, so the claimed .local name is trusted.
        let m = catalog::get("nextcloud").unwrap();
        let before = env_lines(m, "cloud", false, WebPorts::STANDARD, None);
        assert!(!before.contains("OVERWRITEHOST") && !before.contains("OVERWRITECLIURL"));
        let after = env_lines(m, "cloud", true, WebPorts::STANDARD, None);
        assert!(after.lines().any(|l| l == "OVERWRITEHOST=cloud.local"));
        assert!(after.lines().any(|l| l == "OVERWRITECLIURL=http://cloud.local"));
    }

    /// A definition with one entry of each role.
    fn with_all_roles() -> Manifest {
        use catalog::{Access, Storage};
        let mut m = catalog::get("nextcloud").unwrap().clone();
        m.definition_mut().storage = [
            ("STATE_DIR", Storage::State { path: "state".into() }),
            ("THUMBS", Storage::Cache { path: "thumbs/x".into(), seed: vec![] }),
            ("NC_FILES", Storage::Content { owner: 33, mode: "0770".into() }),
            ("MEDIA_DIR", Storage::Library { library: "media".into(), access: Access::Ro, owner: 1000, mode: "0750".into() }),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        m
    }

    #[test]
    fn env_maps_each_role_to_its_path() {
        let m = with_all_roles();
        assert_eq!(
            storage_env(&m),
            [
                ("MEDIA_DIR", "/mnt/konak/nextcloud/media_dir".to_string()),
                ("NC_FILES", "/mnt/konak/nextcloud/nc_files".to_string()),
                ("STATE_DIR", "/var/lib/konak/apps/nextcloud/state".to_string()),
                ("THUMBS", "/var/lib/konak/cache/nextcloud/thumbs/x".to_string()),
            ]
        );
        // app-install.sh's lines: a cache entry's seed files follow its path.
        let mut seeded = m.clone();
        seeded.definition_mut().storage.insert("THUMBS".into(), catalog::Storage::Cache { path: "thumbs/x".into(), seed: vec![".immich".into(), "b".into()] });
        let lines = storage_lines(&seeded);
        assert!(lines.contains("THUMBS\t/var/lib/konak/cache/nextcloud/thumbs/x\t.immich b\n"), "{lines}");
        assert!(lines.contains("STATE_DIR\t/var/lib/konak/apps/nextcloud/state\n"), "{lines}");
        assert_eq!(storage_lines(&m).lines().count(), 4);
        assert!(storage_lines(&m).lines().all(|l| l.split('\t').count() == 2), "no seed field without seeds");
    }

    /// A chosen content folder, or a library, that leads into a WSL distro is refused before
    /// anything is written: a new install's folder with `install_folder_invalid`, a library (or a
    /// saved folder) at every mount with `storage_folder_invalid`.
    #[test]
    fn a_folder_that_leads_into_wsl_is_never_mounted() {
        let paths = crate::settings::tests::temp_paths("wsl-folders");
        let m = with_all_roles();
        let link = std::env::temp_dir().join(format!("konak-wsl-link-{}", std::process::id()));
        std::fs::create_dir_all(&link).unwrap();
        crate::settings::tests::leads_into_wsl(&link);
        let chosen: BTreeMap<String, String> = [("NC_FILES".to_string(), link.join("Files").to_string_lossy().to_string())].into();
        let new = new_record(&paths, &m, &chosen).map(|_| ());
        crate::settings::tests::leads_into_wsl(&paths.media);
        let library = mount_spec(&paths, &m, None, &BTreeMap::new(), true);
        let _ = std::fs::remove_dir_all(&link);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(new, Err(format!("install_folder_invalid: {}", chosen["NC_FILES"])));
        assert_eq!(library, Err(format!("storage_folder_invalid: {}", paths.media.display())));
    }

    /// A new install's record keeps the content folder it was given (`<content root>\<default
    /// name>`), so a rename or a moved content root never moves it; the mounts read it from there.
    #[test]
    fn storage_paths_saved_in_record() {
        let paths = crate::settings::tests::temp_paths("storage-paths");
        let m = with_all_roles();
        let rec = new_record(&paths, &m, &BTreeMap::new()).unwrap();
        let default = paths.data.join("nextcloud").to_string_lossy().to_string();
        assert_eq!(rec.storage_paths, [("NC_FILES".to_string(), default.clone())].into_iter().collect());
        records::save(&paths, &rec).unwrap();
        let Ok(Loaded::Known(loaded)) = records::load(&paths, "nextcloud") else { panic!("record not loaded") };
        assert_eq!(loaded.storage_paths, rec.storage_paths);
        // A new install (no record yet) makes its folders.
        let media = paths.media.to_string_lossy().to_string();
        let spec = mount_spec(&paths, &m, None, &BTreeMap::new(), true).unwrap();
        assert_eq!(spec, format!("MEDIA_DIR\t1000\t0750\tro\t{media}\nNC_FILES\t33\t0770\trw\t{default}\n"));
        assert!(std::path::Path::new(&default).is_dir() && paths.media.is_dir(), "a new install makes the Windows folders");
        // The content root moves later: the app keeps its folder; libraries follow this PC's folders.
        let mut moved = paths.clone();
        moved.data = paths.home.join("elsewhere");
        moved.media = paths.home.join("Media2");
        assert_eq!(mount_spec(&moved, &m, Some(&loaded.storage_paths), &BTreeMap::new(), true), Err(format!("storage_folder_missing: {}", moved.media.display())), "an installed app's folders are never made again");
        std::fs::create_dir_all(&moved.media).unwrap();
        let spec = mount_spec(&moved, &m, Some(&loaded.storage_paths), &BTreeMap::new(), true).unwrap();
        assert!(spec.ends_with(&format!("NC_FILES\t33\t0770\trw\t{default}\n")), "{spec}");
        // A content folder gone since: refused, not made empty.
        std::fs::remove_dir_all(&default).unwrap();
        assert_eq!(mount_spec(&moved, &m, Some(&loaded.storage_paths), &BTreeMap::new(), true), Err(format!("storage_folder_missing: {default}")));
        assert!(!std::path::Path::new(&default).exists());
        // A render that does not start the app (a web-port re-render of a stopped app) only rewrites
        // the units: the missing folder neither fails it nor is made.
        let spec = mount_spec(&moved, &m, Some(&loaded.storage_paths), &BTreeMap::new(), false).unwrap();
        assert!(spec.ends_with(&format!("NC_FILES\t33\t0770\trw\t{default}\n")), "{spec}");
        assert!(!std::path::Path::new(&default).exists());
        // A content entry the record does not name yet (no saved path) gets the default under the current root.
        let spec = mount_spec(&moved, &m, Some(&BTreeMap::new()), &BTreeMap::new(), true).unwrap();
        assert!(spec.contains(&format!("NC_FILES\t33\t0770\trw\t{}\n", moved.data.join("nextcloud").display())), "{spec}");
        let _ = std::fs::remove_dir_all(&paths.home);
    }

    /// A restore of an app new to this PC that leaves it stopped (no record on disk yet, render
    /// without `up`) makes its content and library folders, so the next start mounts them; the
    /// fake mount fails like systemd's when its Windows folder does not exist.
    #[test]
    fn a_stopped_restore_of_a_new_app_starts_later() {
        use base64::Engine;
        let paths = crate::settings::tests::temp_paths("restore-stopped-start");
        let m = with_all_roles().with_port(17110);
        let folders = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let (seen, log) = (folders.clone(), calls.clone());
        let fake = shell::fake::distro(move |script, args| {
            if script != crate::installer::STORAGE_SH {
                return ran_ok();
            }
            log.borrow_mut().push(args[..2].join(" "));
            if args[0] == "mounts-write" {
                let spec = String::from_utf8(base64::engine::general_purpose::STANDARD.decode(args[2]).unwrap()).unwrap();
                *seen.borrow_mut() = spec.lines().filter_map(|l| l.rsplit('\t').next().map(str::to_string)).collect();
            }
            if args[0] == "mounts-start" || args.get(3) == Some(&"start") {
                if let Some(f) = seen.borrow().iter().find(|f| !std::path::Path::new(f.as_str()).is_dir()) {
                    return shell::Out { ok: false, code: Some(5), text: format!("{FOLDER_MISSING}{f}") };
                }
            }
            ran_ok()
        });
        let rendered = render_restored(&paths, &m, "cloud", true, false, &BTreeMap::new());
        let made: Vec<bool> = folders.borrow().iter().map(|f| std::path::Path::new(f).is_dir()).collect();
        // The restore commits: the record names this PC's folders, the app is installed and stopped.
        let mut rec = crate::records::from_catalog(&m);
        rec.storage_paths = records::local_storage_paths(&paths, &m);
        records::save(&paths, &rec).unwrap();
        let mut s = state_with(&[("nextcloud", "cloud")]);
        s.apps[0].stopped = true;
        s.save(&paths);
        let started = start(&paths, "nextcloud");
        drop(fake);
        let calls = calls.borrow().clone();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(rendered, Ok(()));
        assert_eq!(made, [true, true], "library and content folder made by the stopped restore");
        assert_eq!(calls[0], "mounts-write nextcloud", "the render writes the units without starting them");
        assert!(calls[1..].iter().all(|c| c == "mounts-start nextcloud"), "{calls:?}");
        assert_eq!(started, Ok(()));
    }

    /// A restored app new to this PC with a folder chosen for its content mounts that folder (the
    /// spec storage.sh gets names it, and it is made), not the default.
    #[test]
    fn a_restored_new_app_mounts_its_chosen_folder() {
        use base64::Engine;
        let paths = crate::settings::tests::temp_paths("restore-chosen-mount");
        let chosen = outside("restore-chosen-mount").join("Cloud");
        let m = with_all_roles().with_port(17110);
        let specs = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let seen = specs.clone();
        let fake = shell::fake::distro(move |script, args| {
            if script == crate::installer::STORAGE_SH && args[0] == "mounts-write" {
                seen.borrow_mut().push(String::from_utf8(base64::engine::general_purpose::STANDARD.decode(args[2]).unwrap()).unwrap());
            }
            ran_ok()
        });
        let new: BTreeMap<String, String> = [("NC_FILES".to_string(), chosen.to_string_lossy().into_owned())].into_iter().collect();
        let rendered = render_restored(&paths, &m, "cloud", true, false, &new);
        drop(fake);
        let made = chosen.is_dir();
        let default_made = paths.data.join(m.default_name()).exists();
        let specs = specs.borrow().clone();
        let _ = std::fs::remove_dir_all(&paths.home);
        let _ = std::fs::remove_dir_all(chosen.parent().unwrap());
        assert_eq!(rendered, Ok(()));
        let content: Vec<&str> = specs.iter().flat_map(|s| s.lines()).filter(|l| l.starts_with("NC_FILES\t")).collect();
        assert_eq!(content.len(), 1, "{specs:?}");
        assert!(content[0].ends_with(&format!("\t{}", chosen.display())), "{content:?}");
        assert!(made && !default_made, "the chosen folder is made, the default is not");
    }

    /// Mounts written and started (`mounts-write ... start`: a rename, claim, update or restore
    /// that brings the app up) clear a boot skip, as `mounts-start` does: its route comes back at
    /// once, not only at the next app listing. Written without starting, the skip stays.
    /// An app whose `after_state_rewind` is still pending (it failed, or the app was stopped) is
    /// listed with `rewind_pending`, so the panel can say so; the others are not.
    #[test]
    fn the_list_names_an_app_whose_rewind_hook_is_pending() {
        let _one = BOOT_SKIP_TEST.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let paths = crate::settings::tests::temp_paths("list-rewind-pending");
        let mut s = state_with(&[("jellyfin", "films"), ("nextcloud", "git")]);
        s.rewind = vec!["jellyfin".into()];
        s.save(&paths);
        // Listed from their records, which know their ports.
        for (id, port) in [("jellyfin", 17101), ("nextcloud", 17102)] {
            records::save(&paths, &records::from_catalog(&catalog::get(id).unwrap().with_port(port))).unwrap();
        }
        let fake = shell::fake::distro(|_, _| shell::Out { ok: true, code: Some(0), text: "[]\n## skipped\n".into() });
        let listed: Vec<(String, bool)> = list(&paths).into_iter().map(|a| (a.id, a.rewind_pending)).collect();
        drop(fake);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(listed, [("jellyfin".to_string(), true), ("nextcloud".to_string(), false)]);
    }

    /// Repeated polls of a distro that does not answer write one line to install.log, not one per
    /// poll; a listing that works ends the streak.
    #[test]
    fn a_failing_podman_ps_is_logged_once_per_streak() {
        let _one = BOOT_SKIP_TEST.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let paths = crate::settings::tests::temp_paths("list-ps-streak");
        state_with(&[("jellyfin", "films")]).save(&paths);
        let log = || std::fs::read_to_string(paths.install_log()).unwrap_or_default();
        let fails = shell::fake::distro(|_, _| shell::Out { ok: false, code: None, text: "distro_not_responding".into() });
        for _ in 0..3 {
            list(&paths);
        }
        drop(fails);
        let streak = log();
        let works = shell::fake::distro(|_, _| shell::Out { ok: true, code: Some(0), text: "[]
## skipped
".into() });
        list(&paths);
        drop(works);
        let fails = shell::fake::distro(|_, _| shell::Out { ok: false, code: None, text: "distro_not_responding".into() });
        list(&paths);
        drop(fails);
        let after = log();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(streak.matches("podman ps failed").count(), 1, "{streak}");
        assert_eq!(after.matches("podman ps failed").count(), 2, "a new streak is logged again: {after}");
        assert_eq!(after.matches("podman ps works again").count(), 1, "{after}");
    }

    /// An installed app whose record is missing or unreadable has no known port: it is listed (so the
    /// user sees it and can remove it) without an address; only routing leaves it out. A legacy
    /// record's app stays unlisted, as before.
    #[test]
    fn the_list_shows_an_app_without_a_known_port_without_an_address() {
        let _one = BOOT_SKIP_TEST.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let paths = crate::settings::tests::temp_paths("list-no-port");
        state_with(&[("jellyfin", "films"), ("nextcloud", "git"), ("immich", "pics")]).save(&paths);
        records::save(&paths, &records::from_catalog(&catalog::get("jellyfin").unwrap().with_port(17101))).unwrap();
        write_record(&paths, "nextcloud", "{oops");
        let fake = shell::fake::distro(|_, _| shell::Out { ok: true, code: Some(0), text: "[]
## skipped
".into() });
        let listed: Vec<_> = list(&paths).into_iter().map(|a| (a.id, a.url, a.local_url, a.port)).collect();
        drop(fake);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(
            listed,
            [
                ("jellyfin".to_string(), Some("http://films.local".to_string()), Some("http://127.0.0.1:17101".to_string()), Some(17101)),
                ("nextcloud".to_string(), None, None, None),
                ("immich".to_string(), None, None, None),
            ]
        );
    }

    /// Such an app can be removed (with or without its data), like any other.
    #[test]
    fn an_app_without_a_known_port_can_be_removed() {
        for delete_data in [false, true] {
            let paths = crate::settings::tests::temp_paths(&format!("remove-no-port-{delete_data}"));
            state_with(&[("nextcloud", "git"), ("immich", "pics")]).save(&paths);
            write_record(&paths, "nextcloud", "{oops");
            let removed = [remove_with(&paths, "nextcloud", delete_data, &|_, _| ran_ok()), remove_with(&paths, "immich", delete_data, &|_, _| ran_ok())];
            let left = State::load(&paths).apps.len();
            let _ = std::fs::remove_dir_all(&paths.home);
            assert_eq!(removed, [Ok(()), Ok(())], "delete data {delete_data}");
            assert_eq!(left, 0);
        }
    }

    /// Held by the tests that change the process-wide boot-skip list.
    pub(crate) static BOOT_SKIP_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn mounts_started_by_a_write_clear_a_boot_skip() {
        let _one = BOOT_SKIP_TEST.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let paths = crate::settings::tests::temp_paths("mounts-write-skip");
        let mut m = catalog::get("jellyfin").unwrap().clone();
        m.definition_mut().id = "skip-write-test".into();
        let fake = shell::fake::distro(|_, _| ran_ok());
        BOOT_SKIPPED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(m.id().to_string());
        let written = write_mounts(&paths, &m, false, &BTreeMap::new());
        let after_write = boot_skipped(m.id());
        let started = write_mounts(&paths, &m, true, &BTreeMap::new());
        let after_start = boot_skipped(m.id());
        drop(fake);
        clear_boot_skipped(m.id());
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!((written, started), (Ok(()), Ok(())));
        assert!(after_write, "units written without starting them leave the skip");
        assert!(!after_start, "units started clear the skip");
    }

    /// With more than one content entry, each gets its own folder under the app's default one.
    #[test]
    fn two_content_entries_get_their_own_folders() {
        let paths = crate::settings::tests::temp_paths("storage-paths-two");
        let mut m = with_all_roles();
        m.definition_mut().storage.insert("UPLOADS".into(), catalog::Storage::Content { owner: 33, mode: "0770".into() });
        let rec = new_record(&paths, &m, &BTreeMap::new()).unwrap();
        let _ = std::fs::remove_dir_all(&paths.home);
        let app = paths.data.join("nextcloud");
        let want: BTreeMap<String, String> = [("NC_FILES", "nc_files"), ("UPLOADS", "uploads")].into_iter().map(|(v, f)| (v.to_string(), app.join(f).to_string_lossy().into_owned())).collect();
        assert_eq!(rec.storage_paths, want);
    }

    /// Only an absolute drive path without quotes or control characters goes into a mount unit.
    #[test]
    fn windows_folders_are_checked_before_mounting() {
        for ok in [r"C:\Users\u\Konak\Data\nextcloud", r"D:\Konak Data\it's 100%", r"C:\.hidden\a..b", r"E:\"] {
            assert!(windows_folder_ok(ok), "{ok}");
        }
        for bad in [r"Data\x", r"\\server\share", r"C:", r"C:x", "C:\\a\"b", "C:\\a\nb", "C:\\a\tb", "C:\\a\u{7f}b", "", r"C:\a\..\b", r"C:\a\..", r"C:\.\b", r"C:\a\.", r"C:\a/b", r"C:\a/../b", r"C:\a*", r"C:\a?b", r"C:\a<b", r"C:\a>b", r"C:\a|b", r"C:\a:b", r"C:\a\b::$INDEX_ALLOCATION", r"C:\Konak.", r"C:\a.\b", r"C:\a ", r"C:\a \b"] {
            assert!(!windows_folder_ok(bad), "{bad:?}");
        }
        let paths = crate::settings::tests::temp_paths("storage-paths-bad");
        let m = with_all_roles();
        let saved = [("NC_FILES".to_string(), "C:\\a\"b".to_string())].into_iter().collect();
        std::fs::create_dir_all(&paths.media).unwrap();
        // A saved folder (start, restore, rename) has nothing to choose: a neutral code. Only a new
        // install's folder asks the user to choose another.
        let saved_bad = mount_spec(&paths, &m, Some(&saved), &BTreeMap::new(), true);
        let new_bad = mount_spec(&paths, &m, None, &saved, true);
        assert_eq!(saved_bad, Err("storage_folder_invalid: C:\\a\"b".to_string()));
        assert_eq!(new_bad, Err("install_folder_invalid: C:\\a\"b".to_string()));
        // A restore of an app new to this PC (no record yet, no folder chosen) has nothing to
        // choose either: its default folder is not one the user picked.
        let mut odd = paths.clone();
        odd.data = std::path::PathBuf::from("C:\\a\"b");
        let restored_bad = mount_spec(&odd, &m, None, &BTreeMap::new(), true);
        assert_eq!(restored_bad, Err(format!("storage_folder_invalid: {}", odd.data.join("nextcloud").display())));
        let _ = std::fs::remove_dir_all(&paths.home);
    }

    /// storage.sh's exit 5 with its marker line is the folder the user must bring back.
    #[test]
    fn folder_missing_is_read_from_storage_output() {
        let out = |ok, code, text: &str| shell::Out { ok, code: Some(code), text: text.into() };
        assert_eq!(mounts_result(&out(true, 0, "")), Ok(()));
        assert_eq!(mounts_result(&out(false, 5, "Job failed\nstorage_folder_missing: E:\\Gone\\files\n")), Err(r"storage_folder_missing: E:\Gone\files".to_string()));
        for (code, text) in [(5, "no marker"), (1, r"storage_folder_missing: E:\x")] {
            let e = mounts_result(&out(false, code, text)).unwrap_err();
            assert!(e.starts_with("storage_mounts_failed: ") && e.ends_with(text), "a code, the output in the details: {e}");
        }
    }

    /// "Start afresh" works only on an app that is not installed: an installed one is refused
    /// (`forget_installed`) before anything runs, and so is an unknown id.
    #[test]
    fn forget_installed() {
        let paths = set_up("forget-installed");
        state_with(&[("jellyfin", "media")]).save(&paths);
        crate::records::save(&paths, &crate::records::from_catalog(catalog::get("jellyfin").unwrap())).unwrap();
        let calls = Calls::default();
        let installed = forget_kept_with(&paths, "jellyfin", &recorder(&calls, &|_, _| ran_ok()));
        let unknown = forget_kept_with(&paths, "no-such-app", &recorder(&calls, &|_, _| ran_ok()));
        let bad = forget_kept_with(&paths, "../x", &recorder(&calls, &|_, _| ran_ok()));
        let record = crate::records::load(&paths, "jellyfin");
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(installed, Err("forget_installed".to_string()));
        assert_eq!(unknown, Err("unknown_app".to_string()));
        assert_eq!(bad, Err("unknown_app".to_string()));
        assert!(calls.borrow().is_empty(), "{:?}", calls.borrow());
        assert!(matches!(record, Ok(Loaded::Known(_))));
    }

    /// While an update or a restore of the app did not finish, its recovery at the next start works
    /// on that data: "Start afresh" is refused (`forget_pending`) before anything runs. Another
    /// app's pending operation does not block it.
    #[test]
    fn forget_pending() {
        for (file, body, refused) in [
            ("update-inflight.json", r#"{"id":"vaultwarden"}"#, true),
            ("restore-inflight.json", r#"{"app":"vaultwarden","had_old":false,"old":null,"phase":"restore"}"#, true),
            ("restore-inflight.json", r#"{"app":"nextcloud","had_old":false,"old":null,"phase":"restore"}"#, false),
            // A marker that cannot be read may name this app: refused, fail closed.
            ("update-inflight.json", "not json", true),
            ("restore-inflight.json", "", true),
        ] {
            let paths = set_up("forget-pending");
            crate::records::save(&paths, &crate::records::from_catalog(catalog::get("vaultwarden").unwrap())).unwrap();
            std::fs::write(paths.home.join(file), body).unwrap();
            let calls = Calls::default();
            let r = forget_kept_with(&paths, "vaultwarden", &recorder(&calls, &|_, _| ran_ok()));
            let record = crate::records::load(&paths, "vaultwarden");
            let _ = std::fs::remove_dir_all(&paths.home);
            if refused {
                assert_eq!(r, Err("forget_pending".to_string()), "{file}");
                assert!(calls.borrow().is_empty(), "{file}: {:?}", calls.borrow());
                assert!(matches!(record, Ok(Loaded::Known(_))), "{file}");
            } else {
                assert_eq!(r, Ok(()), "{body}");
            }
        }
    }

    /// "Start afresh" deletes what Konak kept of a removed app with the delete-data removal steps
    /// (containers and volumes, mount units, the subvolume with every `<id>@*` and leftover, the
    /// cache), then its record, its pending rewind and its backup-include entries. Every script gets
    /// the app id only: nothing runs on a Windows path, and the kept Windows folder and its files
    /// stay. The next install is a new one, with the default folders. A failed step stops the rest
    /// and keeps the record.
    #[test]
    fn forget_kept_deletes_konaks_data_and_never_a_windows_folder() {
        let paths = set_up("forget-kept");
        let base = outside("forget-kept");
        let folder = base.join("Kept");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("photo.jpg"), b"mine").unwrap();
        let mut kept = records::from_catalog(catalog::get("nextcloud").unwrap());
        kept.storage_paths = [("NC_FILES".to_string(), folder.to_string_lossy().into_owned())].into_iter().collect();
        records::save(&paths, &kept).unwrap();
        records::save(&paths, &kept).unwrap();
        update_state(&paths, |s| s.rewind = vec!["nextcloud".into(), "vaultwarden".into()]).unwrap();
        crate::settings::update(&paths, |s| {
            s.backup.include.content = vec!["nextcloud".into(), "jellyfin".into()];
            s.backup.include.apps = vec!["nextcloud".into(), "jellyfin".into()];
        })
        .unwrap();
        // A failed step: nothing after it runs and the record stays, so the user can try again.
        let failed_calls = Calls::default();
        let fail = |name: &str, args: &[&str]| if name == "storage" && args[0] == "mounts-remove" { shell::Out { ok: false, code: Some(1), text: "busy".into() } } else { ran_ok() };
        let failed = forget_kept_with(&paths, "nextcloud", &recorder(&failed_calls, &fail));
        let after_failure = records::load(&paths, "nextcloud");
        let calls = Calls::default();
        let r = forget_kept_with(&paths, "nextcloud", &recorder(&calls, &|_, _| ran_ok()));
        let record = records::load(&paths, "nextcloud");
        let prev_left = paths.records_dir().join("nextcloud.json.prev").exists();
        let rewind = State::load(&paths).rewind;
        let include = crate::settings::load(&paths).backup.include;
        let files_left = std::fs::read(folder.join("photo.jpg")).ok();
        let fresh = install_definition(&paths, &State::load(&paths), "nextcloud", &BTreeMap::new());
        let defaults = records::content_folders(&paths, &kept.definition, &BTreeMap::new());
        let _ = std::fs::remove_dir_all(&paths.home);
        let _ = std::fs::remove_dir_all(&base);
        assert!(failed.as_ref().is_err_and(|e| e.contains("busy")), "{failed:?}");
        assert!(!failed_calls.borrow().iter().any(|(_, a)| a[0] == "app-delete"), "{:?}", failed_calls.borrow());
        assert!(matches!(after_failure, Ok(Loaded::Known(_))), "kept after a failed step");
        assert_eq!(r, Ok(()));
        assert_eq!(
            *calls.borrow(),
            [call("remove", &["nextcloud", "--delete-data"]), call("storage", &["mounts-remove", "nextcloud"]), call("storage", &["app-delete", "nextcloud"])]
        );
        assert!(calls.borrow().iter().flat_map(|(_, a)| a).all(|a| !a.contains('\\') && !a.contains(':')), "no Windows path: {:?}", calls.borrow());
        assert_eq!(record, Ok(Loaded::Missing));
        assert!(!prev_left);
        assert_eq!(rewind, ["vaultwarden"]);
        assert_eq!(include.content, ["jellyfin"]);
        assert_eq!(include.apps, ["jellyfin"]);
        assert_eq!(files_left.as_deref(), Some(&b"mine"[..]), "the Windows folder and its files stay");
        let (_, rec, _) = fresh.unwrap();
        assert_eq!(rec.map(|r| records::content_folders(&paths, &r.definition, &r.storage_paths)), Some(defaults), "a new record with the default folders");
    }

    /// The panel's list of apps with kept data: not installed, with a record; the content folders of
    /// a readable record, none for one that cannot be read.
    #[test]
    fn kept_apps_lists_removed_apps_with_a_record() {
        let paths = set_up("kept-apps");
        state_with(&[("jellyfin", "media")]).save(&paths);
        for id in ["jellyfin", "nextcloud"] {
            records::save(&paths, &records::from_catalog(catalog::get(id).unwrap())).unwrap();
        }
        write_record(&paths, "vaultwarden", "not json");
        let got = kept_apps(&paths);
        let nextcloud: Vec<String> = records::content_folders(&paths, catalog::get("nextcloud").unwrap(), &BTreeMap::new()).into_values().collect();
        let mut moved = records::from_catalog(catalog::get("nextcloud").unwrap());
        moved.storage_paths = [("NC_FILES".to_string(), r"D:\Cloud".to_string())].into_iter().collect();
        records::save(&paths, &moved).unwrap();
        let elsewhere = kept_apps(&paths).into_iter().find(|k| k.id == "nextcloud");
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(elsewhere, Some(KeptApp { id: "nextcloud".into(), folders: vec![r"D:\Cloud".into()], default_folders: vec![] }));
        assert_eq!(
            got,
            [KeptApp { id: "nextcloud".into(), folders: nextcloud.clone(), default_folders: nextcloud }, KeptApp { id: "vaultwarden".into(), folders: vec![], default_folders: vec![] }],
            "a kept folder that is the default is suggested again by a new install"
        );
    }

    /// A settings file that cannot be read refuses before anything runs (`forget_settings_failed`),
    /// so the dialog's "its backup choices go" stays true; the record stays and a retry works.
    #[test]
    fn forget_kept_with_unreadable_settings_is_refused_and_retryable() {
        let paths = set_up("forget-settings");
        records::save(&paths, &records::from_catalog(catalog::get("nextcloud").unwrap())).unwrap();
        let settings = paths.home.join("settings.json");
        std::fs::write(&settings, "not json").unwrap();
        let calls = Calls::default();
        let refused = forget_kept_with(&paths, "nextcloud", &recorder(&calls, &|_, _| ran_ok()));
        let record = records::load(&paths, "nextcloud");
        std::fs::remove_file(&settings).unwrap();
        let retried = forget_kept_with(&paths, "nextcloud", &|_, _| ran_ok());
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(refused.as_ref().is_err_and(|e| e.starts_with("forget_settings_failed: ")), "{refused:?}");
        assert!(calls.borrow().is_empty(), "{:?}", calls.borrow());
        assert!(matches!(record, Ok(Loaded::Known(_))));
        assert_eq!(retried, Ok(()));
    }

    /// An app selection that names only this app is left as it is: taking it out would make the
    /// selection empty, which means every app.
    #[test]
    fn forget_kept_never_turns_an_app_selection_into_all_apps() {
        let paths = set_up("forget-selection");
        records::save(&paths, &records::from_catalog(catalog::get("nextcloud").unwrap())).unwrap();
        crate::settings::update(&paths, |s| {
            s.backup.include.apps = vec!["nextcloud".into()];
            s.backup.include.content = vec!["nextcloud".into()];
        })
        .unwrap();
        let r = forget_kept_with(&paths, "nextcloud", &|_, _| ran_ok());
        let include = crate::settings::load(&paths).backup.include;
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r, Ok(()));
        assert_eq!(include.apps, ["nextcloud"]);
        assert!(include.content.is_empty());
    }

    /// Tests that expect a given port hold this, so they never take each other's.
    static PORT_TEST: Mutex<()> = Mutex::new(());

    fn port_test() -> std::sync::MutexGuard<'static, ()> {
        PORT_TEST.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The probe of the port tests: only the top of the block is free, so the other tests' installs
    /// (which probe for real and take ports from the bottom) never meet these.
    fn high(port: u16) -> bool {
        port >= 17180
    }

    /// Item 45.22: `high` and the `port_for_*` tests name ports of this block (17101, 17180-17191),
    /// so a changed block fails here, with the reason, rather than in those tests or not at all.
    #[test]
    fn the_port_tests_hold_for_this_block() {
        assert_eq!(catalog::PORT_RANGE, 17100..=17199, "the port_for_* tests name ports of the block: move them with it");
        assert!((17180..=17199).all(|p| high(p) && catalog::PORT_RANGE.contains(&p)) && !high(17179));
    }

    fn save_with_port(paths: &Paths, id: &str, port: u16) {
        let mut m = catalog::get("jellyfin").unwrap().with_port(port);
        m.definition_mut().id = id.to_string();
        records::save(paths, &records::from_catalog(&m)).unwrap();
    }

    /// Rule 1: the app's own record keeps its port, without a probe (the app may be running on it);
    /// a newer record's port counts too. A port another record also holds is not trusted.
    #[test]
    fn port_for_keeps_the_apps_own_port_without_a_probe() {
        let _t = port_test();
        let paths = set_up("port-own");
        save_with_port(&paths, "jellyfin", 17101);
        let own = port_for_with(&paths, "jellyfin", Some(17190), &|_| false).map(|l| l.port);
        write_record(&paths, "nextcloud", &format!(r#"{{"format":{},"definition":{{"port":17102,"health_path":"/h"}}}}"#, records::FORMAT + 1));
        let newer = port_for_with(&paths, "nextcloud", None, &|_| false).map(|l| l.port);
        save_with_port(&paths, "immich", 17101);
        let shared = port_for_with(&paths, "jellyfin", None, &high).map(|l| l.port);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(own, Ok(17101));
        assert_eq!(newer, Ok(17102));
        assert_eq!(shared, Ok(17180));
    }

    /// Rule 2: the wanted port, when it is in the block, no other record or lease holds it and it is
    /// free; else the lowest free one.
    #[test]
    fn port_for_gives_the_wanted_port_when_it_is_free() {
        let _t = port_test();
        let paths = set_up("port-wanted");
        save_with_port(&paths, "nextcloud", 17185);
        let got = |wanted: u16| port_for_with(&paths, "jellyfin", Some(wanted), &high).map(|l| l.port);
        let (free, held, busy, outside) = (got(17190), got(17185), got(17150), got(8080));
        let held_by_a_lease = {
            let _lease = port_for_with(&paths, "immich", Some(17191), &high).unwrap();
            got(17191)
        };
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(free, Ok(17190));
        for (what, r) in [("another record's", held), ("not free", busy), ("outside the block", outside), ("leased", held_by_a_lease)] {
            assert_eq!(r, Ok(17180), "{what}");
        }
    }

    /// Rule 3: the lowest port of the block no record (installed or kept) holds, no lease holds and
    /// that is free.
    #[test]
    fn port_for_gives_the_lowest_free_port_of_the_block() {
        let _t = port_test();
        let paths = set_up("port-lowest");
        // Removed with its data kept: not installed, its port still taken.
        save_with_port(&paths, "nextcloud", 17180);
        let got = port_for_with(&paths, "jellyfin", None, &high).map(|l| l.port);
        let kept_wanted = port_for_with(&paths, "jellyfin", Some(17180), &high).map(|l| l.port);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(got, Ok(17181));
        assert_eq!(kept_wanted, Ok(17181), "a kept app's port is never given out");
    }

    /// Rule 4: no port left, `install_no_free_port`: every port taken by records, or none free.
    #[test]
    fn port_for_refuses_when_no_port_is_left() {
        let _t = port_test();
        let paths = set_up("port-none");
        let none_free = port_for_with(&paths, "jellyfin", Some(17190), &|_| false).map(|l| l.port);
        for (i, port) in catalog::PORT_RANGE.enumerate() {
            save_with_port(&paths, &format!("app{i}"), port);
        }
        let all_held = port_for_with(&paths, "jellyfin", None, &|_| true).map(|l| l.port);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(none_free, Err("install_no_free_port".to_string()));
        assert_eq!(all_held, Err("install_no_free_port".to_string()));
    }

    /// Two leases held at once never share a port; a dropped one is given out again.
    #[test]
    fn leases_held_at_once_differ_and_a_dropped_one_is_free_again() {
        let _t = port_test();
        let paths = set_up("port-leases");
        let a = port_for_with(&paths, "jellyfin", None, &high).unwrap();
        let b = port_for_with(&paths, "nextcloud", None, &high).unwrap();
        let (pa, pb) = (a.port, b.port);
        drop(a);
        let c = port_for_with(&paths, "immich", None, &high).map(|l| l.port);
        drop(b);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_ne!(pa, pb);
        assert_eq!(c, Ok(pa));
    }

    /// A new install renders on the port it was given and saves it in its record; another app gets
    /// another one; a removal that keeps the data keeps its port, which the reinstall gets back. At no
    /// point do two records hold one port.
    #[test]
    fn installs_save_the_port_they_rendered_with() {
        let paths = set_up("port-installs");
        let seen = std::cell::RefCell::new(vec![]);
        let render = |m: &Manifest, _: &str, _: bool, _: WebPorts, _: &BTreeMap<String, String>| -> Result<(), String> {
            seen.borrow_mut().push((m.id().to_string(), m.port()));
            Ok(())
        };
        let install = |id: &'static str| install_with(&paths, id, &InstallChoices::default(), &take(&paths, id), &render, &created, &no_hook).map(|_| ());
        let port = |id: &str| match records::load(&paths, id) {
            Ok(Loaded::Known(r)) => r.definition.port(),
            other => panic!("{id}: {other:?}"),
        };
        let mut in_use = vec![];
        let mut steps = vec![install("jellyfin"), install("vaultwarden")];
        in_use.push(records::ports_in_use(&paths));
        let (jellyfin, vaultwarden) = (port("jellyfin"), port("vaultwarden"));
        steps.push(remove_with(&paths, "vaultwarden", false, &|_, _| ran_ok()));
        steps.push(install("immich"));
        in_use.push(records::ports_in_use(&paths));
        steps.push(install("vaultwarden"));
        in_use.push(records::ports_in_use(&paths));
        let (immich, vaultwarden_again) = (port("immich"), port("vaultwarden"));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(steps.iter().all(Result::is_ok), "{steps:?}");
        assert_eq!(*seen.borrow(), [("jellyfin".to_string(), jellyfin), ("vaultwarden".to_string(), vaultwarden), ("immich".to_string(), immich), ("vaultwarden".to_string(), vaultwarden)]);
        for p in [jellyfin, vaultwarden, immich] {
            assert!(catalog::PORT_RANGE.contains(&p), "{p}");
        }
        assert!(jellyfin != vaultwarden && immich != jellyfin && immich != vaultwarden);
        assert_eq!(vaultwarden_again, vaultwarden, "the reinstall over kept data keeps its port");
        for ports in in_use {
            let mut only: Vec<u16> = ports.iter().map(|(_, p)| *p).collect();
            only.sort();
            only.dedup();
            assert_eq!(only.len(), ports.len(), "{ports:?}");
        }
    }

    /// A reinstall over a kept record renders and keeps the record's port.
    #[test]
    fn a_reinstall_over_a_kept_record_keeps_its_port() {
        let paths = set_up("port-reinstall");
        records::save(&paths, &records::from_catalog(&catalog::get("jellyfin").unwrap().with_port(17177))).unwrap();
        let seen = std::cell::Cell::new(0);
        let r = install_with(&paths, "jellyfin", &InstallChoices::default(), &take(&paths, "jellyfin"), &|m, _, _, _, _| {
            seen.set(m.port());
            Ok(())
        }, &created, &no_hook);
        let rec = records::load(&paths, "jellyfin");
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(seen.get(), 17177);
        assert!(matches!(rec, Ok(Loaded::Known(r)) if r.definition.port() == 17177));
    }

    /// A failed new install saves no record and holds no port afterwards.
    /// The port leases are process-wide, and other tests' installs and restores lease from the bottom
    /// of the block: this test's home holds 17100-17189 in records and it holds the port tests' lock
    /// (`port_test`, whose tests use 17180 and up), so the port it frees is one no other test takes.
    #[test]
    fn a_failed_install_leaves_no_reservation() {
        let _t = port_test();
        let paths = set_up("port-failed");
        for (i, port) in (17100..=17189).enumerate() {
            let mut m = catalog::get("nextcloud").unwrap().with_port(port);
            m.definition_mut().id = format!("other{i}");
            records::save(&paths, &records::from_catalog(&m)).unwrap();
        }
        let seen = std::cell::Cell::new(0);
        let r = install_with(&paths, "jellyfin", &InstallChoices::default(), &take(&paths, "jellyfin"), &|m, _, _, _, _| {
            seen.set(m.port());
            assert!(PORT_RESERVED.lock().unwrap_or_else(|e| e.into_inner()).contains(&m.port()), "held while the install runs");
            Err("jellyfin did not answer on /health within 300 seconds".into())
        }, &created, &no_hook);
        let reserved = PORT_RESERVED.lock().unwrap_or_else(|e| e.into_inner()).contains(&seen.get());
        let rec = records::load(&paths, "jellyfin");
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(r.is_err());
        assert!(catalog::PORT_RANGE.contains(&seen.get()) && seen.get() >= 17190, "{}", seen.get());
        assert!(!reserved, "the port is free again");
        assert_eq!(rec, Ok(Loaded::Missing));
    }

    /// Port 0 (a published definition) never reaches a script. A record's own port does, also one
    /// outside the block: installs made before 2026-11-27 hold a port of the old 47100-47199 block,
    /// and the block applies only when Konak assigns a port.
    #[test]
    fn port_of_refuses_a_definition_without_a_port() {
        let m = catalog::get("jellyfin").unwrap();
        assert_eq!(port_of(m), Err("install_no_port".to_string()));
        assert_eq!(port_of(&m.with_port(47101)), Ok(47101));
        assert_eq!(port_of(&m.with_port(17123)), Ok(17123));
    }

    /// A repair whose definition has no port (no record, and the `.env` gave none) is refused before
    /// it writes or starts any mount unit: those would point at default folders, not the user's.
    #[test]
    fn a_repair_without_a_port_touches_no_mount() {
        let paths = set_up("repair-no-port");
        let mut s = State::load(&paths);
        s.apps.push(InstalledApp { id: "jellyfin".into(), name: "movies".into(), installed_unix: 1, claimed: true, stopped: false, last_update: None, skipped_revision: None });
        s.save(&paths);
        let seen = std::rc::Rc::new(std::cell::RefCell::new(vec![]));
        let log = seen.clone();
        let _fake = shell::fake::distro(move |_, args| {
            log.borrow_mut().push(args.first().map(|a| a.to_string()).unwrap_or_default());
            shell::Out { ok: true, code: Some(0), text: String::new() }
        });
        let r = install(&paths, "jellyfin", &InstallChoices::default());
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(r.map(|_| ()), Err("install_no_port".to_string()));
        assert!(!seen.borrow().iter().any(|a| a.starts_with("mounts")), "{:?}", seen.borrow());
    }

    /// An app installed before 2026-11-27 (record port 47101) is rendered on it, by a repair,
    /// rename or update step (`run_install`) and by a rollback (`render_restored`).
    #[test]
    fn a_record_on_an_old_block_port_is_rendered_on_it() {
        let paths = set_up("port-old-block");
        let m = catalog::get("jellyfin").unwrap().with_port(47101);
        records::save(&paths, &records::from_catalog(&m)).unwrap();
        let seen = std::rc::Rc::new(std::cell::RefCell::new(vec![]));
        let log = seen.clone();
        let _fake = shell::fake::distro(move |script, args| {
            if script == INSTALL_SH {
                log.borrow_mut().push(args[1].to_string());
            }
            shell::Out { ok: true, code: Some(0), text: String::new() }
        });
        let render = run_install(&paths, &m, "movies", true, None, WebPorts::STANDARD, false);
        let rollback = render_restored(&paths, &m, "movies", true, false, &BTreeMap::new());
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!((render, rollback), (Ok(()), Ok(())));
        assert_eq!(*seen.borrow(), ["47101", "47101"]);
    }

    /// The definition being installed can declare a secret no record on disk has yet (a restore
    /// writes the record after the install): its value is masked in the failure text too.
    #[test]
    fn an_install_failure_masks_the_definitions_own_secrets() {
        let paths = set_up("install-own-secret");
        let mut m = catalog::get("jellyfin").unwrap().with_port(17101);
        m.definition_mut().secrets.push("ONLY_IN_THIS_DEFINITION".into());
        let value = "0123456789abcdef".repeat(4);
        let v = value.clone();
        let _fake = shell::fake::distro(move |script, _| {
            if script == INSTALL_SH {
                shell::Out { ok: false, code: Some(1), text: format!("db refused password {v}") }
            } else {
                shell::Out { ok: true, code: Some(0), text: format!("ONLY_IN_THIS_DEFINITION={v}\n") }
            }
        });
        let r = run_install(&paths, &m, "movies", true, None, WebPorts::STANDARD, false);
        let _ = std::fs::remove_dir_all(&paths.home);
        let e = r.unwrap_err();
        assert!(!e.contains(&value) && e.contains("[redacted]"), "{e}");
    }

    /// The same for a hook's output: a restore runs the app's hook before it saves the record.
    #[test]
    fn a_hook_output_masks_the_definitions_own_secrets() {
        let paths = set_up("hook-own-secret");
        let mut m = catalog::get("jellyfin").unwrap().with_port(17101);
        m.definition_mut().secrets.push("ONLY_IN_THIS_DEFINITION".into());
        let value = "fedcba9876543210".repeat(4);
        let v = value.clone();
        let _fake = shell::fake::distro(move |script, _| {
            if script == HOOK_SH {
                shell::Out { ok: true, code: Some(0), text: format!("rescan with {v}") }
            } else {
                shell::Out { ok: true, code: Some(0), text: format!("ONLY_IN_THIS_DEFINITION={v}\n") }
            }
        });
        let out = run_hook(&paths, &m, "echo x");
        let _ = std::fs::remove_dir_all(&paths.home);
        let out = out.unwrap();
        assert!(!out.contains(&value) && out.contains("[redacted]"), "{out}");
    }

    /// The app's own record port outside the block is kept by `port_for` (an update with an
    /// unreadable saved record, a restore onto this PC); a port Konak assigns comes from the block.
    #[test]
    fn port_for_keeps_an_old_block_port_of_the_apps_own_record() {
        let _t = port_test();
        let paths = set_up("port-own-old-block");
        save_with_port(&paths, "jellyfin", 47101);
        let own = port_for_with(&paths, "jellyfin", None, &high).map(|l| l.port);
        let wanted = port_for_with(&paths, "nextcloud", Some(47102), &high).map(|l| l.port);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(own, Ok(47101));
        assert_eq!(wanted, Ok(17180));
    }

    /// `.env` carries the port of the record the app is rendered from.
    /// An unclaimed app whose definition has `first_login` (its password one of its `secrets`),
    /// installed with a record on port 17105; `claimed` as given.
    fn first_login_app(tag: &str, claimed: bool, first_login: bool) -> Paths {
        let paths = crate::settings::tests::temp_paths(tag);
        let mut s = State::default();
        s.apps.push(InstalledApp { id: "memos".into(), name: "notes".into(), installed_unix: 1, claimed, stopped: false, last_update: None, skipped_revision: None });
        s.save(&paths);
        let mut m = catalog::get("memos").unwrap().with_port(17105);
        m.definition_mut().secrets.push("FIRST_PASSWORD".into());
        if first_login {
            m.definition_mut().first_login = Some(catalog::FirstLogin { user: "admin".into(), password: "FIRST_PASSWORD".into() });
        }
        records::save(&paths, &records::from_catalog(&m)).unwrap();
        paths
    }

    const FIRST_VALUE: &str = "0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";

    /// The password is read from the app's `.env` in the distro, by `FIRST_LOGIN_SH` with the app id
    /// and the variable as arguments (never inside the script), and only that one value comes back.
    #[test]
    fn the_first_login_password_is_read_on_request_for_an_unclaimed_app() {
        let paths = first_login_app("first-login-ok", false, true);
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::<(String, Vec<String>)>::new()));
        let c = calls.clone();
        let fake = shell::fake::distro(move |script, args| {
            c.borrow_mut().push((script.to_string(), args.iter().map(|a| a.to_string()).collect()));
            shell::Out { ok: true, code: Some(0), text: format!("wsl: a warning on stderr\n{FIRST_LOGIN_LINE}{FIRST_VALUE}\n") }
        });
        let got = first_login_password(&paths, "memos");
        drop(fake);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(got.as_deref(), Ok(FIRST_VALUE));
        let calls = calls.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, FIRST_LOGIN_SH);
        assert_eq!(calls[0].1, ["memos", "FIRST_PASSWORD"]);
        assert!(!FIRST_LOGIN_SH.contains("FIRST_PASSWORD"));
    }

    /// Every other case is refused with a code, without asking the distro: not installed, claimed,
    /// no `first_login`, no readable record.
    #[test]
    fn the_first_login_password_is_refused_without_reading_it() {
        let asked = std::rc::Rc::new(std::cell::Cell::new(0));
        let a = asked.clone();
        let _fake = shell::fake::distro(move |_, _| {
            a.set(a.get() + 1);
            shell::Out { ok: true, code: Some(0), text: format!("{FIRST_LOGIN_LINE}{FIRST_VALUE}\n") }
        });
        let claimed = first_login_app("first-login-claimed", true, true);
        let none = first_login_app("first-login-none", false, false);
        let no_record = first_login_app("first-login-no-record", false, true);
        std::fs::remove_file(records::path(&no_record, "memos").unwrap()).unwrap();
        let got = [
            first_login_password(&claimed, "jellyfin"),
            first_login_password(&claimed, "memos"),
            first_login_password(&none, "memos"),
            first_login_password(&no_record, "memos"),
        ];
        for p in [&claimed, &none, &no_record] {
            let _ = std::fs::remove_dir_all(&p.home);
        }
        assert_eq!(got, [Err("not_installed".to_string()), Err("first_login_claimed".into()), Err("first_login_none".into()), Err("first_login_none".into())]);
        assert_eq!(asked.get(), 0, "the distro was asked");
    }

    /// A failed or odd read is an error code only: nothing the distro said, so never the value.
    #[test]
    fn a_failed_first_login_read_carries_no_value() {
        let paths = first_login_app("first-login-fail", false, true);
        let read = |ok: bool, code: i32, text: String| {
            let _fake = shell::fake::distro(move |_, _| shell::Out { ok, code: Some(code), text: text.clone() });
            first_login_password(&paths, "memos")
        };
        let got = [
            read(false, 3, format!("{FIRST_LOGIN_LINE}{FIRST_VALUE}\nthen it failed")),
            read(false, 124, "distro_not_responding".into()),
            read(true, 0, format!("{FIRST_VALUE}\n")),
            read(true, 0, format!("{FIRST_LOGIN_LINE}{FIRST_VALUE}\n{FIRST_LOGIN_LINE}{FIRST_VALUE}\n")),
            read(true, 0, format!("{FIRST_LOGIN_LINE}\n")),
            read(true, 0, format!("{FIRST_LOGIN_LINE}{FIRST_VALUE}\u{1b}[0m\n")),
        ];
        let _ = std::fs::remove_dir_all(&paths.home);
        let want = ["first_login_unreadable", "distro_not_responding", "first_login_unreadable", "first_login_unreadable", "first_login_unreadable", "first_login_unreadable"];
        for (g, w) in got.iter().zip(want) {
            assert_eq!(g.as_ref().unwrap_err(), w);
        }
    }

    /// `FIRST_LOGIN_SH` in Git's bash, over a folder laid out like the distro's: the one variable's
    /// value on its marked line and nothing else of `.env`; a refused id or name, a missing `.env` or
    /// variable, and a `.env` that is not a plain file each fail without output.
    #[test]
    fn the_first_login_script_prints_one_value_and_nothing_else() {
        use crate::restore::script_tests::{git_bash, run, slash};
        let Some(bash) = git_bash() else { return };
        let paths = crate::settings::tests::temp_paths("first-login-script");
        let app = paths.home.join("apps").join("demo");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join(".env"), format!("DB_PASSWORD=other-secret-value\nFIRST_PASSWORD_OLD=not-this-one\nFIRST_PASSWORD={FIRST_VALUE}\nKONAK_URL=http://x.local\n")).unwrap();
        let script = FIRST_LOGIN_SH.replace("/var/lib/konak/apps", &slash(&paths.home.join("apps")));
        let go = |args: &[&str]| run(&bash, &paths.home, &script, args, &[], b"");
        let (code, text) = go(&["demo", "FIRST_PASSWORD"]);
        let refused = [go(&["../demo", "FIRST_PASSWORD"]), go(&["demo", "FIRST_PASSWORD=x"]), go(&["demo", "first"]), go(&["demo", "MISSING"]), go(&["other", "FIRST_PASSWORD"])];
        std::fs::remove_file(app.join(".env")).unwrap();
        std::fs::create_dir(app.join(".env")).unwrap();
        let not_a_file = go(&["demo", "FIRST_PASSWORD"]);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!((code, text.as_str()), (0, format!("{FIRST_LOGIN_LINE}{FIRST_VALUE}\n").as_str()));
        for (code, text) in refused.iter().chain([&not_a_file]) {
            assert!(*code != 0 && text.is_empty(), "{code} {text}");
        }
    }

    /// `.env` as docker-compose reads it: each line's `${NAME}` and `$NAME` resolve against the lines
    /// above it only (unknown: ""), then `compose`'s `${NAME}` against the result. Enough of compose's
    /// rules for one `NAME: ${VAR}` line; no defaults or escapes.
    fn compose_value(dotenv: &str, compose: &str, name: &str) -> Option<String> {
        let resolve = |text: &str, vars: &BTreeMap<String, String>| {
            let re = regex::Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}|\$([A-Za-z_][A-Za-z0-9_]*)").unwrap();
            re.replace_all(text, |c: &regex::Captures| vars.get(c.get(1).or(c.get(2)).unwrap().as_str()).cloned().unwrap_or_default()).into_owned()
        };
        let mut vars = BTreeMap::new();
        for (k, v) in dotenv.lines().filter_map(|l| l.split_once('=')) {
            let v = resolve(v, &vars);
            vars.insert(k.to_string(), v);
        }
        let line = compose.lines().map(str::trim).find_map(|l| l.strip_prefix(&format!("{name}:")))?;
        Some(resolve(line.trim().trim_matches('"'), &vars))
    }

    /// The README's recipe end to end: app-install.sh renders a fixture whose compose.yml hands the
    /// `first_login` secret to the app's own variable, and that variable resolves to exactly the value
    /// `FIRST_LOGIN_SH` gives the panel. The old recipe (the secret through `env`) would resolve to ""
    /// because `env` is written before `secrets`; `validate` refuses it now.
    #[test]
    fn the_app_gets_the_password_the_panel_shows() {
        use crate::restore::script_tests::{git_bash, install_fakes, run, slash, temp};
        let Some(bash) = git_bash() else { return };
        let base = temp("first-login-render");
        let apps_dir = base.join("apps");
        std::fs::create_dir_all(apps_dir.join("memos")).unwrap();
        let mut m = catalog::get("memos").unwrap().with_port(17105);
        m.definition_mut().secrets.push("FIRST_PASSWORD".into());
        m.definition_mut().first_login = Some(catalog::FirstLogin { user: "admin".into(), password: "FIRST_PASSWORD".into() });
        m.definition_mut().compose = "services:\n  app:\n    environment:\n      APP_ADMIN_PASSWORD: ${FIRST_PASSWORD}\n".into();
        // The refused recipe, written by hand to show what it would give.
        let old = format!("{}APP_ADMIN_PASSWORD_VIA_ENV=${{FIRST_PASSWORD}}\n", env_lines(&m, "notes", false, WebPorts::STANDARD, None));
        let env = [("KONAK_APPS_DIR", slash(&apps_dir)), ("KONAK_CACHE_DIR", slash(&base.join("cache"))), install_fakes(&base)];
        let args = ["memos", "17105", "/", &b64(m.compose()), &b64(&old), "FIRST_PASSWORD", "-", "-", "render"];
        let (code, text) = run(&bash, &base, INSTALL_SH, &args, &env, &[]);
        let dir = apps_dir.join("memos");
        let (dotenv, compose) = (std::fs::read_to_string(dir.join(".env")).unwrap_or_default(), std::fs::read_to_string(dir.join("compose.yml")).unwrap_or_default());
        let script = FIRST_LOGIN_SH.replace("/var/lib/konak/apps", &slash(&apps_dir));
        let (shown_code, shown) = run(&bash, &base, &script, &["memos", "FIRST_PASSWORD"], &[], b"");
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(code, 0, "{text}");
        assert_eq!(shown_code, 0, "{shown}");
        let shown = shown.trim_end().strip_prefix(FIRST_LOGIN_LINE).expect("the panel's line").to_string();
        assert_eq!(shown.len(), 64, "{shown}");
        assert_eq!(compose_value(&dotenv, &compose, "APP_ADMIN_PASSWORD"), Some(shown));
        assert_eq!(compose_value(&dotenv, "APP_ADMIN_PASSWORD_VIA_ENV: ${APP_ADMIN_PASSWORD_VIA_ENV}", "APP_ADMIN_PASSWORD_VIA_ENV").as_deref(), Some(""));
    }

    /// The names `catalog::validate` lets an `env` value use are exactly the lines `env_lines` writes
    /// before the `env` lines, in that order.
    #[test]
    fn the_env_placeholders_are_the_lines_written_before_env() {
        let mut m = catalog::get("nextcloud").unwrap().with_port(17142);
        m.definition_mut().env = BTreeMap::from([("ZZ_FIRST_OF_ENV".to_string(), "x".to_string())]);
        let env = env_lines(&m, "cloud", false, WebPorts::STANDARD, None);
        let before: Vec<&str> = env.lines().take_while(|l| !l.starts_with("ZZ_FIRST_OF_ENV=")).filter_map(|l| l.split_once('=')).map(|(k, _)| k).collect();
        assert_eq!(before, ENV_PLACEHOLDERS);
    }

    #[test]
    fn env_carries_the_record_port() {
        let env = env_lines(&catalog::get("nextcloud").unwrap().with_port(17142), "git", false, WebPorts::STANDARD, None);
        assert!(env.lines().any(|l| l == "KONAK_PORT=17142"), "{env}");
    }
}
