//! `konak.exe --uninstall [--purge]`, run by the NSIS uninstaller (`windows/hooks.nsh`) before it
//! removes Konak's files. It undoes what Konak set up outside its install folder:
//! - stops a running Konak instance and the caddy / mdns-responder / wsl keepalive it started,
//!   matched by exact executable path and command line, never by name alone;
//! - stops the containers in Konak's distro, so netavark removes its rules from the shared WSL
//!   network namespace;
//! - `wsl --terminate` of Konak's distro, the autostart Run value, the root certificate in the
//!   current user's store and the `Konak` firewall rule group (one UAC prompt).
//!
//! `--purge` also removes the apps' mount units and the state store in the distro, unregisters the
//! distro and deletes the Konak home. Windows folders (the libraries, the content root and every
//! app's content folders) are never deleted. Every action goes to a log file in %TEMP%.

use crate::paths::{skip_elevation, Paths};
use crate::shell::{self, tail};
use serde::Deserialize;
use std::io::Write;
use std::path::{Path, PathBuf};

const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

#[derive(Debug, PartialEq)]
pub struct Opts {
    pub purge: bool,
    /// The installer runs silently (/S): skip the steps that show a dialog or a UAC prompt, which
    /// nobody would answer, and log them as left behind.
    pub silent: bool,
}

/// `Some` when the command line asks for an uninstall.
pub fn parse(args: &[String]) -> Option<Opts> {
    let has = |flag: &str| args.iter().skip(1).any(|a| a == flag);
    has("--uninstall").then(|| Opts { purge: has("--purge"), silent: has("--silent") })
}

struct Report {
    file: Option<std::fs::File>,
    log_path: PathBuf,
    summary: Vec<String>,
    failed: bool,
}

impl Report {
    fn log(&mut self, msg: &str) {
        if let Some(f) = self.file.as_mut() {
            let _ = writeln!(f, "{} {msg}", crate::installer::now());
        }
    }
    /// One line of the final summary (also logged).
    fn step(&mut self, name: &str, outcome: Result<String, String>) {
        let line = match outcome {
            Ok(s) => format!("{name}: {s}"),
            Err(e) => {
                self.failed = true;
                format!("{name}: FAILED: {e}")
            }
        };
        self.log(&line);
        self.summary.push(line);
    }
}

/// Lower-case, backslash-separated, no trailing separator: Windows paths compare case-insensitively.
fn norm(p: &Path) -> String {
    p.to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_lowercase()
}

fn same_path(a: &Path, b: &Path) -> bool {
    norm(a) == norm(b)
}

/// `same_path` as Windows resolves both (`settings::norm`): a junction, subst drive or short name
/// is the folder it leads to.
fn same_place(a: &Path, b: &Path) -> bool {
    crate::settings::norm(a) == crate::settings::norm(b)
}

/// `outer` is `inner` or one of its parent folders, as Windows resolves both (`settings::inside`).
fn contains(outer: &Path, inner: &Path) -> bool {
    crate::settings::inside(inner, outer)
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "PascalCase")]
pub struct Proc {
    pub process_id: u32,
    pub executable_path: Option<String>,
    pub command_line: Option<String>,
}

fn args_of(cmdline: &str) -> Vec<String> {
    cmdline.split_whitespace().map(|t| t.trim_matches('"').to_lowercase()).collect()
}

/// Processes this install owns, the Konak instances first so they cannot restart the others.
pub fn owned_processes(procs: &[Proc], me: u32, exe: &Path, paths: &Paths, wsl: &Path) -> Vec<(u32, &'static str)> {
    let caddyfile = norm(&paths.caddyfile());
    let distro = paths.distro.to_lowercase();
    let mut konak = vec![];
    let mut others = vec![];
    for p in procs.iter().filter(|p| p.process_id != me) {
        let (Some(path), Some(cmd)) = (p.executable_path.as_deref().map(Path::new), p.command_line.as_deref()) else { continue };
        let args = args_of(cmd);
        let has = |s: &str| args.iter().any(|a| a == s);
        if same_path(path, exe) {
            // An MCP server an AI agent started from the same exe is not the app.
            konak.push((p.process_id, if has("--mcp") { "konak mcp" } else { "konak" }));
        } else if same_path(path, &paths.caddy()) && has("run") && norm(Path::new(&cmd.replace('"', ""))).contains(&caddyfile) {
            others.push((p.process_id, "caddy"));
        } else if same_path(path, &paths.mdns()) && args.last().is_some_and(|names| names.split(',').any(|n| n == crate::services::HOME_NAME)) {
            others.push((p.process_id, "mdns-responder"));
        } else if same_path(path, wsl) && args.windows(2).any(|w| w[0] == "-d" && w[1] == distro) && args.ends_with(&["sleep".into(), "infinity".into()]) {
            others.push((p.process_id, "wsl keepalive"));
        }
    }
    konak.extend(others);
    konak
}

/// Stops the processes this install owns (see `owned_processes`). With `with_konak` false, only the
/// children (caddy, mdns-responder, keepalive): a starting Konak clears leftovers of an earlier run
/// that way, without touching `--mcp` servers started from the same exe.
/// `idle`: checked once the processes are listed, right before the first is killed; false (a run
/// started since the caller waited for one) kills nothing and is `RUN_STARTED`.
fn stop_processes_of(paths: &Paths, exe: &Path, with_konak: bool, idle: &dyn Fn() -> bool) -> Result<String, String> {
    let out = shell::run(
        "powershell.exe",
        &["-NoProfile", "-NonInteractive", "-Command", "@(Get-CimInstance Win32_Process | Select-Object ProcessId, ExecutablePath, CommandLine) | ConvertTo-Json -Compress"],
    );
    let procs: Vec<Proc> = serde_json::from_str(out.text.trim()).map_err(|e| format!("cannot list processes: {e}: {}", tail(&out.text, 2)))?;
    let wsl = shell::system_tool("wsl.exe");
    let mut targets = owned_processes(&procs, std::process::id(), exe, paths, &wsl);
    targets.retain(|(_, what)| with_konak || !what.starts_with("konak"));
    kill_targets(targets, idle, &kill)
}

/// What `stop_processes_of` returns when a run started before the kill (nothing was killed).
const RUN_STARTED: &str = "a backup, restore, app install or update started just now";

