//! `konak.exe --mcp`: a headless MCP server on stdio (official Rust SDK `rmcp`) for AI agents doing
//! troubleshooting and app management. Local stdio only; every string in every reply passes
//! through the redactor. Stdout carries protocol messages only: nothing else may print to it.
//!
//! The read-only tools work here directly. The write tools (install, remove, start, stop,
//! restart, rename, claim, update, backup_now) never act here: they forward the request over the pipe to the running
//! Konak window (`pipe`), where a person approves or denies each one, and the call waits for that.

use crate::catalog::AppDefinition;
use crate::diag::{self, Distro};
use crate::installer::{now, State, STEPS};
use crate::paths::Paths;
use crate::pipe::{self, Op, Outcome, Request};
use crate::redact::Redactor;
use crate::services::{active_ports, lan_ip, HOME_NAME};
use crate::shell::{self, tail};
use crate::{apps, backup, catalog, settings};
use rmcp::handler::server::{router::tool::ToolRouter, wrapper::Parameters};
use rmcp::model::{Implementation, ServerCapabilities, ServerConfig};
use rmcp::{tool, tool_handler, tool_router, ServerHandler, ServiceExt};
use serde::Deserialize;
use serde_json::{json, Value};

pub const DEFAULT_LOG_LINES: u32 = 200;

