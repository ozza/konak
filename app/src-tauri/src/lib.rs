pub mod apps;
pub mod backup;
pub mod backup_format;
pub mod ca;
pub mod catalog;
pub mod clipboard;
pub mod confirm;
pub mod diag;
pub mod folder_check;
pub mod installer;
pub mod konak_update;
pub mod mcp;
pub mod paths;
pub mod pipe;
pub mod records;
pub mod redact;
pub mod restore;
pub mod services;
pub mod settings;
pub mod shutdown;
pub mod shell;
pub mod uninstall;
pub mod update;
pub mod updates;

use crate::catalog::AppDefinition;
use installer::{Flow, Preflight, State, STEPS};
use paths::Paths;
use serde::Serialize;
use services::Supervisor;
use std::collections::HashSet;
use std::io::Write;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Emitter, Manager, WindowEvent};

const LOCALE_EN: &str = include_str!("../../src/locales/en.json");
const LOCALE_TR: &str = include_str!("../../src/locales/tr.json");

pub fn log(paths: &Paths, msg: &str) {
    let _ = std::fs::create_dir_all(paths.log_dir());
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(paths.install_log()) {
        let _ = writeln!(f, "{} {msg}", installer::now());
    }
}

#[derive(Default)]
struct Runtime {
    running: bool,
    current: Option<String>,
    failed: Option<String>,
    error: Option<String>,
    preflight: Option<Preflight>,
    /// Konak's firewall rules are missing (checked when the panel loads); the panel offers a repair.
    firewall_missing: bool,
    repairing: bool,
    repair_error: Option<String>,
    /// Set at start when the app storage cannot be used (`storage_legacy_layout`, or technical
    /// text); services stay off.
    storage_error: Option<String>,
    /// The MCP write tools are off because the pipe could not be created (`serve_pipe`): `taken`
    /// (another process holds the name) or `failed` (anything else; the log says what).
    mcp_pipe_off: Option<&'static str>,
}

struct Konak {
    paths: Paths,
    sup: Arc<Supervisor>,
    rt: Mutex<Runtime>,
    /// App ids with an operation in progress; one operation per app at a time.
    busy: Mutex<HashSet<String>>,
    /// The MCP write request waiting for the user's answer, if any.
    confirm: Mutex<confirm::Slot>,
}

#[derive(Serialize, Clone)]
struct StepStatus {
    id: &'static str,
    state: &'static str,
}

#[derive(Serialize, Clone)]
struct Summary {
    minutes: f64,
    uac_prompts: u32,
    reboots: u32,
    download_mb: f64,
}

#[derive(Serialize, Clone)]
struct Status {
    steps: Vec<StepStatus>,
    running: bool,
    error: Option<String>,
    reboot_needed: bool,
    done: bool,
    url: Option<String>,
    network_category: Option<String>,
    firewall_missing: bool,
    repairing: bool,
    repair_error: Option<String>,
    /// The app storage cannot be used, so nothing started: `storage_legacy_layout` or technical text.
    storage_error: Option<String>,
    summary: Option<Summary>,
    /// `{http, https, port80_owner}`: 80/443, or a fallback pair such as 18080/18443 while another program holds port 80
    /// (then `port80_owner` names it when known, e.g. `httpd.exe (pid 1234)`).
    web_ports: services::WebStatus,
    /// The MCP write tools are off, `taken` (another process holds the pipe name) or `failed`; Konak
    /// keeps trying.
    mcp_pipe_off: Option<&'static str>,
}

fn build_status(k: &Konak) -> Status {
    let (s, load_error) = match State::try_load(&k.paths) {
        Ok(s) => (s, None),
        Err(e) => (State::default(), Some(e)),
    };
    let web = k.sup.web_status();
    let rt = k.rt.lock().unwrap();
    let steps = STEPS
        .iter()
        .map(|&id| {
            let state = if s.completed.iter().any(|c| c == id) {
                "done"
            } else if s.skipped.iter().any(|c| c == id) {
                "skipped"
            } else if rt.current.as_deref() == Some(id) && rt.running {
                "running"
            } else if rt.failed.as_deref() == Some(id) {
                "failed"
            } else {
                "pending"
            };
            StepStatus { id, state }
        })
        .collect();
    Status {
        steps,
        running: rt.running,
        error: rt.error.clone().or(load_error),
        reboot_needed: s.reboot_pending && !rt.running,
        done: s.done,
        url: s.done.then(|| web.ports().url(false, services::HOME_NAME)),
        network_category: rt.preflight.as_ref().map(|p| p.network_category.clone()),
        firewall_missing: rt.firewall_missing,
        repairing: rt.repairing,
        repair_error: rt.repair_error.clone(),
        storage_error: rt.storage_error.clone(),
        summary: s.done.then(|| Summary {
            minutes: (s.finished_unix.saturating_sub(s.started_unix)) as f64 / 60.0,
            uac_prompts: s.uac_prompts,
            reboots: s.reboots,
            download_mb: s.rx_total as f64 / 1_048_576.0,
        }),
        web_ports: web,
        mcp_pipe_off: rt.mcp_pipe_off,
    }
}

fn emit(app: &AppHandle) {
    let k = app.state::<Konak>();
    let _ = app.emit("status", build_status(&k));
}

fn run_all(app: AppHandle, set_private: bool) {
    let k = app.state::<Konak>();
    {
        let mut rt = k.rt.lock().unwrap();
        if rt.running {
            return;
        }
        rt.running = true;
        rt.failed = None;
        rt.error = None;
    }
    emit(&app);
    let paths = k.paths.clone();
    let mut state = match State::try_load(&paths) {
        Ok(s) => s,
        Err(e) => {
            let mut rt = k.rt.lock().unwrap();
            rt.running = false;
            rt.error = Some(e);
            drop(rt);
            emit(&app);
            return;
        }
    };
    if state.started_unix == 0 {
        state.started_unix = installer::now();
        log(&paths, "install started");
    }
    if let Err(e) = installer::register_autostart() {
        log(&paths, &format!("autostart: {e}"));
    }

    let pre = match installer::preflight(&paths) {
        Ok(p) => p,
        Err(e) => {
            let mut rt = k.rt.lock().unwrap();
            rt.running = false;
            rt.failed = Some("preflight".into());
            rt.error = Some(e);
            drop(rt);
            emit(&app);
            return;
        }
    };
    if state.rx_baseline.is_none() {
        state.rx_baseline = Some(pre.rx_bytes);
    }
    k.rt.lock().unwrap().preflight = Some(pre.clone());
    state.save(&paths);

    for step in STEPS {
        if state.finished(step) {
            continue;
        }
        k.rt.lock().unwrap().current = Some(step.into());
        emit(&app);
        let t0 = std::time::Instant::now();
        let result = installer::run_step(step, &paths, &mut state, &pre, set_private, &k.sup);
        log(&paths, &format!("step {step}: {:.1}s", t0.elapsed().as_secs_f64()));
        state.save(&paths);
        // The admin step may have switched the network to Private; the panel's notice follows.
        if step == "admin" && result.is_ok() {
            if let Ok(p) = installer::preflight(&paths) {
                k.rt.lock().unwrap().preflight = Some(p);
            }
        }
        match result {
            Ok(Flow::Next) => emit(&app),
            Ok(Flow::Pause) => break,
            Err(e) => {
                log(&paths, &format!("step {step} failed: {e}"));
                let mut rt = k.rt.lock().unwrap();
                rt.failed = Some(step.into());
                rt.error = Some(e);
                break;
            }
        }
    }

    if STEPS.iter().all(|s| state.finished(s)) && !state.done {
        state.done = true;
        state.finished_unix = installer::now();
        if let (Some(base), Ok(p)) = (state.rx_baseline, installer::preflight(&paths)) {
            state.rx_total += p.rx_bytes - base;
        }
        state.rx_baseline = None;
        state.save(&paths);
        log(&paths, &format!("install done: uac={} reboots={} rx_bytes={}", state.uac_prompts, state.reboots, state.rx_total));
        if let Err(e) = after_setup(|| installer::storage_ensure(&paths, false), || k.sup.start()) {
            log(&paths, &format!("app storage: {e}"));
            k.rt.lock().unwrap().storage_error = Some(e);
        }
    }
    {
        let mut rt = k.rt.lock().unwrap();
        rt.running = false;
        rt.current = None;
    }
    emit(&app);
}

/// Once setup is done in this process: the app storage is checked (`storage.sh ensure`; the engine
/// step may have run it in an earlier process, which this one's gate never saw) and the services
/// started, so app operations work without a restart. A failure is the panel's storage notice, with
/// its Retry.
fn after_setup(ensure: impl FnOnce() -> Result<(), String>, services: impl FnOnce()) -> Result<(), String> {
    ensure()?;
    services();
    Ok(())
}

#[tauri::command]
fn get_status(k: tauri::State<Konak>) -> Status {
    build_status(&k)
}

#[tauri::command]
fn start_install(app: AppHandle, set_private: bool) {
    std::thread::spawn(move || run_all(app, set_private));
}

/// Refused unless the install is waiting for the reboot WSL needs, so nothing else that can invoke
/// commands in the webview can restart the PC.
#[tauri::command]
fn restart_pc(k: tauri::State<Konak>) -> Result<(), String> {
    State::load(&k.paths).may_restart_pc()?;
    shell::run("shutdown.exe", &["/r", "/t", "0"]);
    Ok(())
}

/// Re-reads the network category and, once set up, whether Konak's firewall rules exist. Both are
/// read-only; the panel calls this when it loads, and the result arrives as a `status` event.
#[tauri::command]
async fn refresh_network(app: AppHandle) -> Result<(), String> {
    let handle = app.clone();
    blocking(app, move |p| {
        let pre = installer::preflight(p).ok();
        let missing = State::load(p).done && installer::firewall_missing(p);
        let k = handle.state::<Konak>();
        let mut rt = k.rt.lock().unwrap();
        if pre.is_some() {
            rt.preflight = pre;
        }
        rt.firewall_missing = missing;
        drop(rt);
        k.sup.set_lan_blocked(missing);
        emit(&handle);
    })
    .await
}

/// The programs setup and Repair give firewall rules, for the panel's "what will change" details.
#[tauri::command]
fn firewall_programs(app: AppHandle) -> Vec<String> {
    let p = &app.state::<Konak>().paths;
    [p.caddy(), p.mdns()].iter().map(|x| x.to_string_lossy().to_string()).collect()
}

/// "Repair network access" in the panel: the setup's elevated step again, so one UAC prompt, only
/// ever on this click. Progress and result arrive as `status` events.
#[tauri::command]
fn repair_network(app: AppHandle) {
    let k = app.state::<Konak>();
    {
        let mut rt = k.rt.lock().unwrap();
        if rt.repairing {
            return;
        }
        rt.repairing = true;
        rt.repair_error = None;
    }
    emit(&app);
    std::thread::spawn(move || {
        let k = app.state::<Konak>();
        let result = installer::repair_network(&k.paths);
        let missing = installer::firewall_missing(&k.paths);
        let mut rt = k.rt.lock().unwrap();
        rt.repairing = false;
        rt.firewall_missing = missing;
        rt.repair_error = result.err();
        drop(rt);
        k.sup.set_lan_blocked(missing);
        emit(&app);
    });
}

/// "Try again" on the app storage notice: the start sequence again (storage check, then services
/// and recovery), mounting the store over stray files this time (`storage.sh ensure --retry`).
/// Only while a storage failure is shown, so a second click does nothing; the result arrives as a
/// `status` event.
#[tauri::command]
fn retry_storage(app: AppHandle) {
    let k = app.state::<Konak>();
    if k.rt.lock().unwrap().storage_error.take().is_none() {
        return;
    }
    emit(&app);
    start_services_and_recover(app.clone(), k.sup.clone(), true, None);
}

/// Progress of a long app operation, emitted as `app-progress`: `state` is running, done or failed.
#[derive(Serialize, Clone)]
struct AppProgress {
    id: String,
    op: &'static str,
    state: &'static str,
    error: Option<String>,
}

/// Runs an app operation on its own thread and reports through `app-progress` events. Returns
/// `busy` at once when another operation on the same app is still running.
fn spawn_op(app: AppHandle, id: String, op: &'static str, f: impl FnOnce(&Paths) -> Result<(), String> + Send + 'static) -> Result<(), String> {
    spawn_op_notify(app, id, op, None, f)
}

/// `spawn_op`, and `done` receives the result when the operation ends.
fn spawn_op_notify(
    app: AppHandle,
    id: String,
    op: &'static str,
    done: Option<mpsc::Sender<Result<(), String>>>,
    f: impl FnOnce(&Paths) -> Result<(), String> + Send + 'static,
) -> Result<(), String> {
    // App folders must be on the btrfs store; nothing runs before `storage.sh ensure` succeeded.
    installer::storage_ready(&app.state::<Konak>().paths)?;
    let k = app.state::<Konak>();
    if !k.busy.lock().unwrap().insert(id.clone()) {
        return Err("busy".into());
    }
    let _ = app.emit("app-progress", AppProgress { id: id.clone(), op, state: "running", error: None });
    let handle = app.clone();
    std::thread::spawn(move || {
        let k = handle.state::<Konak>();
        let result = {
            // Released even if `f` panics, so the app does not stay busy until Konak restarts.
            let _release = ReleaseBusy(&k.busy, &id);
            f(&k.paths)
        };
        // Apply a changed app list to Caddy and mDNS now rather than at the next tick.
        k.sup.tick();
        // Panel and MCP operations both get a result line in install.log.
        let (state, error) = match result {
            Ok(()) => {
                log(&k.paths, &format!("{op} {id} done"));
                ("done", None)
            }
            Err(e) => {
                log(&k.paths, &format!("{op} {id} failed: {e}"));
                ("failed", Some(e))
            }
        };
        if let Some(done) = done {
            let _ = done.send(error.clone().map_or(Ok(()), Err));
        }
        let _ = handle.emit("app-progress", AppProgress { id, op, state, error });
    });
    Ok(())
}

/// Removes an app id from the busy set when dropped.
struct ReleaseBusy<'a>(&'a Mutex<HashSet<String>>, &'a str);

impl Drop for ReleaseBusy<'_> {
    fn drop(&mut self) {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(self.1);
    }
}

/// The supervisor's re-render for new web ports, run as app operations: every claimed app is busy
/// meanwhile (the panel shows it restarting, op `restart`, and refuses other operations on it), and
/// an operation already running on one of them postpones the whole re-render (the supervisor
/// retries a minute later), so two renders of one app never overlap.
fn rerender_for_ports(app: &AppHandle, ports: services::WebPorts) -> Result<(), String> {
    let k = app.try_state::<Konak>().ok_or("not ready")?;
    // App folders must be on the btrfs store; nothing runs before `storage.sh ensure` succeeded.
    installer::storage_ready(&app.state::<Konak>().paths)?;
    let state = State::try_load(&k.paths)?;
    if state.rendered_ports == ports {
        return Ok(());
    }
    let ids: Vec<String> = state.apps.iter().filter(|a| a.claimed).map(|a| a.id.clone()).collect();
    rerender_as_ops(app, &ids, |on_app| apps::rerender_for_ports(&k.paths, ports, on_app))
}