/// Kills `targets` (`kill`), once `idle` says no run started meanwhile.
fn kill_targets(targets: Vec<(u32, &str)>, idle: &dyn Fn() -> bool, kill: &dyn Fn(u32) -> Result<bool, String>) -> Result<String, String> {
    if targets.is_empty() {
        return Ok("nothing running".into());
    }
    if !idle() {
        return Err(RUN_STARTED.into());
    }
    let mut stopped = vec![];
    let mut gone = vec![];
    let mut errors = vec![];
    for (pid, what) in targets {
        match kill(pid) {
            Ok(true) => stopped.push(format!("{what} ({pid})")),
            Ok(false) => gone.push(format!("{what} ({pid})")),
            Err(e) => errors.push(format!("{what} ({pid}): {e}")),
        }
    }
    if !errors.is_empty() {
        return Err(errors.join("; "));
    }
    let mut parts = vec![];
    if !stopped.is_empty() {
        parts.push(format!("stopped {}", stopped.join(", ")));
    }
    if !gone.is_empty() {
        parts.push(format!("already gone {}", gone.join(", ")));
    }
    Ok(parts.join("; "))
}

/// `Ok(true)` when taskkill stopped the process, `Ok(false)` when it was already gone. Killing
/// Konak first lets its job object take the children down, so their own taskkill then finds
/// nothing; that is success. Checked by asking whether the pid is still alive, not by parsing
/// taskkill's (localized) message.
fn kill(pid: u32) -> Result<bool, String> {
    let out = shell::run("taskkill.exe", &["/PID", &pid.to_string(), "/F"]);
    if out.ok {
        Ok(true)
    } else if crate::diag::process_image(pid).is_none() {
        Ok(false)
    } else {
        Err(tail(&out.text, 1))
    }
}

fn stop_processes(paths: &Paths, exe: &Path) -> Result<String, String> {
    stop_processes_of(paths, exe, true, &|| true)
}

/// At startup, before the supervisor runs: children of an earlier Konak run of this install that
/// are still alive (from a build without the job object, or a run killed before it existed).
pub fn stop_leftovers(paths: &Paths) -> Result<String, String> {
    stop_processes_of(paths, &std::env::current_exe().map_err(|e| e.to_string())?, false, &|| true)
}

/// `konak.exe --stop [<installed konak.exe>]`: stops that install's running Konak and its children,
/// and nothing else. Used by the NSIS installer before it overwrites the files of a running install;
/// it runs a copy of the new exe, so the old one never has to understand this flag.
pub fn parse_stop(args: &[String]) -> Option<Option<PathBuf>> {
    let i = args.iter().skip(1).position(|a| a == "--stop")? + 1;
    Some(args.get(i + 1).filter(|a| !a.starts_with("--")).map(PathBuf::from))
}

pub fn run_stop(target: Option<PathBuf>) -> i32 {
    let exe = target.or_else(|| std::env::current_exe().ok()).unwrap_or_default();
    let paths = Paths::for_uninstall(exe.parent().unwrap_or(Path::new(".")).to_path_buf());
    // An update must not cut a backup, restore, app install or update, or startup recovery in the middle: it waits, then
    // refuses (`hooks.nsh` aborts the installer on REFUSED_EXIT before any file is written).
    if let Err(e) = wait_for_backup(&paths, &exe, BACKUP_WAIT) {
        println!("Konak stop: refused: {e}");
        return REFUSED_EXIT;
    }
    match stop_processes(&paths, &exe) {
        Ok(s) => {
            println!("Konak stop: {s}");
            if stopped_konak(&s) { STOPPED_KONAK_EXIT } else { 0 }
        }
        Err(e) => {
            println!("Konak stop: FAILED: {e}");
            1
        }
    }
}

/// `--stop`'s exit code when it stopped the Konak app itself: the installer starts it again after
/// a silent update (`hooks.nsh`). 0 means nothing of the app was running.
pub const STOPPED_KONAK_EXIT: i32 = 10;

/// Whether `stop_processes`' report names the Konak app, not only its MCP servers (entries are
/// `<what> (<pid>)`; "already gone" counts too: it was running a moment ago).
fn stopped_konak(report: &str) -> bool {
    report.contains("konak (")
}

/// Konak only ever terminates or unregisters its own distros.
pub fn own_distro(name: &str) -> bool {
    name == "konak" || name.starts_with("konak-")
}

fn distro_cmd(paths: &Paths, verb: &str) -> Result<String, String> {
    let d = &paths.distro;
    if !own_distro(d) {
        return Err(format!("refusing to touch distro '{d}', it is not a Konak distro"));
    }
    if !crate::installer::distro_exists(d)? {
        return Ok(format!("distro '{d}' not found, nothing to do"));
    }
    let out = shell::run("wsl.exe", &[verb, d]);
    if out.ok {
        Ok(format!("wsl {verb} {d}: done"))
    } else {
        Err(format!("wsl {verb} {d}: {}", tail(&out.text, 2)))
    }
}

/// Run as root in Konak's distro before it is terminated. Waits for boot to finish first (a stopped
/// distro is started by this very call, and konak-boot.service then starts the containers), so no
/// container comes up after the stop. konak-boot.service is disabled, so a later boot of a distro
/// an uninstall kept starts no app; the marker tells the next Konak start (`boot-files.sh`) to
/// enable and start it again.
pub(crate) const STOP_CONTAINERS_SH: &str = r#"set -uo pipefail
timeout 120 systemctl is-system-running --wait >/dev/null 2>&1 || true
lib=${KONAK_LIB:-/usr/local/lib/konak}
if systemctl disable konak-boot.service >/dev/null 2>&1; then mkdir -p "$lib" && : > "$lib/boot-disabled-by-uninstall"; echo 'konak-boot.service disabled'; fi
command -v podman >/dev/null || { echo 'podman not installed, nothing to stop'; exit 0; }
err=$(mktemp)
# stdout has one line per stopped container; warnings (a container killed after the timeout) go to stderr.
if out=$(podman stop --all --time 15 2>"$err"); then echo "podman stop --all: $(printf '%s' "$out" | grep -c .) containers stopped"; else echo "podman stop --all failed: $out $(tr '\n' ' ' <"$err")"; rm -f "$err"; exit 1; fi
[ -s "$err" ] && echo "podman stop warnings: $(tr '\n' ' ' <"$err")"
rm -f "$err"
if out=$(podman network prune -f 2>&1); then echo "podman network prune: $(printf '%s' "$out" | grep -c .) networks removed"; else echo "podman network prune failed: $out"; exit 1; fi
"#;

/// Stops every container in Konak's distro so netavark removes its own port forwards, chains and
/// bridges from the WSL network namespace, which all distros share and which outlives the distro.
/// Terminating or unregistering it with containers running leaves them behind, and a dead
/// network's DNAT jump then black-holes the same port for a later install (spike finding N1).
fn stop_containers(paths: &Paths) -> Result<String, String> {
    let d = &paths.distro;
    if !own_distro(d) {
        return Err(format!("refusing to touch distro '{d}', it is not a Konak distro"));
    }
    if !crate::installer::distro_exists(d)? {
        return Ok(format!("distro '{d}' not found, nothing to do"));
    }
    let out = shell::distro_script(d, STOP_CONTAINERS_SH, &[]);
    let text = out.text.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join("; ");
    if out.ok {
        Ok(text)
    } else {
        Err(text)
    }
}