#[derive(Deserialize, schemars::JsonSchema)]
pub struct LogsArgs {
    /// Installed app: its catalog id (as listed by konak_status) or its `.local` name without the suffix.
    pub app: String,
    /// Lines from the end of the log. Default 200, at most 1000.
    pub lines: Option<u32>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct NameArgs {
    /// A `.local` name without the suffix, e.g. `movies`.
    pub name: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppArgs {
    /// Installed app: its catalog id (as listed by konak_status) or its `.local` name without the suffix.
    pub app: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InstallArgs {
    /// Catalog id of an app that is not installed yet, as listed by konak_status.
    pub app: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RemoveArgs {
    /// Installed app: its catalog id or its `.local` name without the suffix.
    pub app: String,
    /// Also delete the app's data (its database, settings and uploads inside Konak) for good.
    /// Default false: the data is kept and a later install reuses it. Windows media and photo folders
    /// are never deleted.
    pub delete_data: Option<bool>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RenameArgs {
    /// Installed app: its catalog id or its current `.local` name without the suffix.
    pub app: String,
    /// New `.local` name without the suffix: lowercase letters, digits and inner hyphens, at most 63.
    pub name: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateArgs {
    /// Installed app: its catalog id or its `.local` name without the suffix.
    pub app: String,
    /// The revision to end at: the `to` of a step pending_updates lists for this app (normally the last).
    pub to: u32,
    /// The revisions of the breaking steps up to `to` that the person agreed to, each one. Ask the
    /// person about every breaking step before listing it; an update with a breaking step not listed
    /// is refused.
    pub accept_breaking: Option<Vec<u32>>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BackupArgs {
    /// Installed apps to back up, by their id as konak_status lists it. Omitted: the backup settings'
    /// apps. An empty list means every installed app, as in the settings. An installed app listed here
    /// is backed up this time even when the settings leave it out.
    pub apps: Option<Vec<String>>,
    /// Libraries whose Windows folder is copied: `photos`, `media`. Omitted: the backup settings'
    /// choice; an empty list: none.
    pub libraries: Option<Vec<String>>,
    /// Installed apps whose own Windows folders of files are copied, with the app. Omitted: the backup
    /// settings' choice; an empty list: none.
    pub content: Option<Vec<String>>,
}

/// The pipe request for `backup_now`: only the arguments given, each replacing that field of the
/// settings' choice. Konak fills the others from the settings as a run from the settings reads them
/// (`backup::choice`), and checks only the given ones. With none given, the request carries no choice
/// of its own. Nothing is filtered here: an empty `apps` means every installed app.
fn backup_request(args: BackupArgs) -> Request {
    let own = args.apps.is_some() || args.libraries.is_some() || args.content.is_some();
    let include = own.then_some(pipe::RunChoice { apps: args.apps, libraries: args.libraries, content: args.content });
    Request { op: Op::Backup, app: String::new(), name: None, delete_data: None, to: None, accept_breaking: None, include }
}

/// What a backup would hold and whether one can run, for `backup_info`. No path: not the location,
/// not a folder, not a backup file. Never starts the distro.
fn backup_info(paths: &Paths) -> Result<Value, String> {
    backup_info_with(paths, &diag::is_network_drive)
}

/// `backup_info`, with `network` telling a mapped network drive (`diag::on_network`): a location on
/// the network is not asked for its free room (`free_bytes` null), so an offline server cannot hold
/// the tool up.
fn backup_info_with(paths: &Paths, network: &dyn Fn(&str) -> bool) -> Result<Value, String> {
    let b = settings::load(paths).backup;
    let chosen = backup::resolve(paths, &state(paths)?, &b.include, true);
    // A run of the Konak window holds the run marker; an install's marker is not a run.
    let running = std::env::current_exe().ok().and_then(|exe| backup::running_elsewhere(paths, &exe)).is_some_and(|(_, op)| op != "install");
    Ok(json!({
        "location_set": b.location.is_some(),
        "free_bytes": b.location.as_deref().filter(|l| !diag::on_network(l, network)).and_then(|l| backup::free_space(std::path::Path::new(l)).ok()),
        "password_set": b.password_set,
        "settings": {
            "apps": if b.include.apps.is_empty() { json!("all") } else { json!(b.include.apps) },
            "libraries": b.include.libraries,
            "content": b.include.content,
        },
        "estimate_bytes": backup::estimate_bytes(paths, &chosen),
        "schedule": {"kind": b.schedule.kind, "time": b.schedule.time, "weekday": b.schedule.weekday},
        "running": running,
        "last": backup::recent_runs(paths, 5, running),
    }))
}

/// Konak's reply to a `backup_now` request as a tool result. A run that ended (`done`, which a run
/// with items left out is too) answers from its own history entry, which Konak found by the file
/// the run wrote and sent with the reply; anything else as the other write tools.
fn backup_result(reply: pipe::Reply) -> Result<Value, String> {
    let what = json!({"op": Op::Backup.as_str()});
    match reply.outcome {
        Outcome::Done => match reply.backup {
            Some(r) => Ok(json!({"result": r.result, "size_bytes": r.size_bytes, "left_out": r.left_out})),
            None => reply_result(what, reply),
        },
        Outcome::Running => Ok(json!({"outcome": "running", "request": what, "note": "approved and still running after 15 minutes; backup_info lists its result under last once it ends"})),
        _ => reply_result(what, reply),
    }
}

fn update_request(args: UpdateArgs) -> Request {
    Request { op: Op::Update, app: args.app, name: None, delete_data: None, to: Some(args.to), accept_breaking: Some(args.accept_breaking.unwrap_or_default()), include: None }
}

/// Every installed app's update state (`updates::pending_apps`).
/// Never measures an app's state (that runs a command in the distro, which would start it).
fn pending_updates(paths: &Paths) -> Value {
    json!({
        "apps": crate::updates::pending_apps(paths, &|_| false, &|| false, &|_| None),
        "note": "pending.kind steps: update_app with to = a step's to (normally the last) and accept_breaking = every breaking step up to it, after asking the person about each. unknown_version: Konak does not know the installed revision; its one step is breaking. no_path, not_in_catalog, record_newer: no update is possible here. estimate.downtime_s is an upper bound; estimate.disk_bytes is the least free room the update needs on the disk that holds Konak's Linux system (null when there is no update); the update also needs room for the app's current data, which it measures when it runs. offline: the app's route is closed after an update or Undo that did not finish (offline_cause update or undo: the app's snapshot is kept; no_snapshot: none was taken; Konak tries again at its next start. stuck: Konak cannot finish or roll it back and does not try again; the way out is a removal with the data deleted and a restore).",
    })
}

/// Forwards a write request to the running Konak and turns its reply into a tool result.
fn forward(paths: &Paths, req: Request) -> Result<Value, String> {
    let reply = pipe::call(paths, &req)?;
    let mut what = json!({"op": req.op.as_str(), "app": req.app});
    if let Some(to) = req.to {
        what["to"] = json!(to);
    }
    reply_result(what, reply)
}

/// Konak's reply to the write request `what` as a tool result; an error carries no Windows folder.
fn reply_result(what: Value, reply: pipe::Reply) -> Result<Value, String> {
    match reply.outcome {
        Outcome::Done => Ok(json!({"outcome": "done", "request": what})),
        Outcome::Running => Ok(json!({"outcome": "running", "request": what, "note": "approved and still running after 15 minutes; konak_status shows the result"})),
        // Konak says why: not approved, or declined moments ago (the cooldown).
        Outcome::Denied => Err(format!("denied: {}", reply.error.as_deref().map_or("the person did not approve this in the Konak window; nothing was changed".into(), without_windows_paths))),
        o => Err(format!("{}: {}", o.as_str(), without_windows_paths(&reply.error.unwrap_or_default()))),
    }
}

/// An operation's error as an MCP client gets it: no Windows folder (its path holds the user name,
/// and MCP output may reach a cloud model). An error about one folder (`storage_folder_missing`,
/// `storage_folder_invalid`, `install_folder_invalid`, `install_folder_conflict`, then `: <folder>`)
/// keeps only its code, wherever it is in the message and whatever the folder looks like; any other
/// drive path (`X:\...`), UNC path (`\\server\share...`), `\\?\` path or WSL drive path (`/mnt/x/...`) is cut from its start to the
/// end of its line (a path may hold spaces, so nothing after it is kept).
fn without_windows_paths(error: &str) -> String {
    static CODE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static PATH: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let code = CODE.get_or_init(|| regex::Regex::new(r"\b(storage_folder_missing|storage_folder_invalid|install_folder_invalid|install_folder_moved|install_folder_conflict|install_folder_not_writable|install_folder_no_case|install_folder_sensitive): [^\r\n]*").unwrap());
    let s = code.replace_all(error, "$1");
    // A `\\?\C:\` path is a UNC-shaped one (server `?`), so the second form covers it.
    // A drive as WSL names it (`/mnt/c/...`) is a Windows folder too; `/mnt/konak/...` is not.
    let path = PATH.get_or_init(|| regex::Regex::new(r#"(?i)\b[a-z]:[\\/][^\r\n"]*|\\\\[^\\\r\n"]+\\[^\r\n"]*|/mnt/[a-z](?:/[^\r\n"]*|\b)"#).unwrap());
    path.replace_all(&s, "[folder]").into_owned()
}

pub fn log_lines(lines: Option<u32>) -> u32 {
    lines.unwrap_or(DEFAULT_LOG_LINES).clamp(1, apps::MAX_LOG_LINES)
}

/// The installed app's id for an id or a name. An id is matched first: an app may be named after
/// another app's id. A host name (`<name>.local`) is matched by name first: that is the app it reaches.
pub fn resolve_app(state: &State, app: &str) -> Result<String, String> {
    let app = app.trim();
    let by_id = |id: &str| state.apps.iter().find(|a| a.id == id);
    let by_name = |name: &str| state.apps.iter().find(|a| a.name == name);
    let (app, found) = match app.strip_suffix(".local") {
        Some(host) => (host, by_name(host).or_else(|| by_id(host))),
        None => (app, by_id(app).or_else(|| by_name(app))),
    };
    match found {
        Some(a) => Ok(a.id.clone()),
        None if catalog::get(app).is_some() => Err(format!("not_installed: {app}")),
        None => Err(format!("unknown_app: {app}")),
    }
}

/// Every tool's reply or error as the MCP client gets it: secrets masked (`redact_value`) and no
/// Windows folder in any string (`without_windows_paths`; a container's log can print its mount
/// source, and a check's evidence can name a program's path).
fn tool_reply(r: &Redactor, result: Result<Value, String>) -> Result<String, String> {
    fn paths_cut(v: Value) -> Value {
        match v {
            Value::String(s) => Value::String(without_windows_paths(&s)),
            Value::Array(a) => Value::Array(a.into_iter().map(paths_cut).collect()),
            Value::Object(o) => Value::Object(o.into_iter().map(|(k, v)| (k, paths_cut(v))).collect()),
            other => other,
        }
    }
    match result {
        Ok(v) => Ok(paths_cut(redact_value(r, v)).to_string()),
        Err(e) => Err(without_windows_paths(&r.apply(&e))),
    }
}

/// What a tool replies when the secret values could not be read in time: its own reply is not sent.
const DISTRO_HUNG: &str = "distro_hung: Konak's Linux environment runs but did not answer in time, so this reply (which could hold a secret) is not shown. Wait a minute and call the tool again; the diagnose tool tells more.";

/// `tool_reply` with the secret values of a running distro, read within `limit`. When they cannot
/// be read, the reply fails closed (`DISTRO_HUNG`): nothing the distro said is sent unredacted.
fn redacted_reply(paths: &Paths, d: &Distro, result: Result<Value, String>, limit: std::time::Duration) -> Result<String, String> {
    if !d.may_be_running() {
        return tool_reply(&Redactor::new(vec![]), result);
    }
    match Redactor::load_within(paths, limit) {
        Ok(r) => tool_reply(&r, result),
        Err(_) => Err(DISTRO_HUNG.to_string()),
    }
}

/// Runs a write `op` and replies with `write_reply`. The distro's `state` is read before and
/// after the operation, and it counts as running when either says so: a stopped one can be
/// started by the operation (start, install, backup), a running one can stop during it, and the
/// result can hold the distro's text either way.
fn reply_after_write(paths: &Paths, op: impl FnOnce() -> Result<Value, String>, state: impl Fn(&Paths) -> Distro, limit: std::time::Duration) -> Result<String, String> {
    let before = state(paths);
    let result = op();
    let d = if before.may_be_running() { before } else { state(paths) };
    write_reply(paths, &d, result, limit)
}

/// `redacted_reply` for a write request, whose operation may have run: when the secret values cannot
/// be read, the agent still gets its outcome, without any text from the distro.
fn write_reply(paths: &Paths, d: &Distro, result: Result<Value, String>, limit: std::time::Duration) -> Result<String, String> {
    if !d.may_be_running() {
        return tool_reply(&Redactor::new(vec![]), result);
    }
    match (Redactor::load_within(paths, limit), result) {
        (Ok(r), result) => tool_reply(&r, result),
        // `reply_result`'s value names only the outcome and the request.
        (Err(_), Ok(v)) => tool_reply(&Redactor::new(vec![]), Ok(v)),
        // `<outcome>: <error>` (`reply_result`): the outcome and the error's code stay, its details go.
        (Err(_), Err(e)) => match e.split_once(": ").filter(|(o, _)| Outcome::ALL.iter().any(|x| !matches!(x, Outcome::Done | Outcome::Running) && x.as_str() == *o)) {
            Some((outcome, error)) => {
                let (code, _) = crate::redact::code_and_detail(error, "operation_failed");
                Err(format!("{outcome}: {code} (details withheld: Konak's Linux environment did not answer in time, so they could not be checked for secrets)"))
            }
            // Not Konak's reply but the pipe's own error (Konak not running, a refused server):
            // Konak's text, never the distro's.
            None => Err(without_windows_paths(&e)),
        },
    }
}

/// Masks every string in `v`, keys included.
pub fn redact_value(r: &Redactor, v: Value) -> Value {
    match v {
        Value::String(s) => Value::String(r.apply(&s)),
        Value::Array(a) => Value::Array(a.into_iter().map(|v| redact_value(r, v)).collect()),
        Value::Object(o) => Value::Object(o.into_iter().map(|(k, v)| (r.apply(&k), redact_value(r, v))).collect()),
        other => other,
    }
}

fn heartbeat_json(paths: &Paths) -> Value {
    let now = now();
    match diag::heartbeat(paths) {
        Some(h) => json!({"age_s": h.age(now), "stale": h.stale(now), "lan_ip": h.lan_ip, "names": h.names, "pids": h.pids, "https_available": h.https_available, "web_ports": h.web_ports}),
        None => Value::Null,
    }
}

/// The app list for MCP clients, without the Windows folders: their paths hold the user name, and
/// MCP output may reach a cloud model. The panel gets them (`list_apps`).
fn apps_json(list: Vec<apps::AppInfo>) -> Value {
    let mut v = serde_json::to_value(list).unwrap_or_default();
    if let Some(items) = v.as_array_mut() {
        for item in items {
            if let Some(o) = item.as_object_mut() {
                o.remove("folders");
                // konak-boot's reason names the folder: only its code.
                if let Some(Value::String(why)) = o.get_mut("blocked") {
                    *why = without_windows_paths(why);
                }
            }
        }
    }
    v
}

/// `State::try_load` for the read-only tools: a damaged state.json is reported, not read as a fresh
/// "setup not done" with no apps.
fn state(paths: &Paths) -> Result<State, String> {
    State::try_load(paths).map_err(|_| "state_unreadable: Konak's settings file (state.json in the Konak folder) is damaged; the Konak window and its log tell more".to_string())
}

fn status(paths: &Paths, d: &Distro) -> Result<Value, String> {
    let s = state(paths)?;
    let steps: Vec<Value> = STEPS
        .iter()
        .map(|&id| {
            let state = if s.completed.iter().any(|c| c == id) { "done" } else if s.skipped.iter().any(|c| c == id) { "skipped" } else { "pending" };
            json!({"id": id, "state": state})
        })
        .collect();
    let ports = active_ports(paths);
    let apps = if d.running {
        apps_json(apps::list(paths))
    } else {
        let beat = diag::heartbeat(paths);
        s.apps
            .iter()
            // An app without a known port (no readable record) is listed without an address, as in
            // `apps::list`; a legacy record's app is not.
            .filter(|a| apps::serve(paths, &a.id).is_some() || !matches!(crate::records::load(paths, &a.id), Ok(crate::records::Loaded::Legacy { .. })))
            .map(|a| {
                let m = apps::serve(paths, &a.id);
                let lan_url = m.as_ref().and_then(|m| apps::live_lan_url(a, m, beat.as_ref()));
                json!({"id": a.id, "name": a.name, "url": m.map(|m| ports.url(m.https, &a.name)), "lan_url": lan_url, "claimed": a.claimed, "status": "distro_not_running"})
            })
            .collect()
    };
    let catalog: Vec<Value> = crate::catalog::all().iter().map(|m| json!({"id": m.id(), "installed": s.apps.iter().any(|a| a.id == m.id())})).collect();
    Ok(json!({"setup": {"done": s.done, "steps": steps}, "distro": d, "apps": apps, "catalog": catalog, "heartbeat": heartbeat_json(paths)}))
}

fn logs(paths: &Paths, d: &Distro, args: LogsArgs) -> Result<Value, String> {
    let id = resolve_app(&state(paths)?, &args.app)?;
    if !d.running {
        return Err(diag::not_running(d));
    }
    let n = log_lines(args.lines);
    Ok(json!({"app": id, "lines": n, "log": apps::logs(paths, &id, n)?}))
}

fn network(paths: &Paths) -> Result<Value, String> {
    Ok(network_json(diag::network(paths)?))
}

/// The network check for MCP clients: programs named by their file name (`caddy.exe`,
/// `httpd.exe (pid 4120)`), never by their path, which holds the user name.
fn network_json(n: diag::Network) -> Value {
    let file = |p: &str| p.rsplit(['\\', '/']).next().unwrap_or(p).to_string();
    let listeners = |l: &[diag::Listener]| l.iter().map(|l| json!({"address": l.address, "pid": l.pid, "image": l.image.as_deref().map(file)})).collect::<Vec<_>>();
    let firewall: Vec<Value> = n.facts.firewall.iter().map(|p| json!({"program": file(&p.program), "private_allow": p.private_allow(), "rules": p.rules})).collect();
    json!({
        "lan_ip": n.lan_ip,
        "adapter": n.facts.adapter,
        "adapter_virtual": n.facts.adapter.as_ref().map(diag::Adapter::is_virtual),
        "firewall": firewall,
        "port80": {"listeners": listeners(&n.facts.port80), "konak_caddy_owns": n.konak_owns_port80},
        // Konak moves to the fallback ports while another program holds port 80, and back by itself.
        "web_ports": {
            "http": n.web_ports.http,
            "https": n.web_ports.https,
            "fallback": n.web_ports.is_fallback(),
            "home_url": n.web_ports.url(false, HOME_NAME),
            "port80_owner": n.port80_owner.as_deref().map(file),
            "fallback_http_listeners": listeners(&n.facts.fallback_http),
        },
    })
}

fn mdns(paths: &Paths, name: &str) -> Result<Value, String> {
    let name = name.trim().trim_end_matches(".local");
    if !catalog::valid_label(name) {
        return Err(format!("invalid_name: {name:?} (lowercase letters, digits and inner hyphens, at most 63)"));
    }
    let state = state(paths)?;
    let konak_use = if name == HOME_NAME { Some(HOME_NAME.to_string()) } else { state.apps.iter().find(|a| a.name == name).map(|a| a.id.clone()) };
    let announced = diag::heartbeat(paths).is_some_and(|h| !h.stale(now()) && h.names.iter().any(|n| n == name));
    let ip = lan_ip().ok_or("no_lan_ip")?;
    let exe = paths.mdns();
    if !exe.exists() {
        return Err(format!("mDNS responder not found at {}", exe.display()));
    }
    let out = shell::run(&exe.to_string_lossy(), &[&ip, "1", name, "--check-only"]);
    let lan = match out.code {
        Some(0) => "free",
        Some(1) if announced => "answered_by_konak",
        Some(1) => "taken",
        _ => "check_failed",
    };
    Ok(json!({"name": name, "valid": true, "konak_use": konak_use, "announced_by_konak": announced, "lan": lan, "evidence": tail(&out.text, 2)}))
}

/// The drive letter of `p` (`C:`), the only part of a Windows path MCP output names: the rest
/// holds the user name.
fn drive_of(p: &std::path::Path) -> Option<String> {
    let root = p.ancestors().last()?.to_string_lossy().into_owned();
    let b = root.as_bytes();
    (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':').then(|| root[..2].to_ascii_uppercase())
}

fn resources(paths: &Paths, d: &Distro) -> Value {
    let mb = |v: Option<(u64, u64)>| v.map(|(free, total)| json!({"free_mb": free, "total_mb": total}));
    let vhdx = paths.distro_dir().join("ext4.vhdx");
    let vhdx_mb = std::fs::metadata(&vhdx).ok().map(|m| m.len() / 1_048_576);
    let (mem, disk) = diag::distro_usage(paths, d);
    json!({
        "home": {"drive_letter": drive_of(&paths.home), "drive": mb(diag::disk_space(&paths.home))},
        "vhdx": {"drive_letter": drive_of(&vhdx), "size_mb": vhdx_mb},
        "host_ram": diag::host_ram().map(|(avail, total)| json!({"available_mb": avail, "total_mb": total})),
        "distro": {"name": d.name, "running": d.running, "memory": mem, "root_disk": disk, "note": (!d.running).then(|| diag::not_running(d))},
    })
}

/// What an agent gets when a tool's own thread panicked: the panic's message could quote the
/// distro's output or a Windows folder, so it goes to Konak's log instead.
const INTERNAL_ERROR: &str = "internal_error: the tool failed inside Konak; Konak's log has the details";

/// Runs a tool's blocking work off the async runtime. A panic there replies `INTERNAL_ERROR`; its
/// message is logged with the secret patterns masked.
async fn off_thread(paths: Paths, f: impl FnOnce(&Paths) -> Result<String, String> + Send + 'static) -> Result<String, String> {
    let p = paths.clone();
    match tokio::task::spawn_blocking(move || f(&p)).await {
        Ok(reply) => reply,
        Err(e) => {
            crate::log(&paths, &format!("mcp: a tool panicked: {}", Redactor::new(vec![]).apply(&e.to_string())));
            Err(INTERNAL_ERROR.to_string())
        }
    }
}

#[derive(Clone)]
pub struct Server {
    paths: Paths,
    tool_router: ToolRouter<Self>,
}

#[tool_router]
impl Server {
    pub fn new(paths: Paths) -> Self {
        Server { paths, tool_router: Self::tool_router() }
    }

    /// Runs blocking work off the async runtime and redacts the reply (`tool_reply`). The distro
    /// state is read first so no tool starts a stopped distro (secret values are only read from a
    /// running one).
    async fn run(&self, f: impl FnOnce(&Paths, &Distro) -> Result<Value, String> + Send + 'static) -> Result<String, String> {
        off_thread(self.paths.clone(), move |paths| {
            let d = diag::distro(paths);
            let result = f(paths, &d);
            redacted_reply(paths, &d, result, shell::STATUS_LIMIT)
        })
        .await
    }

    #[tool(description = "Konak overview: setup steps and whether setup is done, the distro state, installed apps with live status, URL, the IP address URL while the app is served by the PC's LAN IP (lan_url, for devices that cannot open .local names), containers and whether they are claimed (unclaimed apps are reachable only from this PC until their admin account exists, and have no .local name yet), and the supervisor heartbeat age (stale after 60 s). The apps' status is read live, but a Konak that ended less than 60 s ago still looks alive in the heartbeat: check heartbeat.age_s and stale.")]
    async fn konak_status(&self) -> Result<String, String> {
        self.run(status).await
    }

    #[tool(description = "Last log lines of an installed app's containers (default 200, at most 1000), with secrets redacted.")]
    async fn app_logs(&self, Parameters(args): Parameters<LogsArgs>) -> Result<String, String> {
        self.run(move |p, d| logs(p, d, args)).await
    }

    #[tool(description = "LAN networking: the LAN IP, its adapter and network category (Private/Public), whether Konak's firewall rules exist for caddy.exe and mdns-responder.exe, who owns port 80 on the LAN IP, and the web ports Konak serves on (80/443, or a fallback pair such as 18080/18443 while another program holds port 80). The firewall part lists only Konak's own rules (its rule group); another program's rule or a policy for the same programs is not seen. web_ports.fallback_http_listeners lists who listens on the fallback HTTP port and is empty while Konak serves on 80/443.")]
    async fn network_check(&self) -> Result<String, String> {
        self.run(|p, _| network(p)).await
    }

    #[tool(description = "Checks a .local name: valid syntax, used by Konak itself, and whether another device on the LAN already answers to it (mDNS query, about 4 s).")]
    async fn mdns_check(&self, Parameters(args): Parameters<NameArgs>) -> Result<String, String> {
        self.run(move |p, _| mdns(p, &args.name)).await
    }

    #[tool(description = "Disk and memory: free space on the Konak data drive, the distro disk (VHDX) size, host RAM, and memory and root disk usage inside the distro when it is running.")]
    async fn resources(&self) -> Result<String, String> {
        self.run(|p, d| Ok(resources(p, d))).await
    }

    #[tool(description = "Runs the known failure checks and reports ok/warn/fail with evidence and a one-line suggested fix each: shared-namespace FORWARD policy, stale netavark rules, distro keepalive, port 80 owner, LAN adapter choice, WSL networking mode (nat or mirrored) and its reserved port range, and the app store (mounted, btrfs, writable). Never fixes anything.")]
    async fn diagnose(&self) -> Result<String, String> {
        off_thread(self.paths.clone(), |paths| {
            // Redacted with the secret values by `redacted_checks`, which tells a hung distro
            // instead of failing (`run` would fail closed).
            let checks = diag::redacted_checks(paths, diag::gather(paths), shell::STATUS_LIMIT);
            tool_reply(&Redactor::new(vec![]), Ok(json!({"checks": checks})))
        })
        .await
    }

    #[tool(description = "Pending app updates: for each installed app, its update state (up to date, the steps to the newest revision with their breaking and security flags, or why there is no update), its last update (Undo is in the Konak window only, within 7 days), a revision the person skipped, and an estimate (downtime upper bound in seconds, free room kept for downloading the new images, in bytes). Read-only; never starts the distro.")]
    async fn pending_updates(&self) -> Result<String, String> {
        self.run(|p, _| Ok(pending_updates(p))).await
    }

    /// Sends a write request to the Konak window and waits for the person's answer and the result.
    async fn write(&self, op: Op, app: String, name: Option<String>, delete_data: Option<bool>) -> Result<String, String> {
        self.send(Request { op, app, name, delete_data, to: None, accept_breaking: None, include: None }).await
    }

    async fn send(&self, req: Request) -> Result<String, String> {
        off_thread(self.paths.clone(), move |paths| reply_after_write(paths, || forward(paths, req), diag::distro, shell::STATUS_LIMIT)).await
    }

    #[tool(description = "Installs an app from Konak's catalog (ids: the `catalog` list of konak_status). A person must approve this in the Konak window; the call waits for that answer (up to 5 minutes) and then for the install (up to 15 minutes). New apps stay reachable only from this PC until their admin account exists (see claim_app). Fails if Konak is not running.")]
    async fn install_app(&self, Parameters(args): Parameters<InstallArgs>) -> Result<String, String> {
        self.write(Op::Install, args.app, None, None).await
    }

    #[tool(description = "Removes an installed app's containers. With delete_data true its data inside Konak is deleted for good; by default it is kept. A person must approve this in the Konak window; the call waits for that answer (up to 5 minutes) and then for the removal. Fails if Konak is not running.")]
    async fn remove_app(&self, Parameters(args): Parameters<RemoveArgs>) -> Result<String, String> {
        self.write(Op::Remove, args.app, None, args.delete_data).await
    }

    #[tool(description = "Starts an installed app that was stopped. A person must approve this in the Konak window; the call waits for that answer (up to 5 minutes) and then for the start. Fails if Konak is not running.")]
    async fn start_app(&self, Parameters(args): Parameters<AppArgs>) -> Result<String, String> {
        self.write(Op::Start, args.app, None, None).await
    }

    #[tool(description = "Stops an installed app; its data is kept and it stays stopped until started again. A person must approve this in the Konak window; the call waits for that answer (up to 5 minutes) and then for the stop. Fails if Konak is not running.")]
    async fn stop_app(&self, Parameters(args): Parameters<AppArgs>) -> Result<String, String> {
        self.write(Op::Stop, args.app, None, None).await
    }

    #[tool(description = "Restarts a running app's containers; a stopped app is refused with not_running (start_app starts it). A person must approve this in the Konak window; the call waits for that answer (up to 5 minutes) and then for the restart. Fails if Konak is not running.")]
    async fn restart_app(&self, Parameters(args): Parameters<AppArgs>) -> Result<String, String> {
        self.write(Op::Restart, args.app, None, None).await
    }

    #[tool(description = "Changes an installed app's .local name (checked for conflicts on the LAN first). A person must approve this in the Konak window; the call waits for that answer (up to 5 minutes) and then for the change. Fails if Konak is not running.")]
    async fn rename_app(&self, Parameters(args): Parameters<RenameArgs>) -> Result<String, String> {
        self.write(Op::Rename, args.app, Some(args.name), None).await
    }

    #[tool(description = "Marks an installed app as claimed: its admin account exists, so Konak publishes its .local name and makes it reachable from the LAN. Only do this after the admin account was created. A person must approve this in the Konak window; the call waits for that answer (up to 5 minutes) and then for the change. Fails if Konak is not running.")]
    async fn claim_app(&self, Parameters(args): Parameters<AppArgs>) -> Result<String, String> {
        self.write(Op::Claim, args.app, None, None).await
    }

    #[tool(description = "What a backup would hold and whether one can run: whether a backup location is set and its free space (never its path), whether a backup password is set (never the password), the backup settings' choice (apps: \"all\" or the listed ids; libraries: photos, media; content: the apps whose own files are copied), estimate_bytes (what the chosen user files add now; the apps' own data comes on top), the schedule, whether a backup, restore or update runs now, and the last 5 backups (result finished, finished_with_items_left_out, failed or cancelled; left_out: a reason code per item left out). Read-only; never starts the distro.")]
    async fn backup_info(&self) -> Result<String, String> {
        self.run(|p, _| backup_info(p)).await
    }

    #[tool(description = "Takes a backup now into the backup location, with the backup settings' choice or with changes for this backup only; the saved settings never change. Each omitted argument takes the settings' value. Ask the person what to back up first (backup_info shows the settings' choice). A backup location and password must be set in the Konak window; the password is never given to agents. A person must approve this in the Konak window, which lists what the backup holds; the call waits for that answer (up to 5 minutes) and then for the backup (up to 15 minutes; a longer one keeps running and backup_info shows its result). The reply: result (finished, or finished_with_items_left_out: the file was written without some items), size_bytes, and left_out (a reason code per item left out). Fails if Konak is not running, or a backup, restore or update runs.")]
    async fn backup_now(&self, Parameters(args): Parameters<BackupArgs>) -> Result<String, String> {
        off_thread(self.paths.clone(), move |paths| {
            let req = backup_request(args);
            reply_after_write(paths, || pipe::call(paths, &req).and_then(backup_result), diag::distro, shell::STATUS_LIMIT)
        })
        .await
    }

    #[tool(description = "Updates an installed app to a newer revision, along the steps pending_updates lists. Konak saves the app's state first and puts it back if any step fails. Every breaking step up to `to` must be in accept_breaking, after you asked the person about it. A person must approve this in the Konak window, which lists every step, the downtime and the disk space; the call waits for that answer (up to 5 minutes) and then for the update (up to 15 minutes). Fails if Konak is not running, the app is stopped, or a backup, restore or update runs.")]
    async fn update_app(&self, Parameters(args): Parameters<UpdateArgs>) -> Result<String, String> {
        self.send(update_request(args)).await
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("konak", env!("CARGO_PKG_VERSION")))
            .with_instructions("Tools for a Konak home server on this Windows PC. The read-only tools (konak_status, app_logs, network_check, mdns_check, resources, diagnose, pending_updates, backup_info) never start the Konak distro; when it is stopped they say so. The read-only pending_updates lists available app updates; backup_info shows what a backup would hold. The write tools (install_app, remove_app, start_app, stop_app, restart_app, rename_app, claim_app, update_app, backup_now) need the Konak app running: a person approves or denies each request in the Konak window, and the call waits for that answer (up to 5 minutes) and for the operation (up to 15 minutes). A denied request changes nothing; do not retry it without asking the person.")
    }
}

/// Serves MCP on stdin/stdout until the client closes stdin. Errors go to Konak's log file.
pub fn serve(paths: Paths) {
    let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => return crate::log(&paths, &format!("mcp: no async runtime: {e}")),
    };
    let server = Server::new(paths.clone());
    rt.block_on(async {
        match server.serve(rmcp::transport::stdio()).await {
            Ok(running) => {
                let _ = running.waiting().await;
            }
            Err(e) => crate::log(&paths, &format!("mcp: {e}")),
        }
    });
    // A pending stdin read cannot be cancelled; do not wait for it.
    rt.shutdown_background();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::installer::InstalledApp;

    /// The write tools' error replies (failed, busy, invalid, denied with Konak's reason) carry no
    /// Windows folder, whatever later layer also cuts them.
    #[test]
    fn write_tool_errors_carry_no_windows_folders() {
        let what = json!({"op": "install", "app": "nextcloud"});
        for outcome in [Outcome::Failed, Outcome::Busy, Outcome::Invalid, Outcome::Denied] {
            let reply = pipe::Reply::new(outcome, Some(r"install_folder_conflict: C:\Users\Jane Doe\Files; see D:\Konak\log".into()));
            let e = reply_result(what.clone(), reply).unwrap_err();
            assert!(!e.contains("Jane") && !e.contains(r"D:\"), "{e}");
            assert!(e.contains("install_folder_conflict"), "{e}");
        }
        assert_eq!(reply_result(what.clone(), pipe::Reply::new(Outcome::Done, None)).unwrap()["outcome"], "done");
    }

    /// An operation's error never carries a Windows folder to the MCP client.
    #[test]
    fn operation_errors_carry_no_windows_folders() {
        assert_eq!(without_windows_paths(r"storage_folder_missing: C:\Users\Jane Doe\Konak\Data\nextcloud"), "storage_folder_missing");
        // A folder Konak cannot mount or that overlaps another: the code alone, also for a UNC path
        // (which the drive-letter rule does not see).
        for code in ["storage_folder_invalid", "install_folder_invalid", "install_folder_conflict", "install_folder_not_writable", "install_folder_no_case", "install_folder_sensitive"] {
            assert_eq!(without_windows_paths(&format!(r"{code}: \\nas\Jane Doe\Konak\Data\nextcloud")), code);
            assert_eq!(without_windows_paths(&format!(r"{code}: C:\Users\Jane Doe\x'y")), code);
            // Also in the middle of a message, and the next line stays.
            assert_eq!(without_windows_paths(&format!("install of nextcloud failed: {code}: \\\\nas\\Jane Doe\\x\nnext")), format!("install of nextcloud failed: {code}\nnext"));
        }
        // UNC and `\\?\` paths are cut like drive paths; URLs are left alone.
        assert_eq!(without_windows_paths(r"cannot open \\nas\Jane Doe\Konak\x"), "cannot open [folder]");
        assert_eq!(without_windows_paths(r"cannot open \\?\C:\Users\Jane Doe\x"), "cannot open [folder]");
        assert_eq!(without_windows_paths(r"cannot open \\?\UNC\nas\Jane Doe\x"), "cannot open [folder]");
        assert_eq!(without_windows_paths("did not answer on http://localhost:17104/status.php"), "did not answer on http://localhost:17104/status.php");
        let other = without_windows_paths("install of jellyfin failed: cannot open D:\\Media Files\\x\nnext line stays");
        assert_eq!(other, "install of jellyfin failed: cannot open [folder]\nnext line stays");
        assert_eq!(without_windows_paths("start of jellyfin failed: exit 1 at 10:30"), "start of jellyfin failed: exit 1 at 10:30");
        // The same folders as WSL names them (`/mnt/<drive>/...`); Konak's own mount points stay.
        assert_eq!(without_windows_paths("cannot read /mnt/c/Users/Jane Doe/Konak/x\nnext"), "cannot read [folder]\nnext");
        assert_eq!(without_windows_paths("mount of /mnt/d failed"), "mount of [folder] failed");
        assert_eq!(without_windows_paths("unit for /mnt/konak/nextcloud/nc_files"), "unit for /mnt/konak/nextcloud/nc_files");
        for e in [r"x C:\a", r"x d:/b c", r"storage_folder_missing: E:\"] {
            assert!(!without_windows_paths(e).contains(":\\") && !without_windows_paths(e).contains(":/"), "{e}");
        }
    }

    /// The resources tool names the drives of the Konak home and the distro disk, never their paths.
    #[test]
    fn resources_carry_no_windows_folders() {
        let paths = crate::settings::tests::temp_paths("mcp-resources");
        let d = Distro { name: "konak-nonexistent".into(), exists: false, running: false, state: None, version: None };
        let text = resources(&paths, &d).to_string();
        let home = paths.home.to_string_lossy().replace('\\', "\\\\");
        assert!(!text.contains(&home) && !text.contains(":\\\\") && !text.contains(":/"), "{text}");
        assert_eq!(resources(&paths, &d)["home"]["drive_letter"], json!(drive_of(&paths.home)));
        assert_eq!(drive_of(std::path::Path::new(r"d:\Users\Jane Doe\AppData")), Some("D:".to_string()));
        assert_eq!(drive_of(std::path::Path::new("relative")), None);
    }

    /// Windows folder paths hold the user name and may reach a cloud model: never in MCP output.
    #[test]
    fn app_list_carries_no_windows_folders() {
        let app = apps::AppInfo {
            id: "nextcloud".into(),
            name: "cloud".into(),
            url: Some("http://cloud.local".into()),
            local_url: Some("http://127.0.0.1:17103".into()),
            https: false,
            lan_access: true,
            lan_url: Some("http://192.168.1.5:17203".into()),
            port: Some(17103),
            installed_unix: 0,
            claimed: true,
            stopped: false,
            status: "running",
            containers: vec![],
            folders: vec![apps::AppFolder { var: "NC_FILES".into(), role: "content", library: None, access: None, path: r"C:\Users\someone\Konak\Data\cloud".into() }],
            blocked: Some(r"storage_folder_missing: C:\Users\someone\Konak\Data\cloud".into()),
            rewind_pending: false,
            first_login_user: None,
        };
        let v = apps_json(vec![app]);
        assert_eq!(v[0]["id"], "nextcloud");
        assert!(v[0].get("folders").is_none(), "{v}");
        assert_eq!(v[0]["blocked"], "storage_folder_missing");
        // The IP address is not a secret and holds no folder: it stays.
        assert_eq!(v[0]["lan_url"], "http://192.168.1.5:17203");
        assert!(!v.to_string().contains("someone"), "{v}");
    }

    /// The read-only tools' replies and errors carry no Windows folder either: every string goes
    /// through the write tools' rule, and the network check names programs by their file name.
    #[test]
    fn read_only_tools_carry_no_windows_folders() {
        let r = Redactor::new(vec![]);
        let log = json!({"app": "jellyfin", "log": "jellyfin  | mounted C:\\134Users\\134Jane Doe\\134Media on /media\njellyfin  | ready"});
        let ok = tool_reply(&r, Ok(log)).unwrap();
        let err = tool_reply(&r, Err(r"mDNS responder not found at C:\Users\Jane Doe\AppData\Local\Konak\mdns-responder.exe".into())).unwrap_err();
        assert!(!ok.contains("Jane") && ok.contains("ready"), "{ok}");
        assert_eq!(err, "mDNS responder not found at [folder]");
        let facts: diag::NetFacts = serde_json::from_value(json!({
            "firewall": [{"program": r"C:\Users\Jane Doe\AppData\Local\Konak\caddy.exe", "rules": []}],
            "port80": [{"address": "0.0.0.0", "pid": 4120, "image": r"C:\Users\Jane Doe\Apache\bin\httpd.exe"}],
        }))
        .unwrap();
        let n = diag::Network { lan_ip: Some("192.168.1.5".into()), facts, konak_owns_port80: false, web_ports: crate::services::WebPorts::default(), port80_owner: Some(r"C:\Users\Jane Doe\Apache\bin\httpd.exe (pid 4120)".into()) };
        let v = network_json(n);
        assert!(!v.to_string().contains("Jane"), "{v}");
        assert_eq!(v["firewall"][0]["program"], "caddy.exe");
        assert_eq!(v["port80"]["listeners"][0]["image"], "httpd.exe");
        assert_eq!(v["web_ports"]["port80_owner"], "httpd.exe (pid 4120)");
    }

    #[test]
    fn argument_validation() {
        assert_eq!(log_lines(None), 200);
        assert_eq!(log_lines(Some(0)), 1);
        assert_eq!(log_lines(Some(5000)), 1000);
        let mut s = State::default();
        s.apps.push(InstalledApp { id: "jellyfin".into(), name: "movies".into(), installed_unix: 0, claimed: true, stopped: false, last_update: None, skipped_revision: None });
        assert_eq!(resolve_app(&s, "jellyfin").unwrap(), "jellyfin");
        assert_eq!(resolve_app(&s, "movies.local").unwrap(), "jellyfin");
        assert!(resolve_app(&State::default(), "jellyfin").unwrap_err().starts_with("not_installed"));
        assert!(resolve_app(&s, "nope; rm -rf /").unwrap_err().starts_with("unknown_app"));
    }

    /// An app's name may be another app's id: the id wins, whatever the order of the apps. A host name
    /// (`<name>.local`) is the address the name points to, so there the name wins.
    #[test]
    fn an_id_is_matched_before_a_name() {
        let app = |id: &str, name: &str| InstalledApp { id: id.into(), name: name.into(), installed_unix: 0, claimed: true, stopped: false, last_update: None, skipped_revision: None };
        let mut s = State::default();
        s.apps.push(app("jellyfin", "immich"));
        s.apps.push(app("immich", "photos"));
        assert_eq!(resolve_app(&s, "immich").unwrap(), "immich");
        assert_eq!(resolve_app(&s, "immich.local").unwrap(), "jellyfin");
        assert_eq!(resolve_app(&s, "photos").unwrap(), "immich");
        assert_eq!(resolve_app(&s, "photos.local").unwrap(), "immich");
        // No app has that name: the id still finds the app, as without the suffix.
        assert_eq!(resolve_app(&s, "jellyfin.local").unwrap(), "jellyfin");
        s.apps.reverse();
        assert_eq!(resolve_app(&s, "immich").unwrap(), "immich");
        assert_eq!(resolve_app(&s, "immich.local").unwrap(), "jellyfin");
    }

    /// A tool whose own thread panicked replies with a fixed text: the panic's message could quote
    /// the distro's output or a Windows folder. The message goes to Konak's log, redacted.
    #[test]
    fn a_panicking_tool_replies_with_a_fixed_text() {
        let paths = crate::settings::tests::temp_paths("mcp-tool-panic");
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let reply = rt.block_on(off_thread(paths.clone(), |_| panic!(r"password=hunter22 at C:\Users\Jane Doe\x")));
        let ok = rt.block_on(off_thread(paths.clone(), |_| Ok("fine".to_string())));
        let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(reply, Err(INTERNAL_ERROR.to_string()));
        assert_eq!(ok, Ok("fine".to_string()));
        assert!(log.contains("mcp: a tool panicked") && !log.contains("hunter22"), "{log}");
    }

    /// Every write tool reads the distro's state before and after its operation
    /// (`reply_after_write`), so a write that starts or stops the distro is redacted as running
    /// (audit 12-20 TQ-M35: the helper alone was tested).
    #[test]
    fn every_write_tool_redacts_by_the_state_after_the_write() {
        let src = include_str!("mcp.rs");
        for f in ["async fn send(", "async fn backup_now("] {
            let body = &src[src.find(f).unwrap_or_else(|| panic!("{f}"))..];
            let body = &body[..body.find("\n    }\n").unwrap()];
            assert!(body.contains("reply_after_write(") && body.contains("diag::distro"), "{f}: {body}");
        }
    }

    /// Items 44.3, 44.5, 44.6: the read-only tools say what they cannot see.
    #[test]
    fn read_only_tools_name_their_limits() {
        let tools = Server::tool_router().list_all();
        let desc = |n: &str| tools.iter().find(|t| t.name == n).and_then(|t| t.description.as_deref()).unwrap_or_default().to_string();
        assert!(desc("konak_status").contains("ended less than 60 s ago still looks alive"), "{}", desc("konak_status"));
        let net = desc("network_check");
        assert!(net.contains("only Konak's own rules") && net.contains("empty while Konak serves on 80/443"), "{net}");
    }

    #[test]
    fn write_tools_say_a_person_confirms() {
        let tools = Server::tool_router().list_all();
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
        for w in ["install_app", "remove_app", "start_app", "stop_app", "restart_app", "rename_app", "claim_app", "update_app", "backup_now"] {
            let t = tools.iter().find(|t| t.name == w).unwrap_or_else(|| panic!("{w} missing from {names:?}"));
            let d = t.description.as_deref().unwrap_or_default();
            assert!(d.contains("A person must approve this in the Konak window") && d.contains("waits"), "{w}: {d}");
        }
        assert_eq!(tools.len(), 17, "{names:?}");
        assert!(names.contains(&"pending_updates") && names.contains(&"backup_info"), "{names:?}");
        assert!(!names.iter().any(|n| n.contains("undo")), "no MCP Undo: {names:?}");
    }

    /// rmcp deserializes tool arguments with serde before the tool runs, so an unknown argument
    /// fails the call before any pipe request; the schema says so too.
    #[test]
    fn write_tools_reject_unknown_arguments() {
        let parse = |v: Value| serde_json::from_value::<AppArgs>(v).map(|a| a.app);
        assert_eq!(parse(json!({"app": "movies"})).unwrap(), "movies");
        assert!(parse(json!({"app": "movies", "delete_data": true})).unwrap_err().to_string().contains("unknown field"));
        assert!(serde_json::from_value::<InstallArgs>(json!({"app": "immich", "force": true})).is_err());
        assert!(serde_json::from_value::<RemoveArgs>(json!({"app": "x", "delete_data": true, "name": "y"})).is_err());
        assert!(serde_json::from_value::<RenameArgs>(json!({"app": "x", "name": "y", "delete_data": false})).is_err());
        let tools = Server::tool_router().list_all();
        for w in ["install_app", "remove_app", "start_app", "stop_app", "restart_app", "rename_app", "claim_app", "update_app"] {
            let schema = &tools.iter().find(|t| t.name == w).unwrap().input_schema;
            assert_eq!(schema.get("additionalProperties"), Some(&json!(false)), "{w}: {schema:?}");
            assert_eq!(schema.get("type"), Some(&json!("object")), "{w}");
            assert!(schema["properties"].get("app").is_some(), "{w}: {schema:?}");
        }
    }

    /// A write that was asked while the distro was stopped can start it (start, install, backup),
    /// and its result can then hold the distro's text: the distro's state is read after the
    /// operation, so that text is redacted with the secret values (here: unreadable, so withheld).
    #[test]
    fn a_write_that_starts_the_distro_is_treated_as_running() {
        let paths = crate::settings::tests::temp_paths("mcp-write-started");
        let hang = shell::fake::hanging_wsl("mcp-started");
        let name = paths.distro.clone();
        let reply = std::thread::spawn(move || {
            let _wsl = shell::fake::wsl_program(&hang);
            let ran = std::cell::Cell::new(false);
            let op = || {
                ran.set(true);
                Err("failed: start of immich failed: secret-from-the-distro".to_string())
            };
            let state = |_: &Paths| Distro { name: name.clone(), exists: true, running: ran.get(), ..Default::default() };
            reply_after_write(&paths, op, state, std::time::Duration::from_secs(1))
        });
        let err = reply.join().unwrap().unwrap_err();
        assert!(err.starts_with("failed: operation_failed") && !err.contains("secret-from"), "{err}");
    }

    /// The other way round: the distro ran when the write began and was stopped by the time it
    /// ended; its text in the result is still redacted with the secret values (here: withheld).
    #[test]
    fn a_write_during_which_the_distro_stopped_is_treated_as_running() {
        let paths = crate::settings::tests::temp_paths("mcp-write-stopped");
        let hang = shell::fake::hanging_wsl("mcp-stopped");
        let name = paths.distro.clone();
        let reply = std::thread::spawn(move || {
            let _wsl = shell::fake::wsl_program(&hang);
            let ran = std::cell::Cell::new(false);
            let op = || {
                ran.set(true);
                Err("failed: start of immich failed: secret-from-the-distro".to_string())
            };
            let state = |_: &Paths| Distro { name: name.clone(), exists: true, running: !ran.get(), ..Default::default() };
            reply_after_write(&paths, op, state, std::time::Duration::from_secs(1))
        });
        let err = reply.join().unwrap().unwrap_err();
        assert!(err.starts_with("failed: operation_failed") && !err.contains("secret-from"), "{err}");
    }

    #[test]
    fn write_without_konak_running_says_so() {
        let home = std::env::temp_dir().join("konak-mcp-nopipe");
        let paths = Paths { home: home.clone(), distro: format!("konak-nopipe-{}", std::process::id()), bin: home.join("bin"), media: home.join("m"), photos: home.join("p"), data: home.join("d") };
        let err = forward(&paths, Request { op: Op::Start, app: "jellyfin".into(), name: None, delete_data: None, to: None, accept_breaking: None, include: None }).unwrap_err();
        assert_eq!(err, pipe::NOT_RUNNING);
    }

    /// A tool's reply holds text from the distro (logs, container names): when the secret values
    /// cannot be read in time, the reply is not sent unredacted; the tool says the distro is hung.
    #[test]
    fn a_reply_without_the_secret_values_is_not_sent() {
        let paths = crate::settings::tests::temp_paths("mcp-redact-hung");
        let hang = shell::fake::hanging_wsl("mcp");
        let d = Distro { name: paths.distro.clone(), exists: true, running: true, ..Default::default() };
        let started = std::time::Instant::now();
        let reply = std::thread::spawn(move || {
            let _wsl = shell::fake::wsl_program(&hang);
            redacted_reply(&paths, &d, Ok(json!({"log": "db up with secret-from-the-distro"})), std::time::Duration::from_secs(2))
        });
        while !reply.is_finished() && started.elapsed() < std::time::Duration::from_secs(10) {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert!(reply.is_finished(), "the tool still runs after {:?}", started.elapsed());
        let err = reply.join().unwrap().unwrap_err();
        assert!(err.starts_with("distro_hung") && !err.contains("secret-from-the-distro"), "{err}");
    }

    /// An approved write ran, but the secret values cannot be read afterwards: the agent gets the
    /// outcome (so it does not ask again for an operation that ran) and, for a failure, only its
    /// code; nothing the distro said.
    #[test]
    fn a_write_reply_without_the_secret_values_keeps_only_the_outcome() {
        let paths = crate::settings::tests::temp_paths("mcp-write-hung");
        let hang = shell::fake::hanging_wsl("mcp-write");
        let d = Distro { name: paths.distro.clone(), exists: true, running: true, ..Default::default() };
        let started = std::time::Instant::now();
        let replies = std::thread::spawn(move || {
            let _wsl = shell::fake::wsl_program(&hang);
            let limit = std::time::Duration::from_secs(1);
            let done = write_reply(&paths, &d, Ok(json!({"outcome": "done", "request": {"op": "start", "app": "immich"}})), limit);
            let coded = write_reply(&paths, &d, Err("failed: install_no_port: secret-from-the-distro".into()), limit);
            let plain = write_reply(&paths, &d, Err("failed: start of immich failed: secret-from-the-distro".into()), limit);
            // Item 42.17: an error that is no `<outcome>: <error>` reply (the pipe's own, such as
            // Konak not running) holds no distro text and is not split into a made-up outcome.
            let pipe_error = write_reply(&paths, &d, Err(pipe::NOT_RUNNING.into()), limit);
            assert_eq!(pipe_error.unwrap_err(), pipe::NOT_RUNNING);
            // Audit T-F6: every outcome Konak can fail with, as `reply_result` spells it, keeps only its code.
            for o in Outcome::ALL {
                let Err(e) = reply_result(json!({}), pipe::Reply::new(o, Some("install_no_port: secret-from-the-distro".into()))) else { continue };
                let r = write_reply(&paths, &d, Err(e), limit).unwrap_err();
                assert!(r.starts_with(&format!("{}: install_no_port (details withheld", o.as_str())) && !r.contains("secret-from"), "{r}");
            }
            (done, coded, plain)
        });
        while !replies.is_finished() && started.elapsed() < std::time::Duration::from_secs(15) {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert!(replies.is_finished(), "still runs after {:?}", started.elapsed());
        let (done, coded, plain) = replies.join().unwrap();
        assert!(done.as_deref().is_ok_and(|v| v.contains("\"done\"")), "{done:?}");
        let (coded, plain) = (coded.unwrap_err(), plain.unwrap_err());
        assert!(coded.starts_with("failed: install_no_port") && !coded.contains("secret-from"), "{coded}");
        assert!(plain.starts_with("failed: operation_failed") && !plain.contains("secret-from"), "{plain}");
    }

    #[test]
    fn replies_are_redacted() {
        let r = Redactor::new(vec!["0123456789abcdef".into()]);
        let v = json!({"log": "db up with 0123456789abcdef\npassword=hunter22", "n": 3, "list": ["token: abc", {"url": "postgres://u:pw@db/x"}]});
        let out = redact_value(&r, v).to_string();
        assert!(!out.contains("0123456789abcdef") && !out.contains("hunter22") && !out.contains("abc\"") && !out.contains(":pw@"), "{out}");
        assert!(out.contains("\"n\":3") && out.contains(crate::redact::MASK));
    }

    #[test]
    fn status_without_distro_does_not_list_containers() {
        let home = std::env::temp_dir().join(format!("konak-mcp-test-{}", std::process::id()));
        let paths = Paths { home: home.clone(), distro: "konak-nonexistent".into(), bin: home.join("bin"), media: home.join("m"), photos: home.join("p"), data: home.join("d") };
        let mut s = State { done: true, completed: vec!["preflight".into(), "network".into()], ..State::default() };
        s.apps.push(InstalledApp { id: "jellyfin".into(), name: "movies".into(), installed_unix: 1, claimed: true, stopped: false, last_update: None, skipped_revision: None });
        s.apps.push(InstalledApp { id: "nextcloud".into(), name: "git".into(), installed_unix: 2, claimed: false, stopped: false, last_update: None, skipped_revision: None });
        s.save(&paths);
        for (id, port) in [("jellyfin", 17101), ("nextcloud", 17102)] {
            crate::records::save(&paths, &crate::records::from_catalog(&crate::catalog::get(id).unwrap().with_port(port))).unwrap();
        }
        let d = Distro { name: paths.distro.clone(), ..Default::default() };
        let v = status(&paths, &d).unwrap();
        let logs_err = logs(&paths, &d, LogsArgs { app: "jellyfin".into(), lines: None }).unwrap_err();
        let _ = std::fs::remove_dir_all(&home);
        assert!(logs_err.starts_with("distro not running"), "{logs_err}");
        assert_eq!(v["setup"]["done"], true);
        assert_eq!(v["setup"]["steps"][0], json!({"id": "preflight", "state": "done"}));
        assert_eq!(v["setup"]["steps"][1], json!({"id": "admin", "state": "pending"}));
        assert_eq!(v["apps"][0], json!({"id": "jellyfin", "name": "movies", "url": "http://movies.local", "lan_url": null, "claimed": true, "status": "distro_not_running"}));
        assert_eq!(v["apps"][1]["claimed"], false);
        assert!(v["heartbeat"].is_null());
        let listed: Vec<(String, bool)> = v["catalog"].as_array().unwrap().iter().map(|c| (c["id"].as_str().unwrap().to_string(), c["installed"].as_bool().unwrap())).collect();
        let want: Vec<(String, bool)> = crate::catalog::all().iter().map(|m| (m.id().to_string(), ["jellyfin", "nextcloud"].contains(&m.id()))).collect();
        assert_eq!(listed, want);
    }

    /// A damaged state.json is reported as unreadable, not read as a fresh "setup not done" with no
    /// apps (item 40.1); `backup_info` too, not as an estimate over no apps.
    #[test]
    fn a_damaged_state_is_reported_as_unreadable() {
        let paths = crate::settings::tests::temp_paths("mcp-state-damaged");
        std::fs::write(paths.state_file(), "{ not json").unwrap();
        let d = Distro { name: paths.distro.clone(), ..Default::default() };
        let status = status(&paths, &d);
        let logs = logs(&paths, &d, LogsArgs { app: "jellyfin".into(), lines: None });
        let mdns = mdns(&paths, "movies");
        let backup = backup_info(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        for (tool, r) in [("status", status.map(|v| v.to_string())), ("logs", logs.map(|v| v.to_string())), ("mdns", mdns.map(|v| v.to_string())), ("backup_info", backup.map(|v| v.to_string()))] {
            let e = r.expect_err(tool);
            assert!(e.starts_with("state_unreadable"), "{tool}: {e}");
        }
    }

    #[test]
    fn status_urls_follow_the_fallback_ports() {
        let home = std::env::temp_dir().join(format!("konak-mcp-ports-test-{}", std::process::id()));
        let paths = Paths { home: home.clone(), distro: "konak-nonexistent".into(), bin: home.join("bin"), media: home.join("m"), photos: home.join("p"), data: home.join("d") };
        let mut s = State::default();
        s.apps.push(InstalledApp { id: "vaultwarden".into(), name: "vault".into(), installed_unix: 1, claimed: true, stopped: false, last_update: None, skipped_revision: None });
        s.save(&paths);
        crate::records::save(&paths, &crate::records::from_catalog(&crate::catalog::get("vaultwarden").unwrap().with_port(17104))).unwrap();
        std::fs::write(paths.supervisor_file(), r#"{"last_tick_unix":1,"lan_ip":"10.0.0.2","web_ports":{"http":18080,"https":18443},"port80_owner":"httpd.exe (pid 7)"}"#).unwrap();
        let d = Distro { name: paths.distro.clone(), ..Default::default() };
        let v = status(&paths, &d).unwrap();
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(v["apps"][0]["url"], "https://vault.local:18443");
        assert_eq!(v["heartbeat"]["web_ports"], json!({"http": 18080, "https": 18443}));
    }

    /// Each app carries its IP address (`lan_url`) while its Caddy site is live, from the same rule as
    /// the panel's (`apps::live_lan_url`): not for an app whose site Caddy dropped (the heartbeat).
    #[test]
    fn status_carries_the_live_ip_address_of_each_app() {
        let home = std::env::temp_dir().join(format!("konak-mcp-lan-test-{}", std::process::id()));
        let paths = Paths { home: home.clone(), distro: "konak-nonexistent".into(), bin: home.join("bin"), media: home.join("m"), photos: home.join("p"), data: home.join("d") };
        let mut s = State::default();
        for (id, name) in [("jellyfin", "movies"), ("immich", "photos"), ("nextcloud", "cloud")] {
            s.apps.push(InstalledApp { id: id.into(), name: name.into(), installed_unix: 1, claimed: true, stopped: false, last_update: None, skipped_revision: None });
        }
        s.save(&paths);
        for (id, port, lan) in [("jellyfin", 17101, true), ("immich", 17102, true), ("nextcloud", 17103, false)] {
            let mut m = crate::catalog::get(id).unwrap().with_port(port);
            m.definition_mut().lan_access = lan;
            crate::records::save(&paths, &crate::records::from_catalog(&m)).unwrap();
        }
        std::fs::write(paths.supervisor_file(), r#"{"last_tick_unix":1,"lan_ip":"192.168.1.5","ip_sites_dropped":["immich"]}"#).unwrap();
        let d = Distro { name: paths.distro.clone(), ..Default::default() };
        let v = status(&paths, &d).unwrap();
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(v["apps"][0]["lan_url"], "http://192.168.1.5:17201");
        assert_eq!(v["apps"][1]["lan_url"], Value::Null, "dropped by Caddy");
        assert_eq!(v["apps"][2]["lan_url"], Value::Null, "no lan_access");
    }

    /// The password an unclaimed app's first account got (`first_login`, a `secrets` value in its
    /// `.env`) never reaches an MCP client. The read tools run as `Konak::run` runs them, over a fake
    /// distro whose `.env` holds the value and whose app prints it: `konak_status` (raw and as sent),
    /// `app_logs` with the default and a short tail, and a log read that fails with the value in its
    /// last lines. None of the replies carries it.
    #[test]
    fn the_first_login_password_never_reaches_mcp() {
        const VALUE: &str = "5e3c1a9f7b2d4e6f8a0c1e3b5d7f9a2c4e6b8d0f1a3c5e7b9d2f4a6c8e0b1d3f";
        let paths = crate::settings::tests::temp_paths("mcp-first-login");
        let mut s = State::default();
        s.apps.push(InstalledApp { id: "memos".into(), name: "notes".into(), installed_unix: 1, claimed: false, stopped: false, last_update: None, skipped_revision: None });
        s.save(&paths);
        let mut m = crate::catalog::get("memos").unwrap().with_port(17105);
        m.definition_mut().secrets.push("FIRST_PASSWORD".into());
        m.definition_mut().first_login = Some(crate::catalog::FirstLogin { user: "admin".into(), password: "FIRST_PASSWORD".into() });
        crate::records::save(&paths, &crate::records::from_catalog(&m)).unwrap();
        let fail_logs = std::rc::Rc::new(std::cell::Cell::new(false));
        let fail = fail_logs.clone();
        let _fake = shell::fake::distro(move |script, _| {
            if script.contains("logs --no-color") && fail.get() {
                return shell::Out { ok: false, code: Some(1), text: format!("memos-1 exited: admin password {VALUE}\n") };
            }
            let text = if script.contains("/.env") {
                format!("KONAK_PORT=17105\nFIRST_PASSWORD={VALUE}\n")
            } else if script.contains("podman ps -a") {
                r#"[{"Names":["memos-1"],"State":"running","Status":"Up 2 minutes","Labels":{"com.docker.compose.project":"memos"}}]
## skipped
"#
                .to_string()
            } else if script.contains("logs --no-color") {
                format!("memos-1  | 2026-12-10T10:00:00Z created the first account admin with {VALUE}\n")
            } else {
                String::new()
            };
            shell::Out { ok: true, code: Some(0), text }
        });
        let d = Distro { name: paths.distro.clone(), exists: true, running: true, ..Default::default() };
        let raw = status(&paths, &d).unwrap();
        let reply = redacted_reply(&paths, &d, Ok(raw.clone()), shell::STATUS_LIMIT).unwrap();
        let tool_logs = |lines: Option<u32>| redacted_reply(&paths, &d, logs(&paths, &d, LogsArgs { app: "memos".into(), lines }), shell::STATUS_LIMIT);
        let (log, tail) = (tool_logs(None).unwrap(), tool_logs(Some(1)).unwrap());
        fail_logs.set(true);
        let failed = tool_logs(None).unwrap_err();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(raw["apps"][0]["id"], "memos", "{raw}");
        assert_eq!(raw["apps"][0]["first_login_user"], "admin", "{raw}");
        assert!(!raw.to_string().contains(VALUE), "{raw}");
        assert!(!reply.contains(VALUE), "{reply}");
        for text in [&log, &tail] {
            assert!(!text.contains(VALUE) && text.contains(crate::redact::MASK), "{text}");
        }
        assert!(failed.starts_with("logs of memos failed") && !failed.contains(VALUE) && failed.contains(crate::redact::MASK), "{failed}");
    }

    /// An installed app whose record is missing (no known port) is still in the status, without an
    /// address, so an agent sees it and can remove it.
    #[test]
    fn status_lists_an_app_without_a_known_port() {
        let home = std::env::temp_dir().join(format!("konak-mcp-no-port-test-{}", std::process::id()));
        let paths = Paths { home: home.clone(), distro: "konak-nonexistent".into(), bin: home.join("bin"), media: home.join("m"), photos: home.join("p"), data: home.join("d") };
        let mut s = State::default();
        s.apps.push(InstalledApp { id: "nextcloud".into(), name: "git".into(), installed_unix: 1, claimed: true, stopped: false, last_update: None, skipped_revision: None });
        s.save(&paths);
        let d = Distro { name: paths.distro.clone(), ..Default::default() };
        let v = status(&paths, &d).unwrap();
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(v["apps"][0], json!({"id": "nextcloud", "name": "git", "url": null, "lan_url": null, "claimed": true, "status": "distro_not_running"}));
    }

    #[test]
    fn mcp_update_args_validated() {
        let parse = |v: Value| serde_json::from_value::<UpdateArgs>(v).map(|a| (a.app, a.to, a.accept_breaking));
        let a = parse(json!({"app": "movies", "to": 3, "accept_breaking": [2, 3]})).unwrap();
        assert_eq!(a, ("movies".to_string(), 3, Some(vec![2, 3])));
        assert_eq!(parse(json!({"app": "movies", "to": 3})).unwrap().2, None);
        assert!(parse(json!({"app": "movies", "to": 3, "force": true})).unwrap_err().to_string().contains("unknown field"));
        assert!(parse(json!({"app": "movies", "to": 3, "accepted_breaking": [3]})).unwrap_err().to_string().contains("unknown field"));
        assert!(parse(json!({"app": "movies"})).unwrap_err().to_string().contains("missing field"));
        assert!(parse(json!({"app": "movies", "to": -1})).is_err());
        assert!(parse(json!({"app": "movies", "to": 3, "accept_breaking": "3"})).is_err());
        // The pipe request carries exactly what the person is asked about.
        assert_eq!(
            update_request(UpdateArgs { app: "movies".into(), to: 3, accept_breaking: None }),
            Request { op: Op::Update, app: "movies".into(), name: None, delete_data: None, to: Some(3), accept_breaking: Some(vec![]), include: None }
        );
        let tools = Server::tool_router().list_all();
        let schema = &tools.iter().find(|t| t.name == "update_app").unwrap().input_schema;
        assert!(schema["properties"].get("to").is_some() && schema["properties"].get("accept_breaking").is_some(), "{schema:?}");
    }

    fn include(apps: &[&str], libraries: &[&str], content: &[&str]) -> settings::Include {
        let v = |l: &[&str]| l.iter().map(|s| s.to_string()).collect();
        settings::Include { apps: v(apps), libraries: v(libraries), content: v(content) }
    }

    /// Each argument of backup_now that is given replaces the settings' field; the others keep it.
    /// With none given, the request carries no choice of its own (the settings' choice).
    #[test]
    fn backup_now_sends_only_the_arguments_given() {
        let args = |v: Value| serde_json::from_value::<BackupArgs>(v).unwrap();
        let sent = |v: Value| backup_request(args(v));
        let list = |l: &[&str]| Some(l.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let own = |apps, libraries, content| Some(pipe::RunChoice { apps, libraries, content });
        assert_eq!(sent(json!({})), Request { op: Op::Backup, app: String::new(), name: None, delete_data: None, to: None, accept_breaking: None, include: None });
        // Given empty is sent empty (every installed app, for `apps`); omitted is not sent.
        assert_eq!(sent(json!({"apps": []})).include, own(list(&[]), None, None));
        assert_eq!(sent(json!({"apps": ["nextcloud"]})).include, own(list(&["nextcloud"]), None, None));
        assert_eq!(sent(json!({"libraries": []})).include, own(None, list(&[]), None));
        assert_eq!(sent(json!({"content": [], "libraries": ["media"]})).include, own(None, list(&["media"]), list(&[])));
        assert_eq!(sent(json!({"apps": null})).include, None, "null is omitted");
        assert!(serde_json::from_value::<BackupArgs>(json!({"apps": [], "password": "x"})).err().unwrap().to_string().contains("unknown field"));
        assert!(serde_json::from_value::<BackupArgs>(json!({"apps": "all"})).is_err());
        let tools = Server::tool_router().list_all();
        let schema = &tools.iter().find(|t| t.name == "backup_now").unwrap().input_schema;
        assert_eq!(schema.get("additionalProperties"), Some(&json!(false)), "{schema:?}");
        for p in ["apps", "libraries", "content"] {
            assert!(schema["properties"].get(p).is_some(), "{p}: {schema:?}");
        }
        assert!(schema["properties"]["apps"].to_string().contains("every installed app"), "{schema:?}");
    }

    /// backup_info on a home with no location and no password, a settings choice and a history
    /// whose entries name a Windows file: every field, and no path anywhere.
    #[test]
    fn backup_info_has_its_fields_and_no_windows_path() {
        let paths = crate::settings::tests::temp_paths("mcp-backup-info");
        let mut s = State { done: true, ..State::default() };
        s.apps.push(InstalledApp { id: "jellyfin".into(), name: "movies".into(), installed_unix: 1, claimed: true, stopped: false, last_update: None, skipped_revision: None });
        s.save(&paths);
        let mut settings = settings::Settings::default();
        settings.backup.include = include(&["jellyfin"], &["photos"], &[]);
        settings.backup.schedule = settings::Schedule { kind: "weekly".into(), time: "02:30".into(), weekday: 3 };
        settings::save(&paths, &settings).unwrap();
        std::fs::create_dir_all(&paths.photos).unwrap();
        std::fs::write(paths.photos.join("a.jpg"), b"1234567").unwrap();
        let history = json!([
            {"file": r"C:\Users\Jane Doe\Backups\konak-20261209-030000.konakbackup", "created_unix": 20, "size_bytes": 900, "apps": ["jellyfin"], "status": "partial", "error": null, "step": null, "skipped": 1, "notes": [r"photos/Jane Doe/a.jpg (unreadable: C:\Users\Jane Doe\a.jpg)"]},
            {"file": "", "created_unix": 10, "size_bytes": 0, "apps": [], "status": "failed", "error": "backup_no_space", "detail": r"\\nas\Jane Doe", "step": "prepare"},
        ]);
        std::fs::write(paths.home.join("backup-history.json"), history.to_string()).unwrap();
        let v = backup_info(&paths).unwrap();
        let mut all = settings::Settings::default();
        let location = std::env::temp_dir().join(format!("konak-mcp-backup-info-out-{}", std::process::id()));
        std::fs::create_dir_all(&location).unwrap();
        all.backup.location = Some(location.to_string_lossy().into_owned());
        settings::save(&paths, &all).unwrap();
        let every = backup_info(&paths).unwrap();
        // On the network (a mapped drive, a share): never asked for its free room.
        let mapped = backup_info_with(&paths, &|_| true).unwrap();
        let mut share = settings::Settings::default();
        share.backup.location = Some(r"\\konak-offline-test.invalid\Backups".into());
        std::fs::write(paths.home.join("settings.json"), serde_json::to_vec(&share).unwrap()).unwrap();
        let started = std::time::Instant::now();
        let unc = backup_info_with(&paths, &|_| panic!("a share has no drive letter")).unwrap();
        let unc_took = started.elapsed();
        let _ = std::fs::remove_dir_all(&location);
        let _ = std::fs::remove_dir_all(&paths.home);
        let text = v.to_string();
        assert!(!text.contains(":\\") && !text.contains("\\\\") && !text.contains("Jane"), "{text}");
        assert_eq!(
            v,
            json!({
                "location_set": false,
                "free_bytes": null,
                "password_set": false,
                "settings": {"apps": ["jellyfin"], "libraries": ["photos"], "content": []},
                "estimate_bytes": 7,
                "schedule": {"kind": "weekly", "time": "02:30", "weekday": 3},
                "running": false,
                "last": [
                    {"created_unix": 20, "size_bytes": 900, "result": "finished_with_items_left_out", "left_out": ["unreadable"]},
                    {"created_unix": 10, "size_bytes": 0, "result": "failed", "left_out": []},
                ],
            })
        );
        assert_eq!((every["location_set"].clone(), every["settings"]["apps"].clone(), every["estimate_bytes"].clone()), (json!(true), json!("all"), json!(0)));
        assert!(every["free_bytes"].as_u64().is_some_and(|b| b > 0), "{every}");
        assert_eq!((mapped["location_set"].clone(), mapped["free_bytes"].clone()), (json!(true), Value::Null));
        assert_eq!((unc["location_set"].clone(), unc["free_bytes"].clone()), (json!(true), Value::Null));
        assert!(unc_took < std::time::Duration::from_secs(2), "{unc_took:?}");
        assert!(!unc.to_string().contains("\\\\") && !unc.to_string().contains("offline-test"), "{unc}");
        assert!(!every.to_string().contains(":\\") && !every.to_string().contains("\\\\"), "{every}");
    }

    /// backup_now's reply is the run's own history entry, which Konak sends with the reply (found by
    /// the file the run wrote): finished, or finished with items left out and their reason codes,
    /// never success for the latter. The MCP side never picks an entry from the history itself, so a
    /// scheduled run that ended meanwhile is never reported (`backup::run_summary` finds the entry). A refusal or denial is an error.
    #[test]
    fn backup_now_replies_with_the_runs_own_entry() {
        let done = |run: Option<backup::RunSummary>| {
            let reply = pipe::Reply { backup: run, ..pipe::Reply::new(Outcome::Done, None) };
            // Through the pipe's JSON, as the MCP process gets it.
            let line = serde_json::to_vec(&reply).unwrap();
            backup_result(serde_json::from_slice(&line).unwrap())
        };
        let run = |result: &str, left_out: &[&str]| backup::RunSummary { created_unix: 100, size_bytes: 4096, result: result.into(), left_out: left_out.iter().map(|c| c.to_string()).collect() };
        let finished = done(Some(run("finished", &[])));
        let partial = done(Some(run("finished_with_items_left_out", &["app_busy", "file_changed_while_read"])));
        let unknown = done(None);
        assert_eq!(finished, Ok(json!({"result": "finished", "size_bytes": 4096, "left_out": []})));
        assert_eq!(partial, Ok(json!({"result": "finished_with_items_left_out", "size_bytes": 4096, "left_out": ["app_busy", "file_changed_while_read"]})));
        assert_eq!(unknown.unwrap()["outcome"], "done");
        let err = |o, e: &str| backup_result(pipe::Reply::new(o, Some(e.into()))).unwrap_err();
        assert_eq!(err(Outcome::Failed, "backup_no_space"), "failed: backup_no_space");
        assert!(err(Outcome::Busy, "backup_running: a backup, restore or update is running").starts_with("busy: backup_running"));
        assert!(err(Outcome::Invalid, "backup_no_password").starts_with("invalid: backup_no_password"));
        assert!(err(Outcome::Denied, "the person did not approve this").starts_with("denied: "));
        let running = backup_result(pipe::Reply::new(Outcome::Running, None)).unwrap();
        assert!(running["note"].as_str().unwrap().contains("backup_info"), "{running}");
    }

    #[test]
    fn pending_updates_tool_output_shape() {
        let home = std::env::temp_dir().join(format!("konak-mcp-pending-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let paths = Paths { home: home.clone(), distro: "konak-nonexistent".into(), bin: home.join("bin"), media: home.join("m"), photos: home.join("p"), data: home.join("d") };
        let mut s = State { done: true, ..State::default() };
        s.apps.push(InstalledApp { id: "nextcloud".into(), name: "git".into(), installed_unix: 1, claimed: true, stopped: false, last_update: None, skipped_revision: Some(7) });
        s.apps.push(InstalledApp { id: "jellyfin".into(), name: "movies".into(), installed_unix: 1, claimed: true, stopped: false, last_update: None, skipped_revision: None });
        s.save(&paths);
        let newest = catalog::get("nextcloud").unwrap();
        // A record without a revision: one breaking step to the newest definition.
        crate::records::save(&paths, &crate::records::InstallRecord { revision: None, ..crate::records::from_catalog(newest) }).unwrap();
        crate::records::save(&paths, &crate::records::from_catalog(catalog::get("jellyfin").unwrap())).unwrap();
        // An Undo of jellyfin that did not finish: offline, with its snapshot kept.
        let inflight = json!({"id": "jellyfin", "from": 1, "to": 2, "steps_done": [], "phase": "undoing", "snapshot": "update-1", "old_record": null});
        std::fs::write(home.join("update-inflight.json"), inflight.to_string()).unwrap();
        let v = pending_updates(&paths);
        let _ = std::fs::remove_dir_all(&home);
        let step = json!({"from": null, "to": newest.revision(), "breaking": true, "security": newest.security()});
        assert_eq!(
            v["apps"][0],
            json!({
                "id": "nextcloud",
                "pending": {"kind": "unknown_version", "steps": [step]},
                "last_update": null,
                "skipped_revision": 7,
                "estimate": {"downtime_s": newest.health_timeout_s(), "disk_bytes": crate::update::disk_needed(0)},
                "offline": false,
                "offline_cause": null,
            })
        );
        assert_eq!(v["apps"][1], json!({"id": "jellyfin", "pending": {"kind": "up_to_date"}, "last_update": null, "skipped_revision": null, "estimate": {"downtime_s": null, "disk_bytes": null}, "offline": true, "offline_cause": "undo"}));
        assert_eq!(v["apps"].as_array().unwrap().len(), 2);
        assert!(v["note"].as_str().is_some_and(|n| n.contains("update_app")), "{v}");
    }
}