/// The supervisor's re-render for a new LAN IP, run as app operations like `rerender_for_ports`,
/// for the claimed apps that use `${KONAK_LAN_URL}`. With none, the IP is only recorded.
fn rerender_for_lan_ip(app: &AppHandle, ip: &str) -> Result<(), String> {
    let k = app.try_state::<Konak>().ok_or("not ready")?;
    let state = State::try_load(&k.paths)?;
    if state.rendered_lan_ip.as_deref() == Some(ip) {
        return Ok(());
    }
    let ids = apps::lan_url_users(&k.paths, &state);
    // App folders must be on the btrfs store, as for every operation; recording the IP needs none.
    if !ids.is_empty() {
        installer::storage_ready(&app.state::<Konak>().paths)?;
    }
    rerender_as_ops(app, &ids, |on_app| apps::rerender_for_lan_ip(&k.paths, ip, on_app))
}

/// Runs a re-render with the apps `ids` busy, each shown restarting until its result: an operation
/// already running on one of them postpones the whole (the supervisor retries a minute later).
fn rerender_as_ops(app: &AppHandle, ids: &[String], run: impl FnOnce(&dyn Fn(&str, &Result<(), String>)) -> Result<(), String>) -> Result<(), String> {
    let k = app.try_state::<Konak>().ok_or("not ready")?;
    {
        let mut busy = k.busy.lock().unwrap();
        if let Some(id) = ids.iter().find(|id| busy.contains(*id)) {
            return Err(format!("{id} has an operation in progress"));
        }
        busy.extend(ids.iter().cloned());
    }
    let progress = |id: &str, state: &'static str, error: Option<String>| {
        let _ = app.emit("app-progress", AppProgress { id: id.to_string(), op: "restart", state, error });
    };
    for id in ids {
        progress(id, "running", None);
    }
    let result = run(&|id, r| {
        k.busy.lock().unwrap().remove(id);
        match r {
            Ok(()) => progress(id, "done", None),
            Err(e) => progress(id, "failed", Some(e.clone())),
        }
    });
    // Apps it skipped (left the catalog) are released too.
    let mut busy = k.busy.lock().unwrap();
    for id in ids {
        if busy.remove(id) {
            progress(id, "done", None);
        }
    }
    result
}

/// Runs blocking work off the main thread for async commands.
async fn blocking<T: Send + 'static>(app: AppHandle, f: impl FnOnce(&Paths) -> T + Send + 'static) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(move || f(&app.state::<Konak>().paths)).await.map_err(|e| e.to_string())
}

#[tauri::command]
fn list_catalog() -> Vec<catalog::PanelApp> {
    catalog::all().iter().map(catalog::PanelApp::from).collect()
}

#[tauri::command]
async fn list_apps(app: AppHandle) -> Result<Vec<apps::AppInfo>, String> {
    blocking(app, apps::list).await
}

/// CPU and memory per installed app; empty while the distro is not running (never starts it).
#[tauri::command]
async fn app_stats(app: AppHandle) -> Result<Vec<apps::AppStats>, String> {
    blocking(app, apps::stats).await?
}

#[tauri::command]
fn install_app(app: AppHandle, id: String, choices: Option<apps::InstallChoices>) -> Result<(), String> {
    // A repair of an installed app works from its install record, so the catalog need not have it.
    if catalog::get(&id).is_none() && !State::load(&app.state::<Konak>().paths).apps.iter().any(|a| a.id == id) {
        return Err("unknown_app".into());
    }
    let id2 = id.clone();
    let choices = choices.unwrap_or_default();
    let handle = app.clone();
    // Installed, but part of the choices not applied (`apps::Installed::note`): the panel says so.
    spawn_op(app, id, "install", move |p| {
        let done = apps::install(p, &id2, &choices)?;
        if let Some(note) = done.note {
            let _ = handle.emit("install-note", serde_json::json!({"id": id2, "note": note}));
        }
        Ok(())
    })
}

#[tauri::command]
fn remove_app(app: AppHandle, id: String, delete_data: bool) -> Result<(), String> {
    let work = remove_op(&app, id.clone(), delete_data);
    spawn_op(app, id, "remove", work)
}

/// `apps::remove`, then the app's route is no longer held paused: a removal ends an unfinished
/// update of it (`update::cancel_for_removal`), whose route stayed closed until then.
fn remove_op(app: &AppHandle, id: String, delete_data: bool) -> impl FnOnce(&Paths) -> Result<(), String> + Send + 'static {
    let sup = app.state::<Konak>().sup.clone();
    move |p| {
        apps::remove(p, &id, delete_data)?;
        sup.resume_route(&id);
        Ok(())
    }
}

/// "Start afresh": deletes what Konak kept of a removed app (`apps::forget_kept`), as an app
/// operation (op `forget_kept`), so nothing else runs on that app meanwhile.
#[tauri::command]
fn forget_kept_app(app: AppHandle, id: String) -> Result<(), String> {
    let id2 = id.clone();
    spawn_op(app, id, "forget_kept", move |p| apps::forget_kept(p, &id2))
}

/// Apps removed with their data kept, with their Windows folders (for "Start afresh").
#[tauri::command]
async fn kept_apps(app: AppHandle) -> Result<Vec<apps::KeptApp>, String> {
    blocking(app, apps::kept_apps).await
}

/// Local name checks answer at once; the LAN check and the re-render run on the thread.
#[tauri::command]
fn rename_app(app: AppHandle, id: String, name: String) -> Result<(), String> {
    apps::validate_name(&State::load(&app.state::<Konak>().paths), &id, &name)?;
    let id2 = id.clone();
    spawn_op(app, id, "rename", move |p| apps::rename(p, &id2, &name))
}

/// The install wizard's check of a folder chosen for content entry `var` of app `id`.
#[tauri::command]
async fn check_folder(app: AppHandle, id: String, var: String, path: String) -> Result<folder_check::FolderCheck, String> {
    blocking(app, move |p| folder_check::check(p, &id, &var, &path)).await?
}

/// The install wizard's folders of catalog app `id` (content variable or library variable -> Windows
/// folder), and whether they are those of data kept after a removal.
#[tauri::command]
async fn default_folders(app: AppHandle, id: String) -> Result<records::WizardFolders, String> {
    let m = catalog::get(&id).ok_or("unknown_app")?;
    blocking(app, move |p| records::wizard_folders(p, m)).await
}

/// The install wizard's size of a folder chosen for content (its own call: the walk may take long).
#[tauri::command]
async fn folder_size(app: AppHandle, path: String) -> Result<Option<u64>, String> {
    blocking(app, move |_| folder_check::size(&path)).await
}

/// The install wizard's check of a `.local` name for a new app (it asks the LAN).
#[tauri::command]
async fn check_name(app: AppHandle, name: String) -> Result<(), String> {
    blocking(app, move |p| apps::check_name(p, &name)).await?
}

/// The install wizard's first name for catalog app `id`: the first free one from its default name.
#[tauri::command]
async fn suggest_name(app: AppHandle, id: String) -> Result<Option<String>, String> {
    let base = catalog::get(&id).ok_or("unknown_app")?.default_name().to_string();
    blocking(app, move |p| apps::suggest_name(p, &base)).await
}

/// The user has created the admin account on this PC: publish the app's `.local` name.
#[tauri::command]
fn claim_app(app: AppHandle, id: String) -> Result<(), String> {
    let id2 = id.clone();
    spawn_op(app, id, "claim", move |p| apps::claim(p, &id2))
}

/// The generated password of an unclaimed app's first account (`apps::first_login_password`), read
/// from the distro when the panel's Show asks for it. Refused (`busy`) while an operation runs on the
/// app, such as its claim. The value is returned only to the panel: never logged.
#[tauri::command]
async fn first_login_password(app: AppHandle, id: String) -> Result<String, String> {
    if app.state::<Konak>().busy.lock().unwrap().contains(&id) {
        return Err("busy".into());
    }
    blocking(app, move |p| apps::first_login_password(p, &id)).await?
}

/// The panel's Copy of that password: read as `first_login_password` reads it, under the same
/// refusals, and put on the Windows clipboard here (`clipboard::copy_secret`: out of clipboard
/// history and cloud sync, cleared after 60 s), so the value never goes to the webview.
#[tauri::command]
async fn copy_first_login_password(app: AppHandle, id: String) -> Result<(), String> {
    if app.state::<Konak>().busy.lock().unwrap().contains(&id) {
        return Err("busy".into());
    }
    blocking(app, move |p| clipboard::copy_secret(&apps::first_login_password(p, &id)?)).await?
}

#[tauri::command]
fn restart_app(app: AppHandle, id: String) -> Result<(), String> {
    let id2 = id.clone();
    spawn_op(app, id, "restart", move |p| apps::restart(p, &id2))
}

#[tauri::command]
fn stop_app(app: AppHandle, id: String) -> Result<(), String> {
    let id2 = id.clone();
    spawn_op(app, id, "stop", move |p| apps::stop(p, &id2))
}

#[tauri::command]
fn start_app(app: AppHandle, id: String) -> Result<(), String> {
    let id2 = id.clone();
    spawn_op(app, id, "start", move |p| apps::start(p, &id2))
}

// ---- MCP write requests over the pipe ------------------------------------------------------
//
// A pipe request reaches an app operation on one path only: `pipe_request` -> `confirm::handle`,
// whose answer wait returns true -> the request is validated again and unchanged -> `execute`. The
// wait returns true only when the receiver from `confirm::Slot::open` yields `true`, and the only
// sender on it is `Slot::answer`, called by the `mcp_answer` command with the request's id when the
// user clicks Approve in the window.

/// How long an approved operation is waited for before the reply says `running`.
const OP_WAIT: Duration = Duration::from_secs(15 * 60);

/// Pipe connections handled at once; one more gets `busy` (only one request can wait for an
/// answer anyway, so this only bounds the threads clients can tie up).
const PIPE_HANDLERS: usize = 4;
/// Instances beyond the handlers, so a listening instance is there to answer `busy`.
const PIPE_SPARE: u32 = 2;

/// How long Konak waits before it tries again to create a pipe name another process holds.
const PIPE_RETRY: Duration = Duration::from_secs(30);

/// Calls `bind` until it succeeds, calling `wait` between tries. `off` hears the first failure,
/// and `None` once a bind succeeds after failures.
fn bind_until_free<L, E>(mut bind: impl FnMut() -> Result<L, E>, mut off: impl FnMut(Option<&E>), mut wait: impl FnMut()) -> L {
    let mut failed = false;
    loop {
        match bind() {
            Ok(l) => {
                if failed {
                    off(None);
                }
                return l;
            }
            Err(e) => {
                if !failed {
                    off(Some(&e));
                }
                failed = true;
                wait();
            }
        }
    }
}

/// Serves the MCP pipe for the life of the process, one thread per instance; without it the MCP
/// write tools report that Konak is not running. While the pipe cannot be created, the panel says
/// the write tools are off and it is tried again (under a new name) every `PIPE_RETRY`.
fn serve_pipe(app: AppHandle) {
    let paths = app.state::<Konak>().paths.clone();
    let listener = bind_until_free(
        || pipe::listen(&paths, PIPE_HANDLERS as u32 + PIPE_SPARE),
        |off| {
            note_pipe(&app.state::<Konak>().rt, &paths, off);
            emit(&app);
        },
        || std::thread::sleep(PIPE_RETRY),
    );
    let gate = Arc::new(pipe::Gate::new(PIPE_HANDLERS));
    for conn in listener.instances {
        let (handle, gate) = (app.clone(), Arc::clone(&gate));
        std::thread::spawn(move || loop {
            if conn.accept() {
                // No instance can be created after `bind`, so a panic must not end this loop: the
                // connection is dropped and the instance serves the next one. `confirm::handle`
                // frees the slot on unwind, and the gate pass is released by its drop.
                let served = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| serve_connection(&handle, &conn, &gate)));
                if served.is_err() {
                    log(&handle.state::<Konak>().paths, "mcp pipe: a request handler panicked; its connection was dropped");
                }
            } else {
                std::thread::sleep(Duration::from_millis(100));
            }
            conn.disconnect();
        });
    }
}

/// The pipe could not be created (`Some`), or is created after that: logged, and the panel's
/// notice set to what failed.
fn note_pipe(rt: &Mutex<Runtime>, paths: &Paths, off: Option<&pipe::BindError>) {
    match off {
        Some(e) => log(paths, &format!("mcp pipe: {e}; the MCP write tools are off until Konak can create it")),
        None => log(paths, "mcp pipe: created; the MCP write tools are on"),
    }
    rt.lock().unwrap().mcp_pipe_off = off.map(pipe::BindError::kind);
}

/// One connection: handled, or `busy` past the cap; then the reply and its audit line. A client
/// that hangs up without sending anything (e.g. a program that only probes the pipe) made no
/// request, so it gets neither.
fn serve_connection(app: &AppHandle, conn: &pipe::Pipe, gate: &pipe::Gate) {
    let requester = conn.client_pid().and_then(requester_image);
    let mut sent = pipe::Sent::default();
    let (reply, id, linger) = match gate.enter() {
        Some(_pass) => match pipe_request(app, conn, requester.as_deref(), &mut sent) {
            Some((r, id)) => (r, id, Duration::from_secs(5)),
            None => return,
        },
        None => (reply(pipe::Outcome::Busy, "Konak is handling other requests; try again shortly"), None, Duration::from_secs(1)),
    };
    log(&app.state::<Konak>().paths, &pipe::audit_line(id.as_deref(), requester.as_deref(), &sent, &reply));
    if let Ok(line) = serde_json::to_vec(&reply) {
        let _ = conn.write_line(&line);
    }
    conn.linger(linger);
}

fn reply(outcome: pipe::Outcome, error: impl Into<String>) -> pipe::Reply {
    pipe::Reply::new(outcome, Some(error.into()))
}

/// One pipe request: read and parse it, then `confirm::handle` decides. Also returns the
/// confirmation id once the request got one, and fills `sent` for the audit line. `None` when the
/// client hung up without sending a byte.
fn pipe_request(app: &AppHandle, conn: &pipe::Pipe, requester: Option<&str>, sent: &mut pipe::Sent) -> Option<(pipe::Reply, Option<String>)> {
    use pipe::Outcome::Invalid;
    let line = match conn.read_line(pipe::MAX_REQUEST, Some(Instant::now() + pipe::REQUEST_TIMEOUT)) {
        Ok(l) => l,
        Err(pipe::ReadError::NothingSent) => return None,
        Err(pipe::ReadError::TooLarge) => return Some((reply(Invalid, "request too large"), None)),
        Err(pipe::ReadError::Timeout) => return Some((reply(Invalid, "no request received"), None)),
        Err(pipe::ReadError::Closed) => return Some((reply(Invalid, "connection closed"), None)),
    };
    *sent = pipe::sent(&line);
    let req = match pipe::parse(&line) {
        Ok(r) => r,
        Err(e) => return Some((reply(Invalid, e), None)),
    };
    let host = PipeHost { app, k: &app.state::<Konak>(), conn, requester };
    Some(confirm::handle(&host, &req, requester, Duration::from_secs(confirm::ANSWER_TIMEOUT_S)))
}