/// With `--purge`, before the distro goes: every app's mount units are stopped and removed and the
/// state store is unmounted and deleted (`storage.sh uninstall`), so no Windows folder is still
/// mounted in the distro when it is unregistered. Windows folders are only unmounted.
fn remove_app_storage(paths: &Paths) -> Result<String, String> {
    let d = &paths.distro;
    if !own_distro(d) {
        return Err(format!("refusing to touch distro '{d}', it is not a Konak distro"));
    }
    if !crate::installer::distro_exists(d)? {
        return Ok(format!("distro '{d}' not found, nothing to do"));
    }
    let out = shell::distro_script(d, crate::installer::STORAGE_SH, &["uninstall"]);
    let text = tail(&out.text, 3);
    if out.ok {
        Ok(text)
    } else {
        Err(text)
    }
}

/// The Windows folders a purge must never delete: the libraries, the content root and every app's
/// content folders named in its install record (read before the home, which holds the records,
/// is deleted).
fn kept_folders(paths: &Paths) -> Vec<PathBuf> {
    let mut kept = vec![paths.media.clone(), paths.photos.clone(), paths.data.clone()];
    for entry in std::fs::read_dir(paths.records_dir()).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(id) = name.strip_suffix(".json") else { continue };
        if let Ok(crate::records::Loaded::Known(r)) = crate::records::load(paths, id) {
            kept.extend(r.storage_paths.into_values().map(PathBuf::from));
        }
    }
    kept
}

/// The Run value is Konak's when it is `"<this exe>" --autostart`, as `register_autostart` writes it.
pub fn run_value_owned(reg_query: &str, exe: &Path) -> bool {
    reg_query
        .lines()
        .filter_map(|l| l.trim().strip_prefix("Konak")?.trim().strip_prefix("REG_SZ"))
        .any(|v| v.trim().strip_prefix('"').and_then(|v| v.split_once('"')).is_some_and(|(p, rest)| same_path(Path::new(p), exe) && rest.trim() == "--autostart"))
}

/// `remove_run_value`'s answer when the Run value is not this exe's.
pub(crate) const KEPT_ELSEWHERE: &str = "kept, it points elsewhere";

/// Also used by the Settings page's "start with Windows" switch.
pub(crate) fn remove_run_value(exe: &Path) -> Result<String, String> {
    let out = shell::run("reg.exe", &["query", RUN_KEY, "/v", "Konak"]);
    if !out.ok {
        return Ok("no Run value".into());
    }
    if !run_value_owned(&out.text, exe) {
        return Ok(format!("{KEPT_ELSEWHERE}: {}", tail(&out.text, 1).trim()));
    }
    let out = shell::run("reg.exe", &["delete", RUN_KEY, "/v", "Konak", "/f"]);
    if out.ok {
        Ok("removed".into())
    } else {
        Err(tail(&out.text, 2))
    }
}

/// Whether the root's thumbprint is in the current user's Root store (no dialog for reading).
fn root_trusted(paths: &Paths) -> Result<bool, String> {
    let cert = shell::ps_quote(&paths.ca_cert().to_string_lossy());
    let script = format!("$c = [Security.Cryptography.X509Certificates.X509Certificate2]::new({cert}); Test-Path ('Cert:\\CurrentUser\\Root\\' + $c.Thumbprint)");
    let out = shell::run("powershell.exe", &["-NoProfile", "-NonInteractive", "-Command", &script]);
    match out.text.trim() {
        "True" => Ok(true),
        "False" => Ok(false),
        _ => Err(format!("cannot read the certificate store: {}", tail(&out.text, 2))),
    }
}

fn remove_root(paths: &Paths) -> Result<String, String> {
    // Earlier roots whose key was lost too: the uninstall is the last chance to name them.
    let retired = crate::ca::untrust_retired(paths).map_err(|e| format!("an earlier root stays trusted: {e}"));
    match (remove_current_root(paths), retired) {
        (Ok(a), Ok(b)) => Ok(format!("{a}; {b}")),
        (a, b) => Err([a.err(), b.err()].into_iter().flatten().collect::<Vec<_>>().join("; ")),
    }
}

/// Whether the root is in the LocalMachine Root store (put there by hand or by another tool).
fn root_in_machine_store(paths: &Paths) -> bool {
    let cert = shell::ps_quote(&paths.ca_cert().to_string_lossy());
    let script = format!("$c = [Security.Cryptography.X509Certificates.X509Certificate2]::new({cert}); Test-Path ('Cert:\\LocalMachine\\Root\\' + $c.Thumbprint)");
    shell::run("powershell.exe", &["-NoProfile", "-NonInteractive", "-Command", &script]).text.trim() == "True"
}

fn remove_current_root(paths: &Paths) -> Result<String, String> {
    if !paths.ca_cert().exists() {
        return Ok("no root certificate in the Konak home".into());
    }
    if !root_trusted(paths)? {
        return Ok("not in the CurrentUser Root store".into());
    }
    // Windows asks the user to confirm; the call returns after the answer.
    crate::ca::untrust_on_this_pc(paths)?;
    if root_trusted(paths)? {
        // `Cert:\CurrentUser\Root` lists the machine's roots too, which Konak never writes.
        return Err(if root_in_machine_store(paths) {
            "still trusted: it is also in the machine's trusted roots (LocalMachine), which Konak never writes; remove it there by hand".into()
        } else {
            "still trusted (removal declined?)".into()
        });
    }
    Ok("removed from the CurrentUser Root store".into())
}

fn firewall_rule_count() -> Result<usize, String> {
    let out = shell::run("powershell.exe", &["-NoProfile", "-NonInteractive", "-Command", "@(Get-NetFirewallRule -Group Konak -ErrorAction SilentlyContinue).Count"]);
    out.text.trim().parse().map_err(|_| format!("cannot read firewall rules: {}", tail(&out.text, 2)))
}

/// One UAC prompt (the installer's launcher: exit code 1223 when declined); the elevated child only
/// removes the Konak group, with modules from PowerShell's own folder only.
fn firewall_removal_command() -> String {
    crate::installer::elevation_launcher(&crate::installer::elevated_encoded("Remove-NetFirewallRule -Group Konak"))
}