/// `confirm::Host` for a pipe request in the running Konak.
struct PipeHost<'a> {
    app: &'a AppHandle,
    k: &'a Konak,
    conn: &'a pipe::Pipe,
    requester: Option<&'a str>,
}

impl confirm::Host for PipeHost<'_> {
    fn validate(&self, req: &pipe::Request) -> Result<pipe::Action, String> {
        let p = &self.k.paths;
        // An update needs the run lock: refused at once while it is held, never queued.
        if req.op == pipe::Op::Update && backup::running() {
            return Err(format!("{}: a backup, restore or update is running; try again when it is done", held_reason(backup::running_op().as_deref())));
        }
        let revision = |id: &str| match records::load(p, id)? {
            records::Loaded::Known(r) => Ok(r.revision),
            records::Loaded::Newer { .. } => Err("record_newer".to_string()),
            records::Loaded::Legacy { .. } => Err("record_legacy".to_string()),
            records::Loaded::Missing => Err("update_no_record".to_string()),
        };
        let mut action = State::try_load(p).and_then(|s| pipe::validate(&s, req, &revision))?;
        // A backup: what it holds, refused here (no dialog) without a location or password, or for a
        // choice that names something that is not there.
        if action.op == pipe::Op::Backup {
            action.backup = Some(backup::choice(p, action.include.as_ref())?);
        }
        Ok(action)
    }

    fn disk_bytes(&self, id: &str) -> Option<u64> {
        update::state_bytes(&self.k.paths, id).ok().map(update::disk_needed)
    }

    fn backup_estimate(&self, choice: &confirm::BackupChoice) -> Option<u64> {
        Some(backup::estimate_bytes(&self.k.paths, choice))
    }

    fn busy(&self, a: &pipe::Action) -> Option<String> {
        busy_reason(a, &self.k.busy)
    }

    fn slot(&self) -> &Mutex<confirm::Slot> {
        &self.k.confirm
    }

    fn now(&self) -> u64 {
        installer::now()
    }

    fn connected(&self) -> bool {
        self.conn.connected()
    }

    fn shown(&self, payload: &confirm::Payload) {
        let update = payload.update.as_ref().map(|u| format!(", update {:?} -> {} accepting {:?}", u.from, u.to, u.accepted_breaking)).unwrap_or_default();
        let backup = payload.backup.as_ref().map(|b| format!(", backup apps={:?} libraries={:?} content={:?} from_settings={}", b.apps, b.libraries, b.content, b.from_settings)).unwrap_or_default();
        log(&self.k.paths, &format!("mcp request {}: {} {} (delete_data={}, name={:?}{update}{backup}) from {}", payload.id, payload.op, payload.app, payload.delete_data, payload.name, self.requester.unwrap_or("unknown")));
        call_attention(self.app, payload);
        let _ = self.app.emit("mcp-confirm", payload);
    }

    fn closed(&self, id: &str) {
        clear_attention(self.app);
        // `serve_connection`'s audit line is the denial's only line.
        let _ = self.app.emit("mcp-confirm-closed", serde_json::json!({ "id": id }));
    }

    fn paused(&self, until_unix: u64) {
        log(&self.k.paths, &format!("mcp requests: {} denials in {} minutes; every request is denied without a dialog until {until_unix}", confirm::PAUSE_AFTER_DENIALS, confirm::PAUSE_S / 60));
        let _ = self.app.emit("mcp-paused", paused_event(until_unix));
    }

    fn approved(&self, payload: &confirm::Payload) {
        // Logged now: the operation may run for minutes before the audit line is written.
        log(&self.k.paths, &format!("mcp request {}: approved", payload.id));
        clear_attention(self.app);
        // Lets the panel open the app's page before the operation starts.
        let _ = self.app.emit("mcp-approved", serde_json::json!({ "id": payload.id, "op": payload.op, "app": payload.app }));
    }

    fn run(&self, action: &pipe::Action) -> pipe::Reply {
        execute(self.app, action)
    }
}

/// The `mcp-paused` event: the pause's end, and the numbers the panel's text names.
fn paused_event(until_unix: u64) -> serde_json::Value {
    serde_json::json!({ "until_unix": until_unix, "count": confirm::PAUSE_AFTER_DENIALS, "minutes": confirm::PAUSE_S / 60 })
}

/// Why a pipe request's action cannot start now, before any dialog: a backup while the run guard is
/// held (a backup, restore or update runs; refused at once, never queued), any other op while its
/// app is in `busy`.
fn busy_reason(a: &pipe::Action, busy: &Mutex<HashSet<String>>) -> Option<String> {
    if a.op == pipe::Op::Backup {
        return backup::running().then(|| format!("{}: a backup, restore or update is running; try again when it is done", held_reason(backup::running_op().as_deref())));
    }
    busy.lock().unwrap().contains(&a.id).then(|| format!("{} has an operation in progress", a.id))
}

/// Makes a request that waits for an answer hard to miss. Showing and focusing the window is not
/// enough: Windows' foreground lock lets a background process (Konak, while the user works in the
/// AI client) take the foreground only in narrow cases, so the window is restored but stays behind
/// the client's (integration runs 5 and 6), and Tauri's `request_user_attention` did not visibly
/// flash in run 6. Hence two more signals, neither of which the foreground lock blocks:
/// - the taskbar button flashes (`FlashWindowEx`) until the window comes to the foreground, for a
///   user who is looking at the screen;
/// - a Windows notification names the action and the app, and stays in the notification centre,
///   for a user who looks elsewhere or whose taskbar is hidden.
fn call_attention(app: &AppHandle, payload: &confirm::Payload) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
        if let Ok(hwnd) = w.hwnd() {
            // Queued behind the calls above, on the thread that owns the window, so the flash
            // starts once the window has a taskbar button again.
            let hwnd = hwnd.0 as isize;
            let _ = app.run_on_main_thread(move || flash_taskbar(hwnd as _));
        }
    }
    use tauri_plugin_notification::NotificationExt;
    let (title, body) = attention_text(payload.op, &payload.app);
    if let Err(e) = app.notification().builder().title(title).body(body).show() {
        log(&app.state::<Konak>().paths, &format!("mcp request {}: notification not shown: {e}", payload.id));
    }
}

/// The PowerShell that removes Konak's toasts from the notification centre. The notification plugin
/// cannot remove a shown toast on Windows; Konak shows toasts only for MCP requests, so the whole
/// history of its app id goes.
fn clear_toasts_script(app_id: &str) -> String {
    let id: String = app_id.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')).collect();
    format!("[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] | Out-Null; [Windows.UI.Notifications.ToastNotificationManager]::History.Clear('{id}')")
}

/// Removes the request's toast once it ends (approved, denied, timed out), off the caller's thread.
fn clear_attention(app: &AppHandle) {
    let script = clear_toasts_script(&app.config().identifier);
    std::thread::spawn(move || {
        let _ = shell::run("powershell.exe", &["-NoProfile", "-NonInteractive", "-Command", &script]);
    });
}

/// The notification's title and body: the dialog's own title ("Install Jellyfin?") and intro.
fn attention_text(op: &str, app: &str) -> (String, String) {
    attention_text_in(op, app, ui_turkish())
}

/// `attention_text` in Turkish (`turkish`) or English.
fn attention_text_in(op: &str, app: &str, turkish: bool) -> (String, String) {
    let key = format!("apps.{app}.name");
    let name = Some(ui_text_in(&key, turkish)).filter(|n| *n != key).unwrap_or_else(|| app.to_string());
    (ui_text_in(&format!("panel.mcp.title.{op}"), turkish).replace("{app}", &name), ui_text_in("panel.mcp.notify", turkish))
}

/// Flashes the window's caption and taskbar button until the window comes to the foreground.
fn flash_taskbar(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{FlashWindowEx, FLASHWINFO, FLASHW_ALL, FLASHW_TIMERNOFG};
    let info = FLASHWINFO { cbSize: std::mem::size_of::<FLASHWINFO>() as u32, hwnd, dwFlags: FLASHW_ALL | FLASHW_TIMERNOFG, uCount: 0, dwTimeout: 0 };
    // SAFETY: a plain Win32 call with a struct of its own size; an invalid handle only fails it.
    unsafe { FlashWindowEx(&info) };
}

/// Who to name in the dialog. The pipe client is normally Konak's own `--mcp` process, which the AI
/// client (claude.exe, node.exe, ...) started, so that parent is named instead. Display only.
fn requester_image(pid: u32) -> Option<String> {
    let image = diag::process_image(pid)?;
    let own = std::env::current_exe().ok().and_then(|e| e.file_name().map(|f| f.to_os_string()));
    let is_konak = own.is_some_and(|own| std::path::Path::new(&image).file_name().is_some_and(|f| f.eq_ignore_ascii_case(&own)));
    if is_konak {
        if let Some(parent) = diag::parent_pid(pid).and_then(diag::process_image) {
            return Some(parent);
        }
    }
    Some(image)
}

/// Runs an approved action, which `confirm::handle` has just checked again, through the panel's
/// operation path and waits for its result.
fn execute(app: &AppHandle, action: &pipe::Action) -> pipe::Reply {
    use pipe::Outcome::{Busy, Done, Failed, Running};
    let k = app.state::<Konak>();
    // A backup's result names its own history entry; an app operation's names nothing.
    let waited = if action.op == pipe::Op::Backup {
        let (tx, rx) = mpsc::channel();
        // The run takes exactly the choice the dialog showed, not what the settings or the installed
        // apps have become since.
        let include = match action.backup.as_ref() {
            Some(approved) => backup::approved_include(&k.paths, approved).map(Some),
            // `PipeHost::validate` always resolves a backup's choice.
            None => Err("backup_changed".to_string()),
        };
        include.and_then(|include| start_backup(app.clone(), "mcp", include, Some(tx))).map(|()| rx.recv_timeout(OP_WAIT))
    } else {
        let (tx, rx) = mpsc::channel();
        start_action(app.clone(), action, tx).map(|()| rx.recv_timeout(OP_WAIT).map(|r| r.map(|()| None)))
    };
    let waited = match waited {
        Ok(w) => w,
        Err(e) => {
            return match e.as_str() {
                "busy" => reply(Busy, format!("{} has an operation in progress", action.id)),
                "backup_running" | "restore_running" | "update_running" | "backup_housekeeping" | "forget_running" | "konak_update_running" => reply(Busy, format!("{e}: a backup, restore or update is running; nothing was done")),
                _ => reply(Failed, e),
            }
        }
    };
    match waited {
        Ok(Ok(backup)) => pipe::Reply { backup, ..pipe::Reply::new(Done, None) },
        Ok(Err(e)) => reply(Failed, failure_redactor(&k.paths).apply(&e)),
        Err(mpsc::RecvTimeoutError::Timeout) => pipe::Reply::new(Running, None),
        Err(mpsc::RecvTimeoutError::Disconnected) => reply(Failed, "the operation ended without a result"),
    }
}

/// The redactor for failure texts that leave Konak (MCP replies, update events). Secret values are
/// read only from a running distro, as the MCP server does.
fn failure_redactor(paths: &Paths) -> redact::Redactor {
    if diag::distro(paths).may_be_running() {
        redact::Redactor::load(paths)
    } else {
        redact::Redactor::new(vec![])
    }
}

/// Starts an approved action with the same `apps` calls the panel commands make.
fn start_action(app: AppHandle, a: &pipe::Action, done: mpsc::Sender<Result<(), String>>) -> Result<(), String> {
    let (id, id2, op, done) = (a.id.clone(), a.id.clone(), a.op.as_str(), Some(done));
    match a.op {
        pipe::Op::Install => spawn_op_notify(app, id, op, done, move |p| {
            apps::memory_allows(p, &id2)?;
            apps::install(p, &id2, &apps::InstallChoices::default()).map(|_| ())
        }),
        pipe::Op::Remove => {
            let work = remove_op(&app, id2, a.delete_data);
            spawn_op_notify(app, id, op, done, work)
        }
        pipe::Op::Rename => {
            let name = a.name.clone().ok_or("rename needs a name")?;
            spawn_op_notify(app, id, op, done, move |p| apps::rename(p, &id2, &name))
        }
        pipe::Op::Claim => spawn_op_notify(app, id, op, done, move |p| apps::claim(p, &id2)),
        pipe::Op::Restart => spawn_op_notify(app, id, op, done, move |p| apps::restart(p, &id2)),
        pipe::Op::Stop => spawn_op_notify(app, id, op, done, move |p| apps::stop(p, &id2)),
        pipe::Op::Start => spawn_op_notify(app, id, op, done, move |p| apps::start(p, &id2)),
        pipe::Op::Update => {
            let plan = a.update.clone().ok_or("update needs a plan")?;
            let req = plan.request(&id2);
            spawn_update_op(app, id, "update", done, move |p, h, t, g| update::run(p, h, t, g, &req).map(|_| ()))
        }
        // `execute` starts a backup itself (`start_backup`), whose result carries its history entry.
        pipe::Op::Backup => Err("a backup does not start here".into()),
    }
}

/// The MCP write request awaiting an answer, for a window that missed the `mcp-confirm` event.
#[tauri::command]
fn mcp_pending(k: tauri::State<Konak>) -> Option<confirm::Payload> {
    confirm::lock(&k.confirm).current(installer::now())
}

/// The user's answer to MCP write request `id`. Only the current request's id is accepted.
#[tauri::command]
fn mcp_answer(k: tauri::State<Konak>, id: String, approve: bool, ticked: Option<Vec<u32>>) -> Result<(), String> {
    confirm::lock(&k.confirm).answer(&id, approve, &ticked.unwrap_or_default(), installer::now())
}

#[tauri::command]
async fn app_logs(app: AppHandle, id: String, lines: Option<u32>) -> Result<String, String> {
    blocking(app, move |p| apps::logs(p, &id, lines.unwrap_or(200))).await?
}

/// Distro, memory, disk and network facts for the panel's "This PC" view. Read-only; never starts
/// the distro (memory and disk are null while it is stopped).
#[tauri::command]
async fn host_info(app: AppHandle) -> Result<serde_json::Value, String> {
    let category = app.state::<Konak>().rt.lock().unwrap().preflight.as_ref().map(|p| p.network_category.clone());
    blocking(app, move |p| diag::host_info(p, category)).await
}

/// The MCP `diagnose` checks, redacted the same way. Never fixes anything or starts the distro.
#[tauri::command]
async fn diagnose(app: AppHandle) -> Result<Vec<diag::Check>, String> {
    blocking(app, |p| diag::redacted_checks(p, diag::gather(p), shell::STATUS_LIMIT)).await
}

#[derive(Serialize)]
struct CaInfo {
    path: String,
    fingerprint: String,
}

#[tauri::command]
async fn ca_info(app: AppHandle) -> Result<CaInfo, String> {
    blocking(app, |p| {
        ca::ensure(p)?;
        Ok(CaInfo { path: p.ca_cert().to_string_lossy().to_string(), fingerprint: ca::fingerprint(p)? })
    })
    .await?
}

/// Windows shows its own confirmation dialog for this; the call returns when the user answers.
#[tauri::command]
async fn trust_ca_on_this_pc(app: AppHandle) -> Result<(), String> {
    blocking(app, |p| {
        ca::ensure(p).and_then(|_| ca::trust_on_this_pc(p))?;
        // A root whose key was lost leaves the trusted roots too (Windows asks for each).
        if let Err(e) = ca::untrust_retired(p) {
            log(p, &format!("ca: an earlier root stays trusted on this PC: {e}"));
        }
        Ok(())
    })
    .await?
}

// ---- Settings and backup -----------------------------------------------------------------------

#[tauri::command]
async fn get_settings(app: AppHandle) -> Result<settings::Settings, String> {
    blocking(app, settings::load).await
}

/// Validated; errors are `errors.*` locale keys (`settings_time`, ...). A new Language also changes
/// the text outside the webview: the tray menu and the konak.local page are written again in it.
#[tauri::command]
async fn save_settings(app: AppHandle, settings: settings::Settings) -> Result<settings::Settings, String> {
    let saved = blocking(app.clone(), move |p| settings::save(p, &settings)).await??;
    set_ui_language(&saved.language);
    app.state::<Konak>().sup.rewrite_home_page();
    if let Some(tray) = app.tray_by_id(TRAY_ID) {
        if let Err(e) = tray_menu(&app).and_then(|m| tray.set_menu(Some(m))) {
            log(&app.state::<Konak>().paths, &format!("tray: cannot rebuild the menu: {e}"));
        }
    }
    Ok(saved)
}

const TRAY_ID: &str = "konak";

/// The tray menu, in the current language of text outside the webview.
fn tray_menu(app: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let open = MenuItem::with_id(app, "open", ui_text("tray.open"), true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", ui_text("tray.quit"), true, None::<&str>)?;
    Menu::with_items(app, &[&open, &quit])
}

/// `current` is required once a password is set. The password is never logged or returned; it is
/// kept as a secret (wiped when dropped) from the command's first step.
#[tauri::command]
async fn set_backup_password(app: AppHandle, current: Option<String>, new: String) -> Result<(), String> {
    let (current, new) = (current.map(age::secrecy::SecretString::from), age::secrecy::SecretString::from(new));
    blocking(app, move |p| {
        use age::secrecy::ExposeSecret;
        let r = settings::set_password(p, current.as_ref().map(|c| c.expose_secret()), new.expose_secret());
        log(p, &format!("backup password {}", if r.is_ok() { "set" } else { "not changed" }));
        r
    })
    .await?
}

/// `backup::Host` for the running Konak: `backup-progress` events, and the panel's busy set (op
/// `backup`, reported through `app-progress` like any app operation).
/// It also keeps the run's final state (`done`/`partial`: `Ok`; `failed`/`cancelled`: the code the
/// progress carries) for `start_backup`'s `done` sender.
struct BackupHost(AppHandle, std::sync::Mutex<Option<Result<(), String>>>);

impl backup::Host for BackupHost {
    fn progress(&self, p: &backup::Progress) {
        if matches!(p.state, "done" | "partial" | "failed" | "cancelled") {
            *self.1.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(backup::outcome(Some(p.state), p.error.as_deref()));
        }
        let _ = self.0.emit("backup-progress", p);
    }
    fn try_busy(&self, id: &str) -> bool {
        let k = self.0.state::<Konak>();
        if !k.busy.lock().unwrap().insert(id.to_string()) {
            return false;
        }
        let _ = self.0.emit("app-progress", AppProgress { id: id.to_string(), op: "backup", state: "running", error: None });
        true
    }
    fn release(&self, id: &str, result: &Result<(), String>) {
        let k = self.0.state::<Konak>();
        k.busy.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(id);
        let (state, error) = match result {
            Ok(()) => ("done", None),
            Err(e) => ("failed", Some(redact::Redactor::new(vec![]).apply(e))),
        };
        let _ = self.0.emit("app-progress", AppProgress { id: id.to_string(), op: "backup", state, error });
    }
}

/// Starts a backup on its own thread; `why` is for the log (`manual`, `scheduled`). A scheduled
/// run marks its slot as done only here, once it has passed the checks and holds the run guard.
/// `include` is this run's own choice of what to hold (`None`: the settings' choice; `backup::check_include`
/// refuses a bad one before anything starts). `done`, when given, gets the run's final state: `Ok`
/// for `done` or `partial`, with the history entry of the file this run wrote (`backup::run_summary`),
/// `Err(code)` for a failed or cancelled run (or `backup_failed` if it panics).
fn start_backup(app: AppHandle, why: &'static str, include: Option<settings::Include>, done: Option<std::sync::mpsc::Sender<Result<Option<backup::RunSummary>, String>>>) -> Result<(), String> {
    // App folders must be on the btrfs store; nothing runs before `storage.sh ensure` succeeded.
    installer::storage_ready(&app.state::<Konak>().paths)?;
    let paths = app.state::<Konak>().paths.clone();
    backup::precheck(&paths)?;
    if let Some(i) = &include {
        backup::check_include(&paths, i)?;
    }
    let guard = backup::Guard::acquire("backup").map_err(|_| backup::busy_code())?;
    let scheduled = why == "scheduled";
    if scheduled {
        backup::consume_slot(&paths);
    }
    log(&paths, &format!("backup ({why}) starting"));
    std::thread::spawn(move || {
        let _awake = backup::KeepAwake::new();
        let k = app.state::<Konak>();
        let host = BackupHost(app.clone(), std::sync::Mutex::new(None));
        let apps = backup::DistroApps(&k.paths);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| backup::run(&k.paths, &host, &apps, &guard, backup_format::SCRYPT_LOG_N, scheduled, include.as_ref())));
        let mut outcome = host.1.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take().unwrap_or_else(|| backup::outcome(None, None));
        if r.is_err() {
            outcome = Err("backup_failed".into());
            // The app being archived, if any, is started again and released, as at the next start.
            log(&k.paths, "backup: the run panicked");
            if let Some(id) = backup::recover(&k.paths, &apps) {
                backup::Host::release(&host,&id, &Err("internal error".into()));
            }
            let _ = app.emit("backup-progress", backup::Progress { state: "failed", step: "prepare", app: None, done_bytes: None, total_bytes: None, error: Some("backup_failed".into()), detail: Some("internal error".into()), skipped: None, notes: None });
        }
        drop(guard);
        if let Some(done) = done {
            let file = match &r {
                Ok(Ok(file)) => Some(file.clone()),
                _ => None,
            };
            let _ = done.send(outcome.map(|()| file.and_then(|f| backup::run_summary(&k.paths, &f))));
        }
    });
    Ok(())
}

/// Asks the running backup to stop; it ends with a `backup-progress` event of state `cancelled`.
/// `backup_not_running` when no backup runs.
#[tauri::command]
fn cancel_backup() -> Result<(), String> {
    backup::cancel("backup")
}

/// Asks the running restore to stop; it ends with a `restore-progress` event of state `cancelled`
/// (`done` when everything was restored already). `restore_not_running` when no restore runs.
#[tauri::command]
fn cancel_restore() -> Result<(), String> {
    backup::cancel("restore")
}

/// What runs now, for the panel after a reload and for the tray's Quit.
#[derive(Serialize)]
struct RunStatus {
    /// `backup`, `restore`, `update` (an update or an Undo), `recover` (the startup recovery of an
    /// unfinished run), or null.
    running: Option<String>,
}

#[tauri::command]
fn backup_status() -> RunStatus {
    RunStatus { running: backup::running_op() }
}

/// The newest run the schedule started (null when none did), for a failed-backup notice.
#[tauri::command]
async fn last_scheduled_backup(app: AppHandle) -> Result<Option<backup::ScheduledRun>, String> {
    blocking(app, backup::last_scheduled).await
}

/// What Konak's start did to a restore its end cut off (null when nothing), for the panel's notice:
/// the app rolled back, or completed without its install record saved.
#[tauri::command]
async fn restore_notice(app: AppHandle) -> Result<Option<restore::RestoreNotice>, String> {
    blocking(app, restore::restore_notice).await
}

/// The user dismissed the restore notice.
#[tauri::command]
async fn dismiss_restore_notice(app: AppHandle) -> Result<(), String> {
    blocking(app, restore::clear_restore_notice).await
}

/// The tray's Quit: refused, with a dialog of Konak's own, while a backup, restore or startup
/// recovery runs, because quitting would cut it and leave an app stopped or half restored until
/// the next start. Returns whether Konak may quit.
fn quit_allowed(app: &AppHandle) -> bool {
    let Some(op) = backup::running_op() else { return true };
    use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
    app.dialog().message(ui_text(quit_refused_key(&op))).title("Konak").kind(MessageDialogKind::Warning).show(|_| {});
    false
}

/// The tray's text for a Quit refused while `op` runs.
fn quit_refused_key(op: &str) -> &'static str {
    match op {
        "backup" => "tray.quit_refused_backup",
        "update" => "tray.quit_refused_update",
        "forget" => "tray.quit_refused_forget",
        "konak-update" => "tray.quit_refused_konak_update",
        backup::RECOVER_OP => "tray.quit_refused_recover",
        _ => "tray.quit_refused_restore",
    }
}

/// Why the run lock refuses, after `op` (`backup::running_op`) took it.
fn held_reason(op: Option<&str>) -> String {
    backup::busy_code_for(op).into()
}

// ---- Konak's own updates -------------------------------------------------------------------------

/// Why Konak may not install its own update now (`konak_update::refusal`), from this process's state.
fn konak_update_refusal(k: &Konak) -> Option<String> {
    let own_work = konak_update::is_starting() || {
        let rt = k.rt.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        rt.running || rt.repairing
    };
    let held = backup::running_op().map(|op| held_reason(Some(&op)));
    let apps_busy = !k.busy.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_empty();
    konak_update::refusal(State::load(&k.paths).done, own_work, held, apps_busy)
}

/// The updater, with a time limit on each request: a stalled transfer must not hold the run
/// guard (and refuse backups and Quit) for good.
fn konak_updater(app: &AppHandle, limit: Duration, before_exit: Option<Box<dyn Fn() + Send + Sync>>) -> Result<tauri_plugin_updater::Updater, String> {
    use tauri_plugin_updater::UpdaterExt;
    let b = app.updater_builder().timeout(limit);
    let b = match before_exit {
        Some(f) => b.on_before_exit(f),
        None => b,
    };
    b.build().map_err(|e| e.to_string())
}

/// The update endpoint from `tauri.conf.json` (`plugins.updater.endpoints`, one URL).
fn konak_update_endpoint(app: &AppHandle) -> Option<tauri::Url> {
    let endpoints = app.config().plugins.0.get("updater")?.get("endpoints")?.as_array()?.clone();
    endpoints.first()?.as_str().and_then(|s| tauri::Url::parse(s).ok())
}

/// Asks the update server for a newer Konak and records the answer; emitted as `konak-update`.
/// A failed check (offline, server down) is logged and kept as an error code for the panel.
async fn konak_update_check_now(app: &AppHandle) -> konak_update::Status {
    let found = match konak_updater(app, Duration::from_secs(60), None) {
        Ok(u) => u.check().await.map_err(|e| e.to_string()),
        Err(e) => Err(e),
    };
    let status = match found {
        Ok(update) => konak_update::update_status(|s| {
            s.checked_at = Some(installer::now());
            s.error = None;
            s.offer = update.map(|u| konak_update::Offer { version: u.version, notes: u.body });
        }),
        Err(e) => {
            log(&app.state::<Konak>().paths, &format!("Konak update check failed: {e}"));
            konak_update::update_status(|s| s.error = Some("konak_update_check".into()))
        }
    };
    let _ = app.emit("konak-update", &status);
    status
}

/// Downloads and installs the newer Konak, only when it is still `accepted` (the version the user
/// saw, or the one the night check found). The apps restart with Konak: its exit ends the distro's
/// keepalive, so WSL stops the distro, and the next start brings the apps back. Refused while
/// Konak starts, sets up or repairs, or an operation runs; holds the run guard while it downloads,
/// so no backup, restore or app update starts meanwhile, and checks the app operations again right
/// before the installer starts. On success the updater starts the installer and exits Konak (after
/// stopping Caddy, mDNS and the keepalive), so this returns only an error; when the installer did
/// not start, the services come back. `manual`: clicked in the window, which the new Konak shows
/// again.
async fn konak_update_install_now(app: AppHandle, accepted: String, manual: bool) -> Result<(), String> {
    let k = app.state::<Konak>();
    if let Some(code) = konak_update_refusal(&k) {
        return Err(code);
    }
    if konak_update::elevated() {
        return Err("konak_update_elevated".into());
    }
    let _guard = backup::Guard::acquire("konak-update").map_err(|_| held_reason(backup::running_op().as_deref()))?;
    let _ = app.emit("konak-update", &konak_update::update_status(|s| {
        s.installing = true;
        s.error = None;
    }));
    let paths = k.paths.clone();
    let failed = |code: &str, e: String| {
        log(&paths, &format!("Konak update failed ({code}): {e}"));
        code.to_string()
    };
    let result = async {
        let sup = k.sup.clone();
        // A whole download; the installer is about 20 MB.
        let updater = konak_updater(&app, Duration::from_secs(20 * 60), Some(Box::new(move || sup.stop_all()))).map_err(|e| failed("konak_update_check", e))?;
        let update = updater.check().await.map_err(|e| failed("konak_update_check", e.to_string()))?.ok_or_else(|| "konak_update_none".to_string())?;
        if update.version != accepted {
            return Err("konak_update_changed".to_string());
        }
        if !konak_update_endpoint(&app).is_some_and(|ep| konak_update::download_allowed(&ep, &update.download_url)) {
            return Err(failed("konak_update_download", format!("download from {} refused", update.download_url)));
        }
        let bytes = update.download(|_, _| {}, || {}).await.map_err(|e| failed(konak_update::download_error_code(&e), e.to_string()))?;
        // The app operations do not take the run guard: one started during the download refuses
        // the install, and holding the busy set's lock keeps any from starting until Konak exits.
        let busy = k.busy.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !busy.is_empty() {
            return Err("konak_update_apps_busy".to_string());
        }
        let show = paths.home.join(konak_update::SHOW_AFTER_UPDATE);
        if manual {
            let _ = std::fs::write(&show, b"");
        }
        log(&paths, &format!("Konak update: installing {} over {}", update.version, update.current_version));
        let r = update.install(bytes).map_err(|e| failed("konak_update_install", e.to_string()));
        // Still here: the installer did not start, and the hook may have stopped the services.
        let _ = std::fs::remove_file(&show);
        k.sup.start();
        r
    }
    .await;
    let code = result.err().unwrap_or_else(|| "konak_update_install".into());
    let _ = app.emit("konak-update", &konak_update::update_status(|s| {
        s.installing = false;
        match code.as_str() {
            // No newer version any more (the release was withdrawn): nothing to offer, nothing failed.
            "konak_update_none" => s.offer = None,
            // Another version than the one accepted: the card shows the new one, for a new click.
            "konak_update_changed" => s.offer = None,
            _ => s.error = Some(code.clone()),
        }
    }));
    if code == "konak_update_changed" {
        konak_update_check_now(&app).await;
    }
    Err(code)
}