fn remove_firewall_rules() -> Result<String, String> {
    let n = firewall_rule_count()?;
    if n == 0 {
        return Ok("no Konak rules".into());
    }
    let out = shell::run("powershell.exe", &["-NoProfile", "-NonInteractive", "-Command", &firewall_removal_command()]);
    if out.code == Some(1223) {
        return Err("UAC prompt declined".into());
    }
    match firewall_rule_count()? {
        0 => Ok(format!("removed {n} rules")),
        left => Err(format!("{left} rules left: {}", tail(&out.text, 2))),
    }
}

/// Refuses to purge anything that is not the expected Konak home: never a drive root, never a folder
/// that holds the visible Media/Photos folders, the user profile, AppData or Temp, never a parent
/// of the install folder; and only the default home or a folder that has Konak's `state.json`.
pub fn purge_guard(home: &Path, default_home: &Path, has_state: bool, install_dir: &Path, keep: &[PathBuf]) -> Result<(), String> {
    let h = crate::settings::norm(home);
    if !home.is_absolute() || !h.contains('\\') || h.ends_with(':') {
        return Err(format!("{} is not a safe folder to delete", home.display()));
    }
    if let Some(k) = keep.iter().find(|k| !k.as_os_str().is_empty() && contains(home, k)) {
        return Err(format!("{} contains {}, which must be kept", home.display(), k.display()));
    }
    if !same_place(home, install_dir) && contains(home, install_dir) {
        return Err(format!("{} contains the install folder", home.display()));
    }
    if !same_place(home, default_home) && !has_state {
        return Err(format!("{} does not look like a Konak home (no state.json)", home.display()));
    }
    Ok(())
}

/// A registered distro's disk lives in the home, so the home is deleted only once the unregister
/// succeeded and WSL then certainly no longer lists the distro (`listed_after`). Any doubt skips it.
pub fn purge_allowed(unregister: &Result<String, String>, listed_after: Result<bool, String>) -> Result<(), String> {
    if unregister.is_err() {
        return Err("skipped, the distro may still be registered".into());
    }
    match listed_after {
        Ok(false) => Ok(()),
        Ok(true) => Err("skipped, the distro is still registered".into()),
        Err(e) => Err(format!("skipped, could not confirm the distro is unregistered: {e}")),
    }
}

/// Deletes the Konak home. When the home is also the install folder, the installed files
/// (this exe, the uninstaller, bundled binaries) stay for the NSIS uninstaller to remove.
fn purge_home(paths: &Paths, exe: &Path) -> Result<String, String> {
    let home = &paths.home;
    if !home.exists() {
        return Ok(format!("{} not found, nothing to do", home.display()));
    }
    let env = |k: &str| std::env::var(k).map(PathBuf::from).unwrap_or_default();
    let install_dir = exe.parent().unwrap_or(Path::new("")).to_path_buf();
    let default_home = env("LOCALAPPDATA").join("Konak");
    let mut keep = kept_folders(paths);
    keep.extend([env("USERPROFILE"), env("LOCALAPPDATA"), env("APPDATA"), env("TEMP"), env("SystemRoot")]);
    purge_guard(home, &default_home, paths.state_file().exists(), &install_dir, &keep)?;
    let installed: Vec<PathBuf> = if same_path(home, &install_dir) {
        [exe.to_path_buf(), install_dir.join("uninstall.exe"), paths.bin.clone()].into()
    } else {
        vec![]
    };
    let mut errors = vec![];
    for entry in std::fs::read_dir(home).map_err(|e| e.to_string())?.flatten() {
        let p = entry.path();
        if installed.iter().any(|i| same_path(i, &p)) {
            continue;
        }
        let r = if entry.file_type().is_ok_and(|t| t.is_dir()) { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) };
        if let Err(e) = r {
            errors.push(format!("{}: {e}", p.display()));
        }
    }
    if installed.is_empty() {
        if let Err(e) = std::fs::remove_dir(home) {
            errors.push(format!("{}: {e}", home.display()));
        }
    }
    if !errors.is_empty() {
        Err(errors.join("; "))
    } else if installed.is_empty() {
        Ok(format!("deleted {}", home.display()))
    } else {
        Ok(format!("deleted the data in {}, installed files left to the uninstaller", home.display()))
    }
}

/// How long an uninstall waits for a running backup, restore, app install or update to end: what a user sits through
/// (the NSIS hook says so before it starts waiting).
const BACKUP_WAIT: std::time::Duration = std::time::Duration::from_secs(3 * 60);

/// The exit code of an uninstall refused because a backup, restore, app install or update still runs. `hooks.nsh`
/// aborts the uninstaller on it, so no file is deleted and the uninstall entry stays.
pub const REFUSED_EXIT: i32 = 3;

/// Waits until no backup, restore, app install or update runs in the Konak being uninstalled; an error (and nothing
/// changed) when one still runs after `max`.
fn wait_for_backup(paths: &Paths, exe: &Path, max: std::time::Duration) -> Result<String, String> {
    let t0 = std::time::Instant::now();
    loop {
        match crate::backup::running_elsewhere(paths, exe) {
            None if t0.elapsed().as_secs() < 1 => return Ok("none running".into()),
            None => return Ok(format!("waited {} s for it to end", t0.elapsed().as_secs())),
            Some((pid, op)) if t0.elapsed() >= max => return Err(format!("a {op} still runs in Konak (pid {pid}); nothing was changed, uninstall again once it is done")),
            Some(_) => std::thread::sleep(std::time::Duration::from_secs(5)),
        }
    }
}

/// Waits up to `max` for a backup, restore, app install or update in the Konak being uninstalled; `Some(REFUSED_EXIT)`
/// (and nothing changed) when one still runs: stopping Konak now would cut it in the middle.
fn refuse_while_busy(paths: &Paths, exe: &Path, max: std::time::Duration, r: &mut Report) -> Option<i32> {
    let o = wait_for_backup(paths, exe, max);
    let busy = o.is_err();
    r.step("backup or restore", o);
    if !busy {
        return None;
    }
    Some(refused(r))
}

/// Ends an uninstall that changed nothing: prints the summary and returns `REFUSED_EXIT`.
fn refused(r: &mut Report) -> i32 {
    let summary = format!("Konak uninstall refused\n{}\nlog: {}", r.summary.join("\n"), r.log_path.display());
    r.log("refused");
    println!("{summary}");
    REFUSED_EXIT
}

/// How many times in a row the stop may find a run that started since the wait.
const STOP_TRIES: u32 = 3;