/// Checks two minutes after start and once a day (an hour after a failed check); with "Update
/// Konak automatically" on, installs a found update in the night window when nothing runs. Checks
/// wait for Konak's own setup to finish, and stop while "Check for Konak updates" is off.
fn konak_update_loop(app: AppHandle) {
    std::thread::sleep(Duration::from_secs(120));
    konak_update::remove_old_installers(&std::env::temp_dir(), std::time::SystemTime::now());
    let mut last_try = None;
    loop {
        let k = app.state::<Konak>();
        let now = installer::now();
        let settings = settings::load(&k.paths);
        if settings.konak_update_check && State::load(&k.paths).done && konak_update::check_due(last_try, now) {
            let s = tauri::async_runtime::block_on(konak_update_check_now(&app));
            last_try = Some(konak_update::next_last_try(now, s.error.is_none()));
        }
        let s = konak_update::status();
        let hour = backup::local_of(now).map(|t| t.hour()).unwrap_or(12);
        let offer = s.offer.as_ref().map(|o| o.version.clone());
        if konak_update::auto_install_due(settings.konak_auto_update, offer.is_some(), hour) && !s.installing && s.error.is_none() && konak_update_refusal(&k).is_none() {
            log(&k.paths, "Konak update: automatic install in the night window");
            // Returns only on failure, which is logged and shown; it is not tried again before the next check.
            let _ = tauri::async_runtime::block_on(konak_update_install_now(app.clone(), offer.unwrap_or_default(), false));
        }
        std::thread::sleep(Duration::from_secs(600));
    }
}

/// The licence notices the installer ships beside konak.exe (Settings › "Licences" shows it in Explorer).
#[tauri::command]
fn notices_path(app: AppHandle) -> Result<String, String> {
    let path = app.path().resource_dir().map_err(|e| e.to_string())?.join("THIRD-PARTY-NOTICES.txt");
    Ok(path.to_string_lossy().into_owned())
}

/// The Updates page's Konak card.
#[tauri::command]
fn konak_update_status() -> konak_update::Status {
    konak_update::status()
}

/// "Check now" on the Updates page.
#[tauri::command]
async fn konak_update_check(app: AppHandle) -> konak_update::Status {
    konak_update_check_now(&app).await
}

/// "Install now" on the Updates page, for the `version` the card showed; returns only when it
/// failed (Konak exits on success).
#[tauri::command]
async fn konak_update_install(app: AppHandle, version: String) -> Result<(), String> {
    konak_update_install_now(app, version, true).await
}

// ---- Updates -----------------------------------------------------------------------------------

/// Every installed app's update state, with the estimate of its whole chain.
#[tauri::command]
async fn pending_updates(app: AppHandle) -> Result<Vec<updates::PendingApp>, String> {
    let sup = app.state::<Konak>().sup.clone();
    blocking(app, move |p| {
        // The state is measured only in a running distro (`wsl -l --running` never starts it).
        updates::pending_apps(p, &|id| sup.route_paused(id), &|| diag::distro(p).running, &|id| update::state_bytes(p, id).ok())
    })
    .await
}

/// Progress of an update or an Undo, emitted as `update-progress`: `step` is the engine's (`check`,
/// `pull`, `snapshot`, `render:<rev>`, `rollback`, ...), `state` running, done or failed.
#[derive(Serialize, Clone)]
struct UpdateProgress {
    id: String,
    step: String,
    state: &'static str,
    error: Option<String>,
}

struct ProgressHost(AppHandle);

impl update::UpdateHost for ProgressHost {
    fn step(&self, id: &str, step: &str) {
        let _ = self.0.emit("update-progress", UpdateProgress { id: id.to_string(), step: step.to_string(), state: "running", error: None });
    }
}

/// Runs an update or an Undo as an app operation (`op` `update` or `undo`): under the run lock (a
/// held lock refuses at once, with its holder's reason) and with the app busy (refused at once
/// when another operation holds it). The last `update-progress` event says done or failed.
fn spawn_update_op(
    app: AppHandle,
    id: String,
    op: &'static str,
    done: Option<mpsc::Sender<Result<(), String>>>,
    work: impl FnOnce(&Paths, &dyn update::UpdateHost, &dyn update::UpdateTarget, &backup::Guard) -> Result<(), update::Failed> + Send + 'static,
) -> Result<(), String> {
    // App folders must be on the btrfs store; nothing runs before `storage.sh ensure` succeeded.
    installer::storage_ready(&app.state::<Konak>().paths)?;
    let guard = backup::Guard::acquire("update").map_err(|_| held_reason(backup::running_op().as_deref()).to_string())?;
    let handle = app.clone();
    let id2 = id.clone();
    spawn_op_notify(app, id, op, done, move |p| {
        let _awake = backup::KeepAwake::new();
        let k = handle.state::<Konak>();
        let target = update::DistroUpdateTarget(p, k.sup.clone());
        let host = ProgressHost(handle.clone());
        let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(p, &host, &target, &guard))) {
            Ok(r) => r,
            Err(_) => {
                // The app goes back to its copy, or is finished, as at the next start.
                log(p, &format!("{op} {id2}: the run panicked"));
                update::recover(p, &update::Quiet, &target);
                Err(update::Failed { step: "recover", reason: "internal error".into(), note: None })
            }
        };
        let (state, step, error) = match &result {
            Ok(()) => ("done", "done", None),
            Err(f) => ("failed", f.step, Some(f.text(|r| failure_redactor(p).apply(r)))),
        };
        let _ = handle.emit("update-progress", UpdateProgress { id: id2.clone(), step: step.into(), state, error: error.clone() });
        // The same redacted text goes to `app-progress`, the log and the MCP reply.
        result.map_err(|_| error.unwrap_or_default())
    })
}

/// Updates an app to revision `to` along its chain; `accepted_breaking` names each breaking step the
/// user ticked, `expected_from` the revision the chain the user confirmed starts from (the first
/// step's `from` in `pending_updates`; `update_changed` when the app is no longer there). Progress
/// arrives as `update-progress` events.
#[tauri::command]
fn update_app(app: AppHandle, id: String, to: u32, accepted_breaking: Vec<u32>, expected_from: Option<u32>) -> Result<(), String> {
    let req = update::UpdateRequest { id: id.clone(), to, accepted_breaking, expected_from };
    spawn_update_op(app, id, "update", None, move |p, h, t, g| update::run(p, h, t, g, &req).map(|_| ()))
}

/// Puts an app back as it was before its last update (within `update::UNDO_DAYS`). Progress
/// arrives as `update-progress` events.
#[tauri::command]
fn undo_update(app: AppHandle, id: String) -> Result<(), String> {
    let id2 = id.clone();
    spawn_update_op(app, id, "undo", None, move |p, h, t, g| update::undo(p, h, t, g, &id2))
}

/// Starts a backup; progress arrives as `backup-progress` events.
#[tauri::command]
fn backup_now(app: AppHandle) -> Result<(), String> {
    start_backup(app, "manual", None, None)
}

#[tauri::command]
async fn list_backups(app: AppHandle) -> Result<Vec<backup::BackupEntry>, String> {
    blocking(app, backup::list).await
}

/// The manifest of a backup file; an empty `password` uses the stored one.
#[tauri::command]
async fn inspect_backup(app: AppHandle, path: String, password: String) -> Result<backup::Inspected, String> {
    let password = age::secrecy::SecretString::from(password);
    blocking(app, move |p| backup::inspect(p, &path, &password)).await?
}

/// `restore::Host` for the running Konak: `restore-progress` events, the busy set (op `restore`,
/// through `app-progress`), and the supervisor. Remembers the apps it holds, so a run that panics
/// releases them.
struct RestoreHost {
    app: AppHandle,
    held: Mutex<Vec<String>>,
}

impl restore::Host for RestoreHost {
    fn progress(&self, p: &restore::Progress) {
        let _ = self.app.emit("restore-progress", p);
    }
    fn try_busy(&self, id: &str) -> bool {
        let k = self.app.state::<Konak>();
        if !k.busy.lock().unwrap().insert(id.to_string()) {
            return false;
        }
        self.held.lock().unwrap().push(id.to_string());
        let _ = self.app.emit("app-progress", AppProgress { id: id.to_string(), op: "restore", state: "running", error: None });
        true
    }
    fn release(&self, id: &str, result: &Result<(), String>) {
        let k = self.app.state::<Konak>();
        k.busy.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(id);
        self.held.lock().unwrap_or_else(std::sync::PoisonError::into_inner).retain(|h| h != id);
        let (state, error) = match result {
            Ok(()) => ("done", None),
            Err(e) => ("failed", Some(redact::Redactor::new(vec![]).apply(e))),
        };
        let _ = self.app.emit("app-progress", AppProgress { id: id.to_string(), op: "restore", state, error });
    }
    fn apps_changed(&self) {
        self.app.state::<Konak>().sup.tick();
    }
    fn ca_changed(&self) {
        self.app.state::<Konak>().sup.restart_web();
    }
    fn cancelled(&self) -> bool {
        backup::cancelled()
    }
}

/// What each user-file choice of the backup settings would add to a backup now (sizes of the
/// libraries and of each installed app's content folders).
#[tauri::command]
async fn user_file_sizes(app: AppHandle) -> Result<backup::UserFileSizes, String> {
    blocking(app, backup::user_file_sizes).await
}