/// Waits for a running backup, restore, app install or update (`wait`: `refuse_while_busy`), then stops Konak's
/// processes (`stop`). A run that starts between the wait and the kill is not cut: the stop finds it and the wait
/// starts again, `STOP_TRIES` times at most; then the uninstall is refused like a run that does not end.
/// `Err(code)`: refused, nothing was changed.
fn stop_when_idle(r: &mut Report, wait: &mut dyn FnMut(&mut Report) -> Option<i32>, stop: &mut dyn FnMut() -> Result<String, String>) -> Result<Result<String, String>, i32> {
    let mut tries = 0;
    loop {
        if let Some(code) = wait(r) {
            return Err(code);
        }
        tries += 1;
        match stop() {
            Err(e) if e == RUN_STARTED && tries < STOP_TRIES => r.log(&format!("processes: {e}; waiting for it")),
            Err(e) if e == RUN_STARTED => {
                r.step("processes", Err(format!("{e}, {tries} times in a row; nothing was changed, uninstall again once it is done")));
                return Err(refused(r));
            }
            o => return Ok(o),
        }
    }
}

/// Runs the uninstall and returns the process exit code.
pub fn run(opts: Opts) -> i32 {
    let exe = std::env::current_exe().unwrap_or_default();
    let paths = Paths::for_uninstall(exe.parent().unwrap_or(Path::new(".")).to_path_buf());
    let log_path = std::env::temp_dir().join(format!("konak-uninstall-{}.log", crate::installer::now()));
    let file = std::fs::File::create(&log_path).ok();
    let mut r = Report { file, log_path, summary: vec![], failed: false };
    r.log(&format!("uninstall: purge={} silent={} exe={} home={} distro={}", opts.purge, opts.silent, exe.display(), paths.home.display(), paths.distro));

    // Read before a purge deletes the home, which holds the install records.
    let kept = kept_folders(&paths);
    let o = stop_when_idle(&mut r, &mut |r| refuse_while_busy(&paths, &exe, BACKUP_WAIT, r), &mut || {
        stop_processes_of(&paths, &exe, true, &|| crate::backup::running_elsewhere(&paths, &exe).is_none())
    });
    let o = match o {
        Ok(o) => o,
        Err(code) => return code,
    };
    r.step("processes", o);
    let o = stop_containers(&paths);
    r.step("containers", o);
    if opts.purge {
        let o = remove_app_storage(&paths);
        r.step("app storage", o);
    }
    let o = distro_cmd(&paths, "--terminate");
    r.step("distro terminate", o);
    if skip_elevation() {
        for s in ["autostart", "root certificate", "firewall"] {
            r.step(s, Ok("skipped (KONAK_SKIP_ELEVATION=1)".into()));
        }
    } else {
        let o = remove_run_value(&exe);
        r.step("autostart", o);
        if opts.silent {
            for s in ["root certificate", "firewall"] {
                r.step(s, Ok("left behind (silent uninstall: it needs a Windows dialog or a UAC prompt)".into()));
            }
        } else {
            let o = remove_root(&paths);
            r.step("root certificate", o);
            let o = remove_firewall_rules();
            r.step("firewall", o);
        }
    }
    if opts.purge {
        let o = distro_cmd(&paths, "--unregister");
        let listed_after = if o.is_ok() { crate::installer::distro_exists(&paths.distro) } else { Ok(true) };
        let allowed = purge_allowed(&o, listed_after);
        r.step("distro unregister", o);
        let o = allowed.and_then(|()| purge_home(&paths, &exe));
        r.step("konak home", o);
    } else {
        r.step("konak home", Ok(format!("kept {}", paths.home.display())));
    }
    let mut folders: Vec<String> = vec![];
    for p in &kept {
        let line = format!("{} {}", if p.exists() { "kept" } else { "not present:" }, p.display());
        if !folders.contains(&line) {
            folders.push(line);
        }
    }
    r.step("user folders (libraries, app folders)", Ok(folders.join("; ")));

    let summary = format!("Konak uninstall {}\n{}\nlog: {}", if r.failed { "finished with errors" } else { "done" }, r.summary.join("\n"), r.log_path.display());
    r.log("done");
    println!("{summary}");
    i32::from(r.failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The processes are killed only if no backup, restore, install or update started since the
    /// uninstall stopped waiting (the process list takes a while): one that did is not cut, and the
    /// uninstall waits for it again.
    #[test]
    fn processes_are_not_killed_once_a_run_started() {
        let killed = std::cell::RefCell::new(vec![]);
        let kill = |pid: u32| {
            killed.borrow_mut().push(pid);
            Ok(true)
        };
        let targets = || vec![(7, "konak"), (8, "caddy")];
        assert_eq!(kill_targets(targets(), &|| false, &kill), Err(RUN_STARTED.to_string()));
        assert!(killed.borrow().is_empty());
        assert_eq!(kill_targets(targets(), &|| true, &kill), Ok("stopped konak (7), caddy (8)".to_string()));
        assert_eq!(*killed.borrow(), [7, 8]);
    }

    /// A run that keeps starting between the wait and the kill is never cut: when the tries run out the uninstall
    /// is refused (the code the NSIS hook aborts on) and stops before it changes anything.
    #[test]
    fn an_uninstall_is_refused_when_runs_keep_starting() {
        let report = || Report { file: None, log_path: PathBuf::from("x.log"), summary: vec![], failed: false };
        let (waits, stops) = (std::cell::Cell::new(0), std::cell::Cell::new(0));
        let mut r = report();
        let o = stop_when_idle(&mut r, &mut |_| {
            waits.set(waits.get() + 1);
            None
        }, &mut || {
            stops.set(stops.get() + 1);
            Err(RUN_STARTED.into())
        });
        assert_eq!(o, Err(REFUSED_EXIT));
        assert_eq!((waits.get(), stops.get()), (STOP_TRIES, STOP_TRIES));
        let last = r.summary.last().expect("the refusal is in the summary");
        assert!(last.starts_with("processes: FAILED") && last.contains("nothing was changed"), "{last}");
        // A run that ends in time: the next try stops the processes and the uninstall goes on.
        stops.set(0);
        let mut r = report();
        let o = stop_when_idle(&mut r, &mut |_| None, &mut || {
            stops.set(stops.get() + 1);
            if stops.get() < STOP_TRIES { Err(RUN_STARTED.into()) } else { Ok("stopped konak (7)".into()) }
        });
        assert_eq!(o, Ok(Ok("stopped konak (7)".into())));
        // A wait that refuses ends it at once, before any stop.
        stops.set(0);
        let o = stop_when_idle(&mut report(), &mut |_| Some(REFUSED_EXIT), &mut || {
            stops.set(stops.get() + 1);
            Ok(String::new())
        });
        assert_eq!((o, stops.get()), (Err(REFUSED_EXIT), 0));
    }

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    /// A root Konak just made is in neither store; the machine-store read answers (no dialog).
    #[test]
    fn a_new_root_is_not_in_the_machine_store() {
        let paths = crate::settings::tests::temp_paths("uninstall-lm-root");
        crate::ca::ensure(&paths).unwrap();
        let (machine, user) = (root_in_machine_store(&paths), root_trusted(&paths));
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(!machine);
        assert_eq!(user, Ok(false));
    }

    #[test]
    fn an_uninstall_waits_for_a_running_backup() {
        let paths = crate::settings::tests::temp_paths("uninstall-wait");
        // No marker, or one of a process that is gone: nothing to wait for.
        let none = wait_for_backup(&paths, Path::new(r"C:\x\konak.exe"), std::time::Duration::ZERO);
        std::fs::write(paths.home.join("op-running.json"), r#"{"pid":4294967295,"op":"restore"}"#).unwrap();
        let gone = wait_for_backup(&paths, Path::new(r"C:\x\konak.exe"), std::time::Duration::ZERO);
        // A live process of that exe holds it (ping stands in for Konak).
        let mut child = shell::hidden("ping.exe").args(["-n", "30", "127.0.0.1"]).stdout(std::process::Stdio::null()).spawn().unwrap();
        let image = crate::diag::process_image(child.id()).unwrap();
        std::fs::write(paths.home.join("op-running.json"), format!(r#"{{"pid":{},"op":"restore"}}"#, child.id())).unwrap();
        let busy = wait_for_backup(&paths, Path::new(&image), std::time::Duration::ZERO);
        let other_exe = wait_for_backup(&paths, Path::new(r"C:\x\konak.exe"), std::time::Duration::ZERO);
        let report = || Report { file: None, log_path: PathBuf::from("x.log"), summary: vec![], failed: false };
        let refused = refuse_while_busy(&paths, Path::new(&image), std::time::Duration::ZERO, &mut report());
        let not_refused = refuse_while_busy(&paths, Path::new(r"C:\x\konak.exe"), std::time::Duration::ZERO, &mut report());
        let _ = child.kill();
        let _ = child.wait();
        // The marker a run writes is removed when the run ends.
        let marker = crate::backup::RunMarker::new(&paths, "backup");
        let written = paths.home.join("op-running.json").is_file();
        drop(marker);
        let removed = !paths.home.join("op-running.json").exists();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(none.unwrap(), "none running");
        assert_eq!(gone.unwrap(), "none running");
        let e = busy.unwrap_err();
        assert!(e.contains("a restore still runs") && e.contains("nothing was changed"), "{e}");
        assert!(other_exe.is_ok(), "another program with that pid is not Konak");
        assert!(written && removed);
        // Refused with the code the NSIS hook aborts on (not 1, which it would ignore).
        assert_eq!((refused, not_refused), (Some(REFUSED_EXIT), None));
    }

    /// An app install in another Konak process is waited for like a backup: `--stop` (an update of
    /// Konak) and `--uninstall` never cut it in the middle. Installs run beside each other and
    /// beside a backup, so their marker is its own and stays while any install of the process runs.
    #[test]
    fn an_install_is_waited_for() {
        let paths = crate::settings::tests::temp_paths("uninstall-install");
        let mut child = shell::hidden("ping.exe").args(["-n", "30", "127.0.0.1"]).stdout(std::process::Stdio::null()).spawn().unwrap();
        let image = crate::diag::process_image(child.id()).unwrap();
        std::fs::write(paths.home.join("install-running.json"), format!(r#"{{"pid":{},"op":"install"}}"#, child.id())).unwrap();
        let busy = wait_for_backup(&paths, Path::new(&image), std::time::Duration::ZERO);
        let _ = child.kill();
        let _ = child.wait();
        std::fs::remove_file(paths.home.join("install-running.json")).unwrap();
        // Two installs of this process: the marker stays until the last one ends, in any order.
        let first = crate::backup::InstallMarker::new(&paths);
        let second = crate::backup::InstallMarker::new(&paths);
        drop(first);
        let while_second = paths.home.join("install-running.json").is_file();
        drop(second);
        let after = paths.home.join("install-running.json").exists();
        let _ = std::fs::remove_dir_all(&paths.home);
        let e = busy.unwrap_err();
        assert!(e.contains("install still runs"), "{e}");
        assert!(while_second && !after);
    }

    #[test]
    fn the_nsis_uninstaller_stops_when_the_cleanup_is_refused() {
        let hooks = include_str!("../windows/hooks.nsh");
        let pre = &hooks[hooks.find("!macro NSIS_HOOK_PREUNINSTALL").unwrap()..];
        let after_exec = &pre[pre.find("ExecWait '\"$INSTDIR\\${MAINBINARYNAME}.exe\" --uninstall$R9' $R7").unwrap()..];
        let check = after_exec.find(&format!("${{If}} $R7 = {REFUSED_EXIT}")).expect("the hook checks the refused code");
        let abort = after_exec[check..].find("Abort").expect("and aborts");
        assert!(after_exec[check..check + abort].contains("SetErrorLevel 3"), "a silent run ends with exit code 3");
        assert!(after_exec.find("!macroend").unwrap() > check + abort, "inside the uninstall hook");
        assert!(BACKUP_WAIT <= std::time::Duration::from_secs(5 * 60), "a wait a user sits through");
        assert!(pre.contains("waits up to 3 minutes") && BACKUP_WAIT == std::time::Duration::from_secs(180), "the hook says how long it waits");
    }

    #[test]
    fn parses_uninstall_flags() {
        assert_eq!(parse(&args(&["konak.exe"])), None);
        assert_eq!(parse(&args(&["konak.exe", "--autostart"])), None);
        assert_eq!(parse(&args(&["konak.exe", "--uninstall"])), Some(Opts { purge: false, silent: false }));
        assert_eq!(parse(&args(&["konak.exe", "--uninstall", "--purge"])), Some(Opts { purge: true, silent: false }));
        assert_eq!(parse(&args(&["konak.exe", "--purge", "--uninstall"])), Some(Opts { purge: true, silent: false }));
        assert_eq!(parse(&args(&["konak.exe", "--uninstall", "--silent"])), Some(Opts { purge: false, silent: true }));
        // --purge alone does nothing; argv[0] is never a flag.
        assert_eq!(parse(&args(&["konak.exe", "--purge"])), None);
        assert_eq!(parse(&args(&["--uninstall"])), None);
    }

    #[test]
    fn parses_stop_flag() {
        assert_eq!(parse_stop(&args(&["konak.exe"])), None);
        assert_eq!(parse_stop(&args(&["konak.exe", "--uninstall"])), None);
        assert_eq!(parse_stop(&args(&["konak.exe", "--stop"])), Some(None));
        assert_eq!(parse_stop(&args(&["konak-stop.exe", "--stop", r"C:\K\konak.exe"])), Some(Some(PathBuf::from(r"C:\K\konak.exe"))));
        assert_eq!(parse_stop(&args(&["--stop"])), None);
    }

    #[test]
    fn run_value_ownership() {
        let exe = Path::new(r"C:\Users\u\AppData\Local\Konak\konak.exe");
        let q = |v: &str| format!("\r\nHKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\Run\r\n    Konak    REG_SZ    {v}\r\n\r\n");
        assert!(run_value_owned(&q(r#""C:\Users\u\AppData\Local\Konak\konak.exe" --autostart"#), exe));
        assert!(run_value_owned(&q(r#""c:\users\u\appdata\local\konak\KONAK.EXE" --autostart"#), exe));
        assert!(!run_value_owned(&q(r#""D:\dev\target\release\konak.exe" --autostart"#), exe));
        assert!(!run_value_owned(&q(r#""C:\Users\u\AppData\Local\Konak\konak.exe" --other"#), exe));
        assert!(!run_value_owned(&q(r#"C:\Users\u\AppData\Local\Konak\konak.exe --autostart"#), exe));
        assert!(!run_value_owned("ERROR: The system was unable to find the specified registry key or value.", exe));
        // Another value whose name merely starts with Konak.
        let helper = q(r#""C:\Users\u\AppData\Local\Konak\konak.exe" --autostart"#).replace("Konak    REG_SZ", "KonakHelper    REG_SZ");
        assert!(!run_value_owned(&helper, exe));
    }

    #[test]
    fn purge_guard_refuses_unsafe_folders() {
        let p = PathBuf::from;
        let default = p(r"C:\Users\u\AppData\Local\Konak");
        let install = p(r"C:\Users\u\AppData\Local\Konak");
        let keep = [p(r"C:\Users\u\Konak\Media"), p(r"C:\Users\u\Konak\Photos"), p(r"C:\Users\u"), p(r"C:\Users\u\AppData\Local"), p(r"C:\Users\u\AppData\Local\Temp")];
        let g = |home: &str, has_state: bool| purge_guard(Path::new(home), &default, has_state, &install, &keep);
        // The default home, which is also the install folder.
        assert!(g(r"C:\Users\u\AppData\Local\Konak", false).is_ok());
        assert!(g(r"c:/users/u/appdata/local/konak/", false).is_ok());
        // A dev home only with Konak's state file.
        assert!(g(r"C:\Users\u\AppData\Local\Temp\konak-dev", true).is_ok());
        assert!(g(r"C:\Users\u\AppData\Local\Temp\konak-dev", false).is_err());
        // Never a root, the profile, AppData, Temp, or anything holding the visible folders.
        for bad in [r"C:\", r"C:", r"C:\Users", r"C:\Users\u", r"C:\Users\u\Konak", r"C:\Users\u\Konak\Media", r"C:\Users\u\AppData\Local", r"C:\Users\u\AppData\Local\Temp", r"relative\konak"] {
            assert!(g(bad, true).is_err(), "{bad}");
        }
        // Never a parent of the install folder.
        let other_install = p(r"D:\Apps\Konak\bin");
        assert!(purge_guard(Path::new(r"D:\Apps\Konak"), &default, true, &other_install, &keep).is_err());
    }

    /// A kept folder spelled through a junction into the home (made or not yet) refuses the purge.
    #[test]
    fn purge_guard_sees_a_kept_folder_through_a_junction() {
        let base = std::env::temp_dir().join(format!("konak-purge-junction-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (home, j) = (base.join("home"), base.join("j"));
        std::fs::create_dir_all(&home).unwrap();
        let made = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&j).arg(&home).output().unwrap();
        let guard = purge_guard(&home, &home, true, Path::new(r"C:\Program Files\Konak"), &[j.join("cloud")]);
        let _ = std::fs::remove_dir_all(&base);
        assert!(made.status.success(), "{made:?}");
        assert!(guard.is_err(), "{guard:?}");
    }

    /// A purge never deletes a Windows folder an app uses: the libraries, the content root and every
    /// app's content folders (from the install records, which are in the home being purged) are
    /// kept, so a home that holds one of them is refused as a whole.
    #[test]
    fn uninstall_keeps_every_windows_folder_of_the_apps() {
        let mut paths = crate::settings::tests::temp_paths("uninstall-kept");
        let outside = std::env::temp_dir().join("konak-uninstall-kept-folders");
        (paths.media, paths.photos, paths.data) = (outside.join("Media"), outside.join("Photos"), outside.join("Data"));
        let install = Path::new(r"C:\Program Files\Konak");
        let mut rec = crate::records::from_catalog(crate::catalog::get("nextcloud").unwrap());
        let elsewhere = outside.join("cloud").to_string_lossy().into_owned();
        rec.storage_paths = [("NC_FILES".to_string(), elsewhere.clone())].into_iter().collect();
        crate::records::save(&paths, &rec).unwrap();
        let kept_outside = kept_folders(&paths);
        let guard_outside = purge_guard(&paths.home, &paths.home, true, install, &kept_outside);
        let inside = paths.home.join("cloud-files").to_string_lossy().into_owned();
        rec.storage_paths = [("NC_FILES".to_string(), inside.clone())].into_iter().collect();
        crate::records::save(&paths, &rec).unwrap();
        let kept = kept_folders(&paths);
        let guard = purge_guard(&paths.home, &paths.home, true, install, &kept);
        let _ = std::fs::remove_dir_all(&paths.home);
        for f in [&paths.media, &paths.photos, &paths.data, &PathBuf::from(&elsewhere)] {
            assert!(kept_outside.contains(f), "{} in {kept_outside:?}", f.display());
        }
        assert!(guard_outside.is_ok(), "{guard_outside:?}");
        assert!(kept.contains(&PathBuf::from(&inside)), "{kept:?}");
        assert!(guard.is_err(), "a content folder inside the home refuses the purge");
        // The app storage step runs only for Konak's own distro.
        let mut other = paths.clone();
        other.distro = "Ubuntu".into();
        assert!(remove_app_storage(&other).is_err());
    }

    #[test]
    fn owned_processes_match_path_and_command_line() {
        let base = PathBuf::from(r"C:\Users\u\AppData\Local\Konak");
        let paths = Paths { home: base.clone(), distro: "konak".into(), bin: base.join("bin"), media: base.join("m"), photos: base.join("p"), data: base.join("d") };
        let exe = base.join("konak.exe");
        let wsl = Path::new(r"C:\Windows\System32\wsl.exe");
        let proc_ = |pid, path: &str, cmd: &str| Proc { process_id: pid, executable_path: Some(path.into()), command_line: Some(cmd.into()) };
        let procs = [
            proc_(1, r"C:\Users\u\AppData\Local\Konak\konak.exe", r#""C:\Users\u\AppData\Local\Konak\konak.exe" --uninstall"#),
            proc_(2, r"C:\Users\u\AppData\Local\Konak\konak.exe", r#""C:\Users\u\AppData\Local\Konak\konak.exe" --autostart"#),
            proc_(3, r"C:\Users\u\AppData\Local\Konak\bin\caddy.exe", r#"C:\Users\u\AppData\Local\Konak\bin\caddy.exe run --config C:\Users\u\AppData\Local\Konak\Caddyfile --adapter caddyfile"#),
            proc_(4, r"C:\Users\u\AppData\Local\Konak\bin\mdns-responder.exe", r#"mdns-responder.exe 192.168.1.5 86400 konak,jellyfin"#),
            proc_(5, r"C:\Windows\System32\wsl.exe", "wsl.exe -d konak -u root -- sleep infinity"),
            // Same names, not ours: another Caddy, the spike's distro keepalive, a Konak dev build.
            proc_(6, r"C:\tools\caddy.exe", r#"caddy.exe run --config C:\Users\u\AppData\Local\Konak\Caddyfile"#),
            proc_(7, r"C:\Windows\System32\wsl.exe", "wsl.exe -d konak-podman -u root -- sleep infinity"),
            proc_(8, r"J:\dev\target\release\konak.exe", "konak.exe"),
            proc_(9, r"C:\Users\u\AppData\Local\Konak\bin\caddy.exe", r#"caddy.exe run --config D:\elsewhere\Caddyfile"#),
            proc_(10, r"C:\Windows\System32\wsl.exe", "wsl.exe -d konak"),
            Proc { process_id: 11, executable_path: None, command_line: None },
        ];
        let got = owned_processes(&procs, 1, &exe, &paths, wsl);
        assert_eq!(got, vec![(2, "konak"), (3, "caddy"), (4, "mdns-responder"), (5, "wsl keepalive")]);
        assert!(stopped_konak("stopped konak (2), caddy (3)") && stopped_konak("stopped caddy (3); already gone konak (2)"));
        assert!(!stopped_konak("stopped konak mcp (9), caddy (3)") && !stopped_konak("nothing running"), "an MCP server alone is not the app");
    }

    #[test]
    fn killing_a_process_that_is_already_gone_succeeds() {
        // A live process this test started: stopped.
        let mut live = shell::hidden("ping.exe").args(["-n", "30", "127.0.0.1"]).spawn().unwrap();
        assert_eq!(kill(live.id()), Ok(true));
        let _ = live.wait();
        // One that has exited (as the job object leaves Konak's children): already gone, not an error.
        // Its handle stays open until the kill: Windows reuses no pid while a handle to it is open,
        // so the kill never meets (and stops) another process that got the pid meanwhile.
        let mut done = shell::hidden("cmd.exe").args(["/c", "exit 0"]).spawn().unwrap();
        let pid = done.id();
        done.wait().unwrap();
        let gone = kill(pid);
        drop(done);
        assert_eq!(gone, Ok(false));
    }

    #[test]
    fn the_home_is_purged_only_when_the_distro_is_certainly_gone() {
        let done: Result<String, String> = Ok("wsl --unregister konak: done".into());
        let not_found: Result<String, String> = Ok("distro 'konak' not found, nothing to do".into());
        assert_eq!(purge_allowed(&done, Ok(false)), Ok(()));
        assert_eq!(purge_allowed(&not_found, Ok(false)), Ok(()));
        assert_eq!(purge_allowed(&done, Ok(true)).unwrap_err(), "skipped, the distro is still registered");
        // WSL could not be asked (hung or updating service): never delete the disk on a guess.
        let doubt = purge_allowed(&done, Err("cannot tell".into())).unwrap_err();
        assert!(doubt.starts_with("skipped, could not confirm the distro is unregistered") && doubt.contains("cannot tell"), "{doubt}");
        assert!(purge_allowed(&Err("cannot tell whether WSL distro 'konak' is registered".into()), Ok(false)).is_err());
    }

    #[test]
    fn only_konak_distros() {
        assert!(own_distro("konak") && own_distro("konak-nonexistent"));
        assert!(!own_distro("Ubuntu-24.04") && !own_distro("docker-desktop") && !own_distro("konakx") && !own_distro(""));
        // Refused before any wsl.exe call.
        let p = |d: &str| Paths { home: PathBuf::from(r"C:\k"), distro: d.into(), bin: PathBuf::from(r"C:\k\bin"), media: PathBuf::new(), photos: PathBuf::new(), data: PathBuf::new() };
        assert!(stop_containers(&p("Ubuntu-24.04")).unwrap_err().contains("not a Konak distro"));
    }

    /// A typographic apostrophe in the Konak home (a user `O’Brien`) does not break the read of
    /// the trust store.
    #[test]
    fn root_trusted_reads_a_path_with_a_typographic_apostrophe() {
        let home = std::env::temp_dir().join(format!("konak-un-O\u{2019}Brien-{}", std::process::id()));
        let paths = Paths { home: home.clone(), distro: String::new(), bin: home.clone(), media: home.clone(), photos: home.clone(), data: home.clone() };
        std::fs::create_dir_all(paths.ca_dir()).unwrap();
        std::fs::write(paths.ca_cert(), crate::ca::generate_root("Konak Test CA").unwrap().cert_pem).unwrap();
        let trusted = root_trusted(&paths);
        let machine = root_in_machine_store(&paths);
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(trusted, Ok(false));
        assert!(!machine);
    }

    /// The uninstall's elevated step: PowerShell by its full path, and modules only from
    /// PowerShell's own folder (see `installer::elevated_encoded`).
    #[test]
    fn the_elevated_firewall_removal_loads_only_system_modules() {
        use base64::Engine;
        let cmd = firewall_removal_command();
        let ps = shell::system_tool("powershell.exe").to_string_lossy().into_owned();
        assert!(cmd.contains(&format!("-FilePath '{ps}' -Verb RunAs")), "{cmd}");
        let encoded = cmd.split_once("-EncodedCommand ").map(|(_, r)| r.split('\'').next().unwrap_or_default()).unwrap_or_else(|| panic!("no -EncodedCommand: {cmd}"));
        let bytes = base64::engine::general_purpose::STANDARD.decode(encoded).unwrap();
        let text = String::from_utf16(&bytes.chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>()).unwrap();
        assert_eq!(text, "$env:PSModulePath = \"$PSHOME\\Modules\"\nRemove-NetFirewallRule -Group Konak");
    }
}