/// Starts a restore; progress arrives as `restore-progress` events, the last one with a summary.
/// An empty `password` uses the stored one. `libraries` and `content` (app ids): the user files to
/// restore, merged unless named in `replace_libraries` / `replace_content`. `ca` (default false):
/// also restore the backup's root CA, only on a Konak with no apps. `content_folders` (app ->
/// content variable -> Windows folder): where an app new to this PC gets its user files
/// (`restore::Request::content_folders`).
#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn restore_backup(
    app: AppHandle,
    path: String,
    password: String,
    apps: Vec<String>,
    replace: Vec<String>,
    libraries: Vec<String>,
    content: Vec<String>,
    replace_libraries: Vec<String>,
    replace_content: Vec<String>,
    ca: Option<bool>,
    content_folders: Option<std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>>,
) -> Result<(), String> {
    let req = restore::Request { path, password: password.into(), apps, replace, libraries, content, replace_libraries, replace_content, ca: ca.unwrap_or(false), content_folders: content_folders.unwrap_or_default() };
    // Off the UI thread: the share check resolves a name, and the storage check may set the store up.
    tauri::async_runtime::spawn_blocking(move || {
        // App folders must be on the btrfs store; nothing runs before `storage.sh ensure` succeeded.
        installer::storage_ready(&app.state::<Konak>().paths)?;
        let paths = app.state::<Konak>().paths.clone();
        restore::precheck(&paths, &req)?;
        let guard = backup::Guard::acquire("restore").map_err(|_| held_reason(backup::running_op().as_deref()))?;
        log(&paths, &format!("restore of {} starting", req.path));
        std::thread::spawn(move || {
            let _awake = backup::KeepAwake::new();
            let _hold = hold_shutdown(&app, "tray.shutdown_restore");
            let k = app.state::<Konak>();
            let host = RestoreHost { app: app.clone(), held: Mutex::new(vec![]) };
            let target = restore::DistroTarget(&k.paths);
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| restore::run(&k.paths, &host, &target, &guard, &req)));
            if r.is_err() {
                log(&k.paths, "restore: the run panicked");
                // The app whose turn was cut short goes back to its previous data, as at the next
                // start; the failed run's own message says it, so no notice.
                restore::recover_after_panic(&k.paths, &target);
                let held = host.held.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
                for id in held {
                    restore::Host::release(&host, &id, &Err("internal error".into()));
                }
                let _ = app.emit("restore-progress", restore::Progress { state: "failed", step: "restore_done", app: None, done_bytes: None, total_bytes: None, error: Some("backup_restore_failed".into()), detail: Some("internal error".into()), summary: None });
            }
            k.sup.tick();
            drop(guard);
        });
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Holds a logoff or shutdown while the returned value lives, with the reason `key` (a `ui_text` key)
/// shown on the Konak window; the reason is set and cleared on the window's thread.
fn hold_shutdown(app: &AppHandle, key: &str) -> shutdown::Hold {
    let hwnd = app.get_webview_window("main").and_then(|w| w.hwnd().ok()).map(|h| h.0 as isize);
    let (app, reason) = (app.clone(), ui_text(key));
    shutdown::Hold::new(move |on| {
        let Some(hwnd) = hwnd else { return };
        let reason = on.then(|| reason.clone());
        let _ = app.run_on_main_thread(move || shutdown::reason_on_window(hwnd, reason.as_deref()));
    })
}

/// The apps an unfinished backup or restore left behind, with the op the panel shows while the
/// startup recovery works on them: `start` (a backup's app is started again) or `restore` (a
/// restore's app is rolled back or committed). Reads the `app` field of `restore-inflight.json`
/// (`restore.rs`).
fn recovery_apps(paths: &Paths) -> Vec<(String, &'static str)> {
    let restore_app = std::fs::read(paths.home.join("restore-inflight.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| v["app"].as_str().map(String::from));
    let mut out: Vec<(String, &'static str)> = backup::inflight_app(paths).into_iter().map(|id| (id, "start")).collect();
    out.extend(restore_app.filter(|id| !out.iter().any(|(o, _)| o == id)).map(|id| (id, "restore")));
    out.extend(update::inflight_app(paths).filter(|id| !out.iter().any(|(o, _)| o == id)).map(|id| (id, "update")));
    out
}

/// Whether a backup, a restore or an update did not finish (its record is still there).
fn has_unfinished_run(paths: &Paths) -> bool {
    ["backup-inflight.json", "restore-inflight.json", "update-inflight.json"].iter().any(|f| paths.home.join(f).exists())
}

/// The apps held busy, sorted, each with what the panel shows for it after a reload (when it missed
/// the `app-progress` event that started the hold): `recover` while the startup recovery holds the
/// run guard, else `busy`.
fn busy_list(busy: &Mutex<HashSet<String>>, recovering: bool) -> Vec<(String, &'static str)> {
    let mut ids: Vec<String> = busy.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().cloned().collect();
    ids.sort();
    ids.into_iter().map(|id| (id, if recovering { "recover" } else { "busy" })).collect()
}

/// `busy_list` for the panel.
#[tauri::command]
fn busy_apps(app: AppHandle) -> Vec<(String, &'static str)> {
    busy_list(&app.state::<Konak>().busy, backup::recovering())
}

/// Marks `ids` busy; returns those it marked (an id already busy is left to its holder).
fn hold_busy(busy: &Mutex<HashSet<String>>, ids: &[(String, &'static str)]) -> Vec<(String, &'static str)> {
    let mut set = busy.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    ids.iter().filter(|(id, _)| set.insert(id.clone())).cloned().collect()
}

/// The startup order: leftover processes stopped, then the app storage checked (nothing else
/// starts when that fails), then the web stack started (the LAN reaches the apps at once), then the
/// recovery of an unfinished backup or restore, which can take minutes.
fn startup_sequence(stop_leftovers: impl FnOnce(), ensure_storage: impl FnOnce() -> Result<(), String>, start_services: impl FnOnce(), recover: impl FnOnce()) -> Result<(), String> {
    stop_leftovers();
    ensure_storage()?;
    start_services();
    recover();
    Ok(())
}

/// At start of a set-up Konak: Caddy, mDNS and the keepalive first, then the recovery of an
/// unfinished backup or restore, under the run guard (no backup or restore can start meanwhile)
/// and with the apps it touches held busy (no panel, MCP or re-render operation on them). The
/// guard and the busy entries are taken here, before the window and the MCP pipe can ask for
/// anything.
/// `pending` (the startup's own call) is held by the thread until it ends.
fn start_services_and_recover(app: AppHandle, sup: Arc<Supervisor>, retry: bool, pending: Option<installer::PendingEnsure>) {
    let k = app.state::<Konak>();
    let paths = k.paths.clone();
    // Only with something to recover: otherwise Quit and "Back up now" would be refused meanwhile
    // (the same for the record and copy upkeep below).
    let guard = if has_unfinished_run(&paths) { backup::Guard::acquire(backup::RECOVER_OP).ok() } else { None };
    let held = if guard.is_some() { hold_busy(&k.busy, &recovery_apps(&paths)) } else { vec![] };
    // Before the thread, so a Konak update never sees the start sequence as finished early.
    let starting = konak_update::starting();
    std::thread::spawn(move || {
        let _pending = pending;
        let _starting = starting;
        let k = app.state::<Konak>();
        for (id, op) in &held {
            let _ = app.emit("app-progress", AppProgress { id: id.clone(), op, state: "running", error: None });
        }
        let started = startup_sequence(
            // A Caddy left from an earlier run would keep port 80 and serve its old config.
            || match uninstall::stop_leftovers(&paths) {
                Ok(s) if s == "nothing running" => {}
                r => log(&paths, &format!("leftover processes: {r:?}")),
            },
            // App folders must be on the btrfs store before any app, backup or update touches them.
            // The distro's config first: one an older Konak set up still mounts every drive.
            || {
                installer::refresh_base_config(&paths);
                // The boot script and its unit too: setup alone wrote them (VM16 review I-2).
                installer::refresh_boot_files(&paths);
                installer::storage_ensure(&paths, retry)
            },
            || {
                // Without Konak's firewall rules (a reinstall that kept the data, a moved install),
                // Caddy and mDNS wait for Repair instead of triggering Windows' firewall prompt.
                sup.set_lan_blocked(State::load(&paths).done && installer::firewall_missing(&paths));
                // An app an update left half done gets no route until `update::recover` has it back.
                if let Some(id) = update::inflight_app(&paths) {
                    sup.pause_route(&id);
                }
                // An app konak-boot skipped (its folder missing) gets no route from the first tick.
                apps::note_skips(&paths);
                sup.start()
            },
            || {
                if guard.is_none() {
                    return;
                }
                let _awake = backup::KeepAwake::new();
                // Seen by an uninstall or the installer's `--stop`, which wait for it instead of
                // cutting a rollback in the middle.
                let _marker = backup::RunMarker::new(&paths, backup::RECOVER_OP);
                // An app a backup stopped before Konak ended is started again, and one a restore
                // left half done goes back to its previous data.
                backup::recover(&paths, &backup::DistroApps(&paths));
                restore::recover(&paths, &restore::DistroTarget(&paths));
                // An update that did not finish is rewound to its snapshot, or finished at its commit.
                update::recover(&paths, &update::Quiet, &update::DistroUpdateTarget(&paths, sup.clone()));
            },
        );
        if let Err(e) = &started {
            log(&paths, &format!("app storage: {e}; services not started"));
        }
        // An earlier Konak's update copies (a Windows folder): after the recovery, which may name one.
        update::remove_phase_b_copies(&paths);
        // Under the run guard, so an update (or a restore) started in the first seconds never has
        // its committed record overwritten by these. Without a recovery the guard is taken only
        // now, and only when they have something to do (a cheap look at the files, no distro call),
        // and waited for when an operation already holds it.
        if started.is_ok() && (guard.is_some() || records::backfill_due(&paths) || update::snapshots_to_prune(&paths, installer::now())) {
            let _records_guard = if guard.is_some() { None } else { Some(acquire_guard_waiting(backup::RECOVER_OP)) };
            // Apps installed before install records existed get one from the compose file they run.
            records::backfill_all(&paths, &|id| records::read_installed_compose(&paths, id));
            // Snapshots kept for Undo expire after `update::UNDO_DAYS`, and so does one no update names.
            update::prune_snapshots(&paths, &update::DistroUpdateTarget(&paths, sup.clone()), installer::now());
        }
        for (id, op) in &held {
            k.busy.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(id);
            let _ = app.emit("app-progress", AppProgress { id: id.clone(), op, state: "done", error: None });
        }
        drop(guard);
        if !held.is_empty() {
            k.sup.tick();
        }
        // Shown only now, with the run guard and the busy apps released, so "Try again" starts
        // over from a clean slate.
        if let Err(e) = started {
            k.rt.lock().unwrap().storage_error = Some(e);
            emit(&app);
            return;
        }
        // Mount units an older Konak wrote get the current options (N16-2): only the apps whose
        // units differ, each held busy meanwhile; an app re-rendered below gets them from that install.
        let rerender = State::load(&paths).rerender;
        let ids: Vec<String> = State::load(&paths).apps.iter().filter(|a| !rerender.contains(&a.id)).map(|a| a.id.clone()).collect();
        apps::refresh_changed_mounts(&paths, &ids, &k.busy);
        // Apps from before the catalog layout are re-rendered once (new port, env), as ordinary
        // operations: the panel sees them as busy and cannot start another one on the same app.
        // Only once the app storage is ready, which these operations need.
        for id in State::load(&paths).rerender {
            let id2 = id.clone();
            if let Err(e) = spawn_op(app.clone(), id.clone(), "install", move |p| apps::install(p, &id2, &apps::InstallChoices::default()).map(|_| ())) {
                log(&paths, &format!("re-render of {id} not started: {e}"));
            }
        }
    });
}

/// The run guard, waiting while a backup, restore or update holds it (for work off the panel's
/// threads only).
fn acquire_guard_waiting(op: &str) -> backup::Guard {
    loop {
        match backup::Guard::acquire(op) {
            Ok(g) => return g,
            Err(_) => std::thread::sleep(Duration::from_millis(500)),
        }
    }
}

extern "system" {
    fn GetUserDefaultUILanguage() -> u16;
}

/// Konak's Language setting for text outside the webview (`set_ui_language`); "system" until set.
static UI_LANGUAGE: Mutex<String> = Mutex::new(String::new());

/// Sets the language of text outside the webview (`settings.language`: system, tr or en).
pub fn set_ui_language(language: &str) {
    *UI_LANGUAGE.lock().unwrap_or_else(|e| e.into_inner()) = language.to_string();
}

/// Whether text outside the webview is Turkish: the Language setting, or for "system" (or none) the
/// Windows display language.
fn turkish_for(language: &str, windows_turkish: bool) -> bool {
    match language {
        "tr" => true,
        "en" => false,
        "system" | "" => windows_turkish,
        _ => false,
    }
}

/// Text outside the webview (tray, notifications, dialogs, the konak.local page) follows Konak's
/// Language setting like the UI, from the same locale files. `key` is dotted, e.g. `tray.open`;
/// `apps.<id>.<rest>` is read from the app's catalog folder (`catalog::text`).
pub fn ui_text(key: &str) -> String {
    ui_text_in(key, ui_turkish())
}

/// Whether text outside the webview is Turkish now: Konak's Language setting, else Windows'.
fn ui_turkish() -> bool {
    let language = UI_LANGUAGE.lock().unwrap_or_else(|e| e.into_inner()).clone();
    turkish_for(&language, unsafe { GetUserDefaultUILanguage() } & 0x3ff == 0x1f)
}

/// `ui_text` in Turkish (`turkish`) or English.
fn ui_text_in(key: &str, turkish: bool) -> String {
    if let Some((id, rest)) = key.strip_prefix("apps.").and_then(|k| k.split_once('.')) {
        return catalog::text(id, turkish, rest).unwrap_or_else(|| key.to_string());
    }
    let lookup = |text: &str| {
        let v: serde_json::Value = serde_json::from_str(text).unwrap_or_default();
        key.split('.').try_fold(&v, |v, part| v.get(part)).and_then(|v| v.as_str()).map(String::from)
    };
    lookup(if turkish { LOCALE_TR } else { LOCALE_EN }).or_else(|| lookup(LOCALE_EN)).unwrap_or_else(|| key.to_string())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Headless modes run before the Tauri builder, so the single-instance plugin cannot swallow them.
    let args: Vec<String> = std::env::args().collect();
    if let Some(target) = uninstall::parse_stop(&args) {
        std::process::exit(uninstall::run_stop(target));
    }
    if let Some(opts) = uninstall::parse(&args) {
        std::process::exit(uninstall::run(opts));
    }
    // Headless MCP server on stdio. Resources sit next to the exe, as Tauri's resource_dir has them on Windows.
    if std::env::args().any(|a| a == "--mcp") {
        let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(Into::into)).unwrap_or_default();
        return mcp::serve(Paths::new(exe_dir));
    }
    let autostart = std::env::args().any(|a| a == "--autostart");
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.show();
                let _ = w.set_focus();
            }
        }))
        .plugin(tauri_plugin_opener::init())
        // For `call_attention` only; the webview gets no notification permission.
        .plugin(tauri_plugin_notification::init())
        // Folder and file pickers for the Settings page (capability: `dialog:allow-open` only).
        .plugin(tauri_plugin_dialog::init())
        // Konak's own updates, from Rust only (no updater permission for the webview).
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(move |app| {
            let paths = Paths::new(app.path().resource_dir()?);
            // Before the supervisor writes the konak.local page and before the tray is built.
            set_ui_language(&settings::load(&paths).language);
            let sup = Supervisor::new(paths.clone());
            // Port switches update the open window; the apps' settings follow as app operations.
            let handle = app.handle().clone();
            sup.on_change(move || {
                if handle.try_state::<Konak>().is_some() {
                    emit(&handle);
                }
            });
            let handle = app.handle().clone();
            sup.set_rerender(move |_, ports| rerender_for_ports(&handle, ports));
            let handle = app.handle().clone();
            sup.set_lan_rerender(move |_, ip| rerender_for_lan_ip(&handle, ip));
            // The backup schedule, checked every tick; the run itself has a thread of its own.
            let handle = app.handle().clone();
            sup.set_after_tick(move || {
                let Some(k) = handle.try_state::<Konak>() else { return };
                // The distro restarted: the store is checked again at once, off the window's thread,
                // and a failure is the panel's storage notice, with its Try again.
                if installer::take_storage_recheck() {
                    let (h, paths) = (handle.clone(), k.paths.clone());
                    std::thread::spawn(move || {
                        let _pending = installer::storage_ensure_pending();
                        let r = installer::storage_ensure(&paths, false);
                        let k = h.state::<Konak>();
                        if let Err(e) = &r {
                            log(&paths, &format!("app storage: the check after a distro restart failed: {e}"));
                        }
                        let mut rt = k.rt.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        let changed = rt.storage_error != r.as_ref().err().cloned();
                        rt.storage_error = r.err();
                        drop(rt);
                        if changed {
                            emit(&h);
                        }
                    });
                }
                if backup::scheduled_due(&k.paths) {
                    // The slot stays due, so this is retried every tick: logged once per slot.
                    if let Err(e) = start_backup(handle.clone(), "scheduled", None, None) {
                        backup::log_once_per_slot(&k.paths, &format!("scheduled backup not started: {e}"));
                    }
                }
                // Expired update snapshots and leftover backup snapshots, once a day while Konak
                // runs, under the run guard (skipped while an operation holds it; asked again later).
                static PRUNE_TRY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                if installer::storage_known_ready() && update::tick_prune_due(&k.paths, installer::now(), &PRUNE_TRY) {
                    let (paths, sup) = (k.paths.clone(), k.sup.clone());
                    std::thread::spawn(move || {
                        let Ok(_guard) = backup::Guard::acquire(backup::RECOVER_OP) else { return };
                        update::prune_snapshots(&paths, &update::DistroUpdateTarget(&paths, sup.clone()), installer::now());
                    });
                }
            });
            // Only this window process writes run markers: one another process left is stale.
            backup::clear_stale_markers(&paths);
            // An earlier build pinned content folders to where they led; that file goes.
            records::drop_places_file(&paths);
            // Temp files of a record save or the install key's creation that a crash left.
            records::sweep_temp_files(&paths);
            // A damaged state.json is left alone: nothing starts, and the window shows the error.
            let mut state = State::try_load(&paths).unwrap_or_default();

            // Back from the reboot that WSL needed: count it and continue the install on our own.
            let mut resume = false;
            if state.reboot_pending && installer::rebooted(&state, installer::boot_id(), installer::boot_time()) {
                state.reboot_pending = false;
                state.reboots += 1;
                state.completed.push("reboot".into());
                state.save(&paths);
                log(&paths, "resumed after reboot");
                resume = true;
            }
            if state.done {
                // An uninstall that kept the data removed the Run value; put it back (not in dev
                // runs), unless the user turned "start with Windows" off in Settings.
                if settings::load(&paths).autostart {
                    if let Err(e) = installer::register_autostart() {
                        log(&paths, &format!("autostart: {e}"));
                    }
                }
            }
            app.manage(Konak {
                paths: paths.clone(),
                sup: Arc::clone(&sup),
                rt: Mutex::new(Runtime::default()),
                busy: Mutex::new(HashSet::new()),
                confirm: Mutex::new(confirm::Slot::default()),
            });
            if state.done {
                let pending = installer::storage_ensure_pending();
                start_services_and_recover(app.handle().clone(), sup, false, Some(pending));
            }
            // MCP write requests; each one waits for the user's answer in the window.
            let handle = app.handle().clone();
            std::thread::spawn(move || serve_pipe(handle));
            let handle = app.handle().clone();
            std::thread::spawn(move || konak_update_loop(handle));
            // A restore holds a logoff or shutdown (`shutdown::Hold`); setup runs on the window's thread.
            if let Some(hwnd) = app.get_webview_window("main").and_then(|w| w.hwnd().ok()) {
                shutdown::install(hwnd.0 as isize);
            }

            TrayIconBuilder::with_id(TRAY_ID)
                .icon(app.default_window_icon().unwrap().clone())
                .tooltip("Konak")
                .menu(&tray_menu(app.handle())?)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "open" => {
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.show();
                            let _ = w.set_focus();
                        }
                    }
                    "quit" if quit_allowed(app) => {
                        app.state::<Konak>().sup.stop_all();
                        app.exit(0);
                    }
                    _ => {}
                })
                .build(app)?;

            // A Konak update started from the window shows the window again (the installer passes
            // `--autostart` on when Konak was started at sign-in).
            let show_after_update = std::fs::remove_file(paths.home.join(konak_update::SHOW_AFTER_UPDATE)).is_ok();
            if !(autostart && state.done) || show_after_update {
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.show();
                }
            }
            let handle = app.handle().clone();
            // Debug builds only: a release Konak never starts its setup without the user's click.
            let dev_auto = cfg!(debug_assertions) && std::env::var("KONAK_DEV_AUTO_INSTALL").is_ok_and(|v| v == "1");
            if resume || (dev_auto && !state.done) {
                std::thread::spawn(move || run_all(handle, false));
            } else if !state.done {
                // Network profile for the Public-network notice, before the user clicks install.
                std::thread::spawn(move || {
                    let k = handle.state::<Konak>();
                    if let Ok(p) = installer::preflight(&k.paths) {
                        k.rt.lock().unwrap().preflight = Some(p);
                    }
                    emit(&handle);
                });
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing the window keeps Konak running in the tray; "Quit" in the tray menu stops it.
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
                // A hidden dialog cannot be answered: deny the pending MCP request, the same way as
                // the Deny button (its handler replies `denied` and emits `mcp-confirm-closed`).
                if let Some(k) = window.app_handle().try_state::<Konak>() {
                    confirm::lock(&k.confirm).deny_current(installer::now());
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_status,
            notices_path,
            start_install,
            refresh_network,
            firewall_programs,
            repair_network,
            retry_storage,
            busy_apps,
            restart_pc,
            list_catalog,
            list_apps,
            app_stats,
            install_app,
            check_folder,
            check_name,
            suggest_name,
            default_folders,
            folder_size,
            remove_app,
            forget_kept_app,
            kept_apps,
            rename_app,
            claim_app,
            first_login_password,
            copy_first_login_password,
            restart_app,
            stop_app,
            start_app,
            mcp_pending,
            mcp_answer,
            app_logs,
            host_info,
            diagnose,
            ca_info,
            trust_ca_on_this_pc,
            get_settings,
            save_settings,
            set_backup_password,
            backup_now,
            cancel_backup,
            cancel_restore,
            backup_status,
            last_scheduled_backup,
            restore_notice,
            dismiss_restore_notice,
            list_backups,
            inspect_backup,
            user_file_sizes,
            restore_backup,
            pending_updates,
            update_app,
            undo_update,
            konak_update_status,
            konak_update_check,
            konak_update_install
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The panel reads the busy apps after a reload (or when it opens late) and shows each as working,
    /// or as finishing an interrupted run while the startup recovery holds the run guard.
    #[test]
    fn busy_apps_lists_every_held_app_in_order() {
        let busy = Mutex::new(HashSet::from(["vikunja".to_string(), "audiobookshelf".to_string()]));
        assert_eq!(busy_list(&busy, false), vec![("audiobookshelf".to_string(), "busy"), ("vikunja".to_string(), "busy")]);
        assert_eq!(busy_list(&busy, true), vec![("audiobookshelf".to_string(), "recover"), ("vikunja".to_string(), "recover")]);
        assert!(busy_list(&Mutex::new(HashSet::new()), true).is_empty());
        // Audit T-F4: the command asks for the op the start-up recovery holds, by its one name.
        let src = include_str!("lib.rs");
        let command = &src[src.find("\nfn busy_apps(").unwrap()..];
        assert_eq!(command.lines().nth(2).unwrap().trim(), "busy_list(&app.state::<Konak>().busy, backup::recovering())");
    }

    #[test]
    fn a_busy_app_is_released_even_when_its_operation_panics() {
        let busy = Mutex::new(HashSet::from(["jellyfin".to_string(), "immich".to_string()]));
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _release = ReleaseBusy(&busy, "jellyfin");
            panic!("operation failed");
        }));
        assert!(r.is_err());
        assert_eq!(*busy.lock().unwrap(), HashSet::from(["immich".to_string()]));
    }

    /// Setup finished in this process: the storage is ensured, then the services start; a failed
    /// ensure starts nothing (the panel shows it with Retry).
    #[test]
    fn a_finished_setup_ensures_the_storage() {
        let calls = std::cell::RefCell::new(vec![]);
        let ok = after_setup(
            || {
                calls.borrow_mut().push("storage");
                Ok(())
            },
            || calls.borrow_mut().push("services"),
        );
        assert_eq!(ok, Ok(()));
        assert_eq!(*calls.borrow(), ["storage", "services"]);
        calls.borrow_mut().clear();
        let failed = after_setup(|| Err("storage_stray_files".into()), || calls.borrow_mut().push("services"));
        assert_eq!(failed, Err("storage_stray_files".into()));
        assert!(calls.borrow().is_empty());
    }

    #[test]
    fn startup_starts_the_web_stack_before_the_recovery() {
        let calls = std::cell::RefCell::new(vec![]);
        let storage = || {
            calls.borrow_mut().push("storage");
            Ok(())
        };
        let r = startup_sequence(|| calls.borrow_mut().push("leftovers"), storage, || calls.borrow_mut().push("services"), || calls.borrow_mut().push("recover"));
        assert_eq!(r, Ok(()));
        assert_eq!(*calls.borrow(), ["leftovers", "storage", "services", "recover"]);
    }

    /// Every path that starts an app, backup, restore or update operation (panel commands, the MCP
    /// pipe through `start_action`, the scheduler, the port and LAN IP re-renders) passes the storage
    /// gate first.
    #[test]
    fn every_operation_entry_checks_the_storage() {
        let src = include_str!("lib.rs");
        for f in ["fn spawn_op_notify(", "fn start_backup(", "fn restore_backup(", "fn spawn_update_op(", "fn rerender_for_ports(", "fn rerender_for_lan_ip("] {
            let body = &src[src.find(f).unwrap_or_else(|| panic!("{f}"))..];
            let body = &body[..body.find("
}
").unwrap()];
            assert!(body.contains("installer::storage_ready(&app.state::<Konak>().paths)?"), "{f} does not check the storage");
        }
    }

    /// `restore_backup`'s checks (the share check's name lookup, the storage setup) do not run on
    /// the UI thread: a synchronous command runs there, and a name that resolves nowhere would
    /// freeze the window for seconds.
    #[test]
    fn the_restore_checks_run_off_the_ui_thread() {
        let src = include_str!("lib.rs");
        let start = src.find("fn restore_backup(").unwrap();
        assert!(src[..start].ends_with("async "), "restore_backup is an async command");
        let body = &src[start..];
        let body = &body[..body.find("\n}\n").unwrap()];
        let blocking = body.find("spawn_blocking(").expect("the checks run in spawn_blocking");
        for check in ["installer::storage_ready(", "restore::precheck("] {
            assert!(body.find(check).is_some_and(|i| i > blocking), "{check} runs inside spawn_blocking");
        }
    }

    /// A process holding the pipe name turns the MCP write tools off: the panel is told once, the
    /// bind is tried again until the name is free, and the notice ends then (audit 11-26 01-F2).
    #[test]
    fn a_taken_pipe_name_is_reported_once_and_tried_again() {
        let mut tries = 0;
        let mut notices = Vec::new();
        let mut waits = 0;
        let got = bind_until_free(
            || {
                tries += 1;
                if tries < 3 { Err(format!("taken {tries}")) } else { Ok("listener") }
            },
            |off: Option<&String>| notices.push(off.cloned()),
            || waits += 1,
        );
        assert_eq!(got, "listener");
        assert_eq!(notices, [Some("taken 1".to_owned()), None]);
        assert_eq!(waits, 2);
        // Free at once: no notice.
        let mut notices = 0;
        assert_eq!(bind_until_free(|| Ok::<_, String>(1), |_| notices += 1, || {}), 1);
        assert_eq!(notices, 0);
    }

    /// The panel's notice says what kept the pipe from being created: a name another program holds,
    /// or a failure the log tells (audit 12-20 M-F4); it ends once the pipe is created.
    #[test]
    fn the_pipe_notice_says_what_failed() {
        let paths = settings::tests::temp_paths("pipe-notice");
        let rt = Mutex::new(Runtime::default());
        let mut seen = vec![];
        for off in [Some(pipe::BindError::Taken("cannot create x (error 5)".into())), Some(pipe::BindError::Failed("GetTokenInformation failed (8)".into())), None] {
            note_pipe(&rt, &paths, off.as_ref());
            seen.push(rt.lock().unwrap().mcp_pipe_off);
        }
        let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(seen, [Some("taken"), Some("failed"), None]);
        assert!(log.contains("mcp pipe: GetTokenInformation failed (8); the MCP write tools are off") && log.contains("mcp pipe: created"), "{log}");
        // Both notice texts say how often Konak tries again.
        for l in [LOCALE_EN, LOCALE_TR] {
            let l: serde_json::Value = serde_json::from_str(l).unwrap();
            for kind in ["body", "failed"] {
                let text = l["panel"]["mcp_pipe_off"][kind].as_str().unwrap();
                assert!(text.contains(&PIPE_RETRY.as_secs().to_string()), "{kind}: {text}");
            }
        }
    }

    /// The supervisor's re-renders may run before Konak's state is managed: each asks `try_state`
    /// before anything that would panic without it (audit 12-20 B-F1).
    #[test]
    fn the_rerenders_check_the_state_before_using_it() {
        let src = include_str!("lib.rs");
        for f in ["fn rerender_for_ports(", "fn rerender_for_lan_ip(", "fn rerender_as_ops("] {
            let body = &src[src.find(f).unwrap_or_else(|| panic!("{f}"))..];
            let body = &body[..body.find("\n}\n").unwrap()];
            let (guard, used) = (body.find("app.try_state::<Konak>()"), body.find("app.state::<Konak>()"));
            assert!(guard.is_some() && (used.is_none() || guard < used), "{f}: try_state at {guard:?}, state at {used:?}");
        }
    }

    /// The panel's pause notice says how many requests within how many minutes from the numbers
    /// the pause is made of, sent with the event, not from numbers copied into the texts (audit
    /// 12-20 TQ section 3).
    #[test]
    fn the_pause_notice_carries_the_pause_numbers() {
        let v = paused_event(1234);
        assert_eq!(v, serde_json::json!({"until_unix": 1234, "count": confirm::PAUSE_AFTER_DENIALS, "minutes": confirm::PAUSE_S / 60}));
        for l in [LOCALE_EN, LOCALE_TR] {
            let l: serde_json::Value = serde_json::from_str(l).unwrap();
            let text = l["panel"]["mcp"]["paused"].as_str().unwrap();
            assert!(["{count}", "{minutes}", "{time}"].iter().all(|p| text.contains(p)), "{text}");
            assert!(!text.chars().any(|c| c.is_ascii_digit()), "a number copied into the text: {text}");
        }
    }

    /// The setup program shows Konak's own icon, not NSIS's default.
    #[test]
    fn the_installer_has_konaks_icon() {
        let conf: serde_json::Value = serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let icon = conf["bundle"]["windows"]["nsis"]["installerIcon"].as_str().unwrap_or_default();
        assert_eq!(icon, "icons/icon.ico");
        assert!(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(icon).is_file());
    }

    /// Every start brings the distro's config up to date (automount off) before the store is
    /// checked, also on an install an older Konak set up.
    #[test]
    fn the_distro_config_is_refreshed_at_every_start() {
        let src = include_str!("lib.rs");
        let body = &src[src.find("fn start_services_and_recover(").unwrap()..];
        let (refresh, ensure) = (body.find("installer::refresh_base_config(&paths);"), body.find("installer::storage_ensure(&paths, retry)"));
        assert!(refresh.is_some() && refresh < ensure, "{refresh:?} {ensure:?}");
    }

    /// N16-2: once the app storage is ready, every start writes each installed app's mount units
    /// again, before the one-time re-renders.
    #[test]
    fn mount_units_are_refreshed_at_every_start() {
        let src = include_str!("lib.rs");
        let body = &src[src.find("fn start_services_and_recover(").unwrap()..];
        let body = &body[..body.find("
}
").unwrap()];
        let (ready, refresh, rerender) = (body.find("if let Err(e) = started {"), body.find("apps::refresh_changed_mounts(&paths, &ids, &k.busy)"), body.find("for id in State::load(&paths).rerender"));
        assert!(ready.is_some() && ready < refresh && refresh < rerender, "{ready:?} {refresh:?} {rerender:?}");
    }

    /// Item 45.10 (R11b): with an unfinished run (the guard taken), the start's last step marks the
    /// run and recovers a backup, then a restore, then an update; it does nothing without the guard.
    /// The order of the steps around it is `startup_starts_the_web_stack_before_the_recovery`.
    #[test]
    fn the_startup_recovery_recovers_backup_restore_and_update() {
        let src = include_str!("lib.rs");
        let body = &src[src.find("fn start_services_and_recover(").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        let step = &body[body.find("if guard.is_none() {").expect("the recovery needs the guard")..];
        // Audit X11 (45.10, T-F7): a whole line, so a statement commented out is missing.
        let at = |s: &str| line_at(step, s).unwrap_or_else(|| panic!("{s} missing from the recovery step"));
        let order = [
            at("return;"),
            at("let _marker = backup::RunMarker::new(&paths, backup::RECOVER_OP);"),
            at("backup::recover(&paths, &backup::DistroApps(&paths));"),
            at("restore::recover(&paths, &restore::DistroTarget(&paths));"),
            at("update::recover(&paths, &update::Quiet, &update::DistroUpdateTarget(&paths, sup.clone()));"),
        ];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}");
        assert!(order[4] < step.find("},").unwrap(), "all inside the step");
    }

    /// The byte offset in `body` of a line that is exactly `stmt` once its indentation is taken off.
    fn line_at(body: &str, stmt: &str) -> Option<usize> {
        let mut at = 0;
        for line in body.split_inclusive('\n') {
            if line.trim() == stmt {
                return Some(at);
            }
            at += line.len();
        }
        None
    }

    /// Audit X9: the backup password the panel sends to open a backup or to set it is moved into a
    /// secret (wiped when dropped) as the command's first step; no plain `String` copy stays in
    /// Konak. What Tauri's IPC parsing held before the command runs is out of Konak's reach.
    #[test]
    fn the_password_commands_keep_the_password_as_a_secret() {
        let src = include_str!("lib.rs");
        let first_line = |sig: &str| {
            let body = &src[src.find(sig).unwrap_or_else(|| panic!("{sig} missing"))..];
            body.lines().nth(1).unwrap().trim_start().to_string()
        };
        assert_eq!(first_line("async fn inspect_backup(app: AppHandle, path: String, password: String)"), "let password = age::secrecy::SecretString::from(password);");
        assert_eq!(first_line("async fn set_backup_password(app: AppHandle, current: Option<String>, new: String)"), "let (current, new) = (current.map(age::secrecy::SecretString::from), age::secrecy::SecretString::from(new));");
        let _: fn(&Paths, &str, &age::secrecy::SecretString) -> Result<backup::Inspected, String> = backup::inspect;
    }

    /// Every start brings konak-boot's script and unit up to date before the services start.
    #[test]
    fn the_boot_files_are_refreshed_at_every_start() {
        let src = include_str!("lib.rs");
        let body = &src[src.find("fn start_services_and_recover(").unwrap()..];
        let (refresh, start) = (body.find("installer::refresh_boot_files(&paths);"), body.find("sup.start()"));
        assert!(refresh.is_some() && refresh < start, "{refresh:?} {start:?}");
    }

    /// The apps konak-boot skipped are read before the supervisor's first tick, so a tray-only
    /// Konak (no panel or MCP listing) never routes the LAN to an app that is not running.
    #[test]
    fn boot_skips_are_read_before_the_supervisor_starts() {
        let src = include_str!("lib.rs");
        let body = &src[src.find("fn start_services_and_recover(").unwrap()..];
        let body = &body[..body.find("
}
").unwrap()];
        let (skips, start) = (body.find("apps::note_skips(&paths);"), body.find("sup.start()"));
        assert!(skips.is_some() && skips < start, "note_skips before sup.start(): {skips:?} {start:?}");
    }

    /// App folders outside the btrfs store (an older Konak's distro): nothing starts, and the
    /// panel gets the code.
    #[test]
    fn startup_stops_at_a_legacy_storage_layout() {
        let calls = std::cell::RefCell::new(vec![]);
        let out = shell::Out { ok: false, code: Some(3), text: "legacy layout: /var/lib/konak/apps".into() };
        let storage = || {
            calls.borrow_mut().push("storage");
            installer::storage_result(&out)
        };
        let r = startup_sequence(|| calls.borrow_mut().push("leftovers"), storage, || calls.borrow_mut().push("services"), || calls.borrow_mut().push("recover"));
        assert_eq!(r, Err("storage_legacy_layout".to_string()));
        assert_eq!(*calls.borrow(), ["leftovers", "storage"]);
    }

    #[test]
    fn an_unfinished_update_is_recovered_at_start() {
        let paths = settings::tests::temp_paths("recovery-update");
        std::fs::write(paths.home.join("update-inflight.json"), r#"{"id":"forgejo","phase":"copied"}"#).unwrap();
        let (unfinished, apps) = (has_unfinished_run(&paths), recovery_apps(&paths));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(unfinished);
        assert_eq!(apps, [("forgejo".to_string(), "update")]);
    }

    #[test]
    fn the_startup_recovery_holds_the_apps_it_works_on() {
        let paths = settings::tests::temp_paths("recovery-apps");
        let none = recovery_apps(&paths);
        let unfinished_none = has_unfinished_run(&paths);
        std::fs::write(paths.home.join("restore-inflight.json"), r#"{"app":"immich","phase":"aside"}"#).unwrap();
        let unfinished_restore = has_unfinished_run(&paths);
        std::fs::write(paths.home.join("backup-inflight.json"), r#"{"app":"jellyfin"}"#).unwrap();
        let both = recovery_apps(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(none.is_empty());
        assert!(!unfinished_none, "a plain start takes no run guard");
        assert!(unfinished_restore);
        assert_eq!(both, [("jellyfin".to_string(), "start"), ("immich".to_string(), "restore")]);
        // An operation already holding one keeps it; the other is held for the recovery, so a
        // panel or MCP operation on it is refused as busy meanwhile.
        let busy = Mutex::new(HashSet::from(["jellyfin".to_string()]));
        let held = hold_busy(&busy, &both);
        assert_eq!(held, [("immich".to_string(), "restore")]);
        assert!(!busy.lock().unwrap().insert("immich".to_string()), "busy for anyone else");
    }

    /// Every error, note and step code the backend can send has a text in both locale files. Codes
    /// listed in `PENDING` are new and get their texts in the panel round; remove them from the
    /// list then. The install wizard's families (`install_*`, `folder_*`, `name_*`, `remove_*`) are
    /// in it too, from the files that make them.
    #[test]
    fn every_backend_code_has_a_text() {
        const PENDING: &[&str] = &[];
        let sources = [
            include_str!("backup.rs"),
            include_str!("backup_format.rs"),
            include_str!("settings.rs"),
            include_str!("restore.rs"),
            include_str!("lib.rs"),
            include_str!("redact.rs"),
            include_str!("update.rs"),
            include_str!("updates.rs"),
            include_str!("installer.rs"),
            include_str!("apps.rs"),
            include_str!("records.rs"),
            include_str!("folder_check.rs"),
            include_str!("mcp.rs"),
            include_str!("confirm.rs"),
        ];
        let locales: Vec<serde_json::Value> = [LOCALE_EN, LOCALE_TR].iter().map(|l| serde_json::from_str(l).unwrap()).collect();
        let has_text = |code: &str| {
            locales.iter().all(|l| {
                [&l["errors"][code], &l["panel"]["restore"]["note"][code], &l["panel"]["backup"]["step"][code]].iter().any(|v| v.is_string())
            })
        };
        let re = regex::Regex::new(r#""((?:backup|restore|settings|password|autostart|update|undo|storage|install|folder|name|remove|breaking)_[a-z_]+)""#).unwrap();
        // Literals of that shape that are not codes (a settings field in tests, a record field, MCP tool names and
        // fields).
        const NOT_CODES: &[&str] = &["password_set", "install_app", "install_id", "storage_paths", "remove_app", "update_app", "backup_now", "backup_info"];
        let mut missing: Vec<&str> = sources
            .iter()
            .flat_map(|s| re.captures_iter(s).map(|c| c.get(1).unwrap().as_str()))
            .filter(|c| !has_text(c) && !PENDING.contains(c) && !NOT_CODES.contains(c))
            .collect();
        missing.sort();
        missing.dedup();
        assert!(missing.is_empty(), "codes without a text in en.json and tr.json: {missing:?}");
        // Once the texts exist, the pending list must shrink with them.
        let stale: Vec<&&str> = PENDING.iter().filter(|c| has_text(c)).collect();
        assert!(stale.is_empty(), "remove from PENDING, they have texts now: {stale:?}");
    }

    /// Every code that carries a folder (`storage_folder_*`, `install_folder_*`, `restore_folder_*`,
    /// then `: <folder>`) made anywhere in the backend or its scripts is one the MCP redaction keeps
    /// as a code (`mcp::without_windows_paths`) and the panel shows with its text (`errorText`), and
    /// it has a text in both locale files.
    #[test]
    fn every_folder_code_is_known_to_mcp_and_the_panel() {
        let sources = [
            include_str!("apps.rs"),
            include_str!("records.rs"),
            include_str!("folder_check.rs"),
            include_str!("restore.rs"),
            include_str!("update.rs"),
            include_str!("installer.rs"),
            include_str!("backup.rs"),
            include_str!("lib.rs"),
            include_str!("../scripts/storage.sh"),
            include_str!("../scripts/app-restore.sh"),
        ];
        let code = regex::Regex::new(r"\b((?:storage|install|restore)_folder_[a-z_]+)\b").unwrap();
        let mut codes: Vec<&str> = sources.iter().flat_map(|s| code.captures_iter(s).map(|c| c.get(1).unwrap().as_str())).collect();
        codes.sort();
        codes.dedup();
        let listed = |src: &str, re: &str| -> Vec<String> {
            let caps = regex::Regex::new(re).unwrap().captures(src).unwrap_or_else(|| panic!("no list for {re}"));
            caps[1].split('|').map(str::to_string).collect()
        };
        let mcp = listed(include_str!("mcp.rs"), r#"Regex::new\(r"\\b\(([a-z_|]+)\): "#);
        let panel = listed(include_str!("../../src/lib/panel/api.ts"), r"/\^\(([a-z_|]+)\): \(\.\+\)\$/s");
        let locales: Vec<serde_json::Value> = [LOCALE_EN, LOCALE_TR].iter().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert!(codes.len() >= 6, "{codes:?}");
        for c in codes {
            assert!(mcp.iter().any(|m| m == c), "{c} is missing from mcp.rs's code list: {mcp:?}");
            assert!(panel.iter().any(|m| m == c), "{c} is missing from api.ts errorText's list: {panel:?}");
            assert!(locales.iter().all(|l| l["errors"][c].is_string()), "{c} has no text");
        }
    }

    /// An app's texts come from its catalog folder; other keys from the central locale files.
    #[test]
    fn ui_text_reads_app_texts_from_the_catalog_folder() {
        for m in catalog::all() {
            let name = ui_text(&format!("apps.{}.name", m.id()));
            assert!(name == catalog::text(m.id(), false, "name").unwrap() || name == catalog::text(m.id(), true, "name").unwrap(), "{}: {name}", m.id());
        }
        assert_eq!(ui_text("apps.nosuchapp.name"), "apps.nosuchapp.name");
        assert_ne!(ui_text("tray.open"), "tray.open");
    }

    /// Text outside the webview follows Konak's Language setting; "system" follows Windows.
    #[test]
    fn outside_text_follows_the_language_setting() {
        assert!(turkish_for("tr", false));
        assert!(!turkish_for("en", true));
        assert!(turkish_for("system", true) && !turkish_for("system", false));
        assert!(!turkish_for("unknown", false));
    }

    /// The "waiting for your approval" toast is removed once the request ends (R11): Konak's toast
    /// history is cleared for its app id, the only thing Konak shows toasts for.
    #[test]
    fn the_attention_toast_is_cleared_by_the_app_id() {
        let script = clear_toasts_script("io.github.ozza.konak");
        assert!(script.contains("History.Clear('io.github.ozza.konak')"), "{script}");
        assert_eq!(clear_toasts_script("a'b"), clear_toasts_script("ab"), "no quote can leave the string");
    }

    /// Item 45.1: hiding the window (its close button) denies the pending MCP request, and the
    /// panel's answer reaches the slot with its own approve and ticked values. Tauri's handlers do
    /// not run in a unit test, so their source is checked; the slot itself is tested in confirm.rs
    /// (`hiding_the_window_denies_the_pending_request`, `a_denied_request_never_runs`, ...).
    #[test]
    fn the_window_close_denies_and_the_answer_is_forwarded() {
        let src = include_str!("lib.rs");
        let close = &src[src.find("if let WindowEvent::CloseRequested").unwrap()..];
        let close = &close[..close.find("\n        })").unwrap()];
        // Audit X11 (T-F7): whole lines, so a statement commented out is missing.
        for line in ["api.prevent_close();", "let _ = window.hide();", "confirm::lock(&k.confirm).deny_current(installer::now());"] {
            assert!(line_at(close, line).is_some(), "{line}: {close}");
        }
        let answer = &src[src.find("fn mcp_answer(").unwrap()..];
        let answer = &answer[..answer.find("\n}\n").unwrap()];
        assert!(line_at(answer, "confirm::lock(&k.confirm).answer(&id, approve, &ticked.unwrap_or_default(), installer::now())").is_some(), "{answer}");
        assert_eq!(answer.matches("approve").count(), 2, "approve is passed as given: {answer}");
    }

    #[test]
    fn attention_text_names_the_action_and_the_app() {
        // Every op (item 45.6), in both languages whatever Windows' is (item 45.8); a backup names no app.
        for op in pipe::Op::ALL {
            let app = if op == pipe::Op::Backup { "" } else { "jellyfin" };
            let texts = [false, true].map(|turkish| attention_text_in(op.as_str(), app, turkish));
            for (title, body) in &texts {
                assert!((app.is_empty() || title.contains("Jellyfin")) && !title.is_empty() && !title.contains('{') && !title.starts_with("panel."), "{op:?}: {title}");
                assert!(!body.is_empty() && !body.starts_with("panel."), "{body}");
            }
            assert!(texts[0].0 != texts[1].0 && texts[0].1 != texts[1].1, "{op:?}: one text for both languages: {texts:?}");
        }
        assert_eq!(attention_text("install", "jellyfin"), attention_text_in("install", "jellyfin", ui_turkish()));
        // An id without a display name is shown as it is.
        assert!(attention_text("install", "nosuchapp").0.contains("nosuchapp"));
    }

    /// The tray's Quit and the panel name an update as what runs, not a restore.
    #[test]
    fn a_running_update_is_named() {
        assert_eq!(quit_refused_key("backup"), "tray.quit_refused_backup");
        assert_eq!(quit_refused_key("update"), "tray.quit_refused_update");
        assert_eq!(quit_refused_key("restore"), "tray.quit_refused_restore");
        assert_eq!(quit_refused_key("recover"), "tray.quit_refused_recover");
        assert_eq!(quit_refused_key("forget"), "tray.quit_refused_forget");
        assert_eq!(quit_refused_key("konak-update"), "tray.quit_refused_konak_update");
        let konak_update = ["tray.quit_refused_konak_update", "panel.backup.busy_konak_update", "errors.konak_update_running", "errors.konak_update_setup", "errors.konak_update_wait", "errors.konak_update_apps_busy", "errors.konak_update_elevated", "errors.konak_update_changed", "errors.konak_update_check", "errors.konak_update_download", "errors.konak_update_signature", "errors.konak_update_install", "errors.konak_update_none"];
        for key in ["tray.shutdown_restore", "tray.quit_refused_recover", "tray.quit_refused_forget", "panel.backup.busy_forget", "errors.forget_running", "tray.quit_refused_update", "panel.backup.busy_update", "errors.update_running", "panel.mcp.title.update", "panel.mcp.effect.update"].into_iter().chain(konak_update) {
            for l in [LOCALE_EN, LOCALE_TR] {
                let v: serde_json::Value = serde_json::from_str(l).unwrap();
                assert!(key.split('.').try_fold(&v, |v, p| v.get(p)).is_some_and(|v| v.is_string()), "{key}");
            }
        }
        // A pure mapping of the op it is given: never the process-wide guard other tests hold.
        assert_eq!(held_reason(Some("update")), "update_running");
        assert_eq!(held_reason(Some("backup")), "backup_running");
        assert_eq!(held_reason(Some("restore")), "restore_running");
        assert_eq!(held_reason(Some("recover")), "backup_housekeeping");
        assert_eq!(held_reason(Some("forget")), "forget_running");
        assert_eq!(held_reason(None), "backup_running");
        assert_eq!(held_reason(Some("konak-update")), "konak_update_running");
    }
}
