//! Read-only facts and the spike checks behind the MCP tools (`mcp.rs`). Nothing here changes the
//! system or fixes anything. Any `wsl -d <distro>` starts a stopped distro, so every command inside
//! the distro is gated on `distro().running` (checked with `wsl -l`, which starts nothing).

use crate::installer::now;
use crate::paths::Paths;
use crate::services::WebPorts;
use crate::shell::{self, tail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

const NET_PS1: &str = include_str!("../scripts/net-check.ps1");
/// The supervisor writes its heartbeat every 10 s; older than this means it is not running.
pub const HEARTBEAT_STALE_S: u64 = 60;

/// wsl.exe output: UTF-16LE from some builds and messages even with `WSL_UTF8`, UTF-8 otherwise.
pub fn decode_wsl(bytes: &[u8]) -> String {
    let n16 = bytes.len() / 2;
    let zero_high = bytes.iter().skip(1).step_by(2).filter(|&&b| b == 0).count();
    let text = if bytes.len() >= 2 && bytes.len().is_multiple_of(2) && zero_high * 2 >= n16 {
        let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|&c| u16::from_le_bytes(c)).collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    };
    text.replace(['\u{feff}', '\0'], "")
}

/// `wsl -l -v` rows as (name, state, version). The header is the row whose last column is not a
/// number, so localized headers and state words do not matter.
pub fn parse_list_v(text: &str) -> Vec<(String, String, u8)> {
    text.lines()
        .filter_map(|l| {
            let cols: Vec<&str> = l.trim().trim_start_matches('*').split_whitespace().collect();
            let version = cols.last()?.parse().ok()?;
            (cols.len() >= 3).then(|| (cols[0].to_string(), cols[1..cols.len() - 1].join(" "), version))
        })
        .collect()
}

/// `wsl -l --running -q`: one distro name per line.
pub fn parse_running(text: &str) -> Vec<String> {
    text.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect()
}

#[derive(Serialize, Clone, Debug, PartialEq, Default)]
pub struct Distro {
    pub name: String,
    pub exists: bool,
    pub running: bool,
    /// State word as wsl prints it (may be localized).
    pub state: Option<String>,
    pub version: Option<u8>,
}

/// How long a `wsl -l` may take: a hung WSL service never answers it.
const WSL_LIST_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

/// `Distro::state` when `wsl -l` did not answer within `WSL_LIST_LIMIT`.
pub const NOT_RESPONDING: &str = "not responding";

/// wsl.exe's success and stdout; `None` when it did not answer in time.
fn wsl_text(args: &[&str], limit: std::time::Duration) -> Option<(bool, String)> {
    match shell::output_within(shell::hidden("wsl.exe").args(args), limit)? {
        Ok(o) => Some((o.status.success(), decode_wsl(&o.stdout))),
        Err(_) => Some((false, String::new())),
    }
}

/// Konak's distro state. "Running" comes from `--running -q`, which is not localized. A WSL that
/// does not answer is told as such (`NOT_RESPONDING`), not as a missing distro.
pub fn distro(paths: &Paths) -> Distro {
    distro_within(paths, WSL_LIST_LIMIT)
}

fn distro_within(paths: &Paths, limit: std::time::Duration) -> Distro {
    let name = paths.distro.clone();
    let hung = || Distro { name: name.clone(), exists: true, running: false, state: Some(NOT_RESPONDING.into()), version: None };
    let Some((_, list)) = wsl_text(&["-l", "-v"], limit) else { return hung() };
    let row = parse_list_v(&list).into_iter().find(|r| r.0.eq_ignore_ascii_case(&name));
    let Some((ok, running)) = wsl_text(&["-l", "--running", "-q"], limit) else { return hung() };
    let running = ok && parse_running(&running).iter().any(|n| n.eq_ignore_ascii_case(&name));
    Distro { exists: row.is_some(), running, state: row.as_ref().map(|r| r.1.clone()), version: row.map(|r| r.2), name }
}

impl Distro {
    /// Running, or not known because WSL did not answer (`NOT_RESPONDING`): secret values must then
    /// still be read (with a limit, failing closed) before any text leaves Konak.
    pub fn may_be_running(&self) -> bool {
        self.running || self.state.as_deref() == Some(NOT_RESPONDING)
    }
}

pub fn not_running(d: &Distro) -> String {
    if d.state.as_deref() == Some(NOT_RESPONDING) {
        format!("WSL is not responding: `wsl -l` did not answer within {} s; Konak's distro is treated as not running", WSL_LIST_LIMIT.as_secs())
    } else if d.exists {
        format!("distro not running: {} (left stopped; Konak's tray app starts it)", d.name)
    } else {
        format!("distro not running: {} does not exist", d.name)
    }
}

#[derive(Deserialize, Serialize, Default, Clone, Debug)]
pub struct Pids {
    pub keepalive: Option<u32>,
    pub caddy: Option<u32>,
    pub mdns: Option<u32>,
}

/// The supervisor heartbeat (`supervisor.json`, written by `services.rs`).
#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct Heartbeat {
    pub last_tick_unix: u64,
    pub lan_ip: Option<String>,
    #[serde(default)]
    pub names: Vec<String>,
    #[serde(default)]
    pub pids: Pids,
    #[serde(default)]
    pub https_available: bool,
    #[serde(default)]
    pub caddy_failures: u32,
    /// Ports Caddy serves on; heartbeats from before the port fallback were always 80/443.
    #[serde(default)]
    pub web_ports: WebPorts,
    #[serde(default)]
    pub port80_owner: Option<String>,
    /// Caddy and mDNS kept off the LAN until Repair (Konak's firewall rules are missing).
    #[serde(default)]
    pub lan_blocked: bool,
    /// Apps whose IP site Caddy runs without (one of their addresses was held at its start), until
    /// the next config; their IP address is not shown (`apps::live_lan_url`).
    #[serde(default)]
    pub ip_sites_dropped: Vec<String>,
}

impl Heartbeat {
    pub fn age(&self, now: u64) -> u64 {
        now.saturating_sub(self.last_tick_unix)
    }
    pub fn stale(&self, now: u64) -> bool {
        self.age(now) > HEARTBEAT_STALE_S
    }
}

pub fn heartbeat(paths: &Paths) -> Option<Heartbeat> {
    read_heartbeat(paths).ok().flatten()
}

/// `Ok(None)` when there is no heartbeat file (the supervisor never ran here). A file that cannot be
/// read or parsed is retried briefly (a writer from a build without the atomic write may be midway)
/// and is then an error, never a default.
pub fn read_heartbeat(paths: &Paths) -> Result<Option<Heartbeat>, String> {
    let mut last = String::new();
    for attempt in 0..3 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        match std::fs::read_to_string(paths.supervisor_file()) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => last = e.to_string(),
            Ok(text) => match serde_json::from_str(&text) {
                Ok(h) => return Ok(Some(h)),
                Err(e) => last = e.to_string(),
            },
        }
    }
    Err(format!("supervisor.json unreadable: {last}"))
}

#[repr(C)]
struct MemoryStatus {
    length: u32,
    load: u32,
    total_phys: u64,
    avail_phys: u64,
    total_page: u64,
    avail_page: u64,
    total_virtual: u64,
    avail_virtual: u64,
    avail_ext_virtual: u64,
}

extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> isize;
    fn GetExitCodeProcess(process: isize, code: *mut u32) -> i32;
    fn QueryFullProcessImageNameW(process: isize, flags: u32, name: *mut u16, size: *mut u32) -> i32;
    fn CloseHandle(handle: isize) -> i32;
    fn GetProcessTimes(process: isize, creation: *mut u64, exit: *mut u64, kernel: *mut u64, user: *mut u64) -> i32;
    fn GetDiskFreeSpaceExW(dir: *const u16, avail: *mut u64, total: *mut u64, free: *mut u64) -> i32;
    fn GetDriveTypeW(root: *const u16) -> u32;
    fn GlobalMemoryStatusEx(status: *mut MemoryStatus) -> i32;
}

/// Image path of a live process; `None` when it has exited or cannot be queried.
pub fn process_image(pid: u32) -> Option<String> {
    const QUERY_LIMITED: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    // SAFETY: plain Win32 calls on a handle we own and close; the buffer size is passed in.
    unsafe {
        let h = OpenProcess(QUERY_LIMITED, 0, pid);
        if h == 0 {
            return None;
        }
        let mut code = 0;
        let alive = GetExitCodeProcess(h, &mut code) != 0 && code == STILL_ACTIVE;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let named = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) != 0;
        CloseHandle(h);
        (alive && named).then(|| String::from_utf16_lossy(&buf[..len as usize]))
    }
}

/// When `pid` started (FILETIME, 100 ns since 1601), which tells a process from a later one Windows
/// gave the same pid; `None` when it cannot be opened.
pub fn process_started(pid: u32) -> Option<u64> {
    const QUERY_LIMITED: u32 = 0x1000;
    // SAFETY: plain Win32 calls on a handle we own and close; FILETIME is two u32s, laid out as a u64.
    unsafe {
        let h = OpenProcess(QUERY_LIMITED, 0, pid);
        if h == 0 {
            return None;
        }
        let (mut created, mut exit, mut kernel, mut user) = (0u64, 0u64, 0u64, 0u64);
        let ok = GetProcessTimes(h, &mut created, &mut exit, &mut kernel, &mut user) != 0;
        CloseHandle(h);
        ok.then_some(created)
    }
}

/// Parent process id of `pid`, from a ToolHelp snapshot. The parent may have exited or its id been
/// reused, so this only ever names who asked; it never decides anything.
pub fn parent_pid(pid: u32) -> Option<u32> {
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS};
    // SAFETY: a snapshot handle we own and close; the entry's dwSize is set before the first call.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
            return None;
        }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut found = None;
        let mut more = Process32FirstW(snap, &mut e) != 0;
        while more {
            if e.th32ProcessID == pid {
                found = Some(e.th32ParentProcessID);
                break;
            }
            more = Process32NextW(snap, &mut e) != 0;
        }
        windows_sys::Win32::Foundation::CloseHandle(snap);
        found
    }
}

const MB: u64 = 1_048_576;

/// (free, total) bytes of the drive holding `dir` (or its nearest existing parent).
pub fn disk_space_bytes(dir: &Path) -> Option<(u64, u64)> {
    let dir = dir.ancestors().find(|p| p.exists())?;
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
    let (mut avail, mut total, mut free) = (0, 0, 0);
    // SAFETY: NUL-terminated path and valid out pointers.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut free) } != 0;
    ok.then_some((avail, total))
}

/// (free, total) MB of the drive holding `dir` (or its nearest existing parent).
pub fn disk_space(dir: &Path) -> Option<(u64, u64)> {
    disk_space_bytes(dir).map(|(free, total)| (free / MB, total / MB))
}

/// (available, total) MB of host RAM.
pub fn host_ram() -> Option<(u64, u64)> {
    let mut m = MemoryStatus { length: std::mem::size_of::<MemoryStatus>() as u32, load: 0, total_phys: 0, avail_phys: 0, total_page: 0, avail_page: 0, total_virtual: 0, avail_virtual: 0, avail_ext_virtual: 0 };
    // SAFETY: `length` is set as the API requires.
    let ok = unsafe { GlobalMemoryStatusEx(&mut m) } != 0;
    ok.then_some((m.avail_phys / MB, m.total_phys / MB))
}

#[derive(Serialize, Debug, PartialEq)]
pub struct Usage {
    pub total_mb: u64,
    pub used_mb: u64,
    pub available_mb: u64,
}

/// The `Mem:` row of `free -m`.
pub fn parse_free(text: &str) -> Option<Usage> {
    let cols: Vec<u64> = text.lines().find(|l| l.starts_with("Mem:"))?.split_whitespace().skip(1).filter_map(|c| c.parse().ok()).collect();
    Some(Usage { total_mb: *cols.first()?, used_mb: *cols.get(1)?, available_mb: *cols.get(5).or(cols.get(2))? })
}

/// The first data row of `df -P -m`.
pub fn parse_df(text: &str) -> Option<Usage> {
    text.lines().find_map(|l| {
        let c: Vec<&str> = l.split_whitespace().collect();
        (c.len() >= 6).then_some(())?;
        Some(Usage { total_mb: c[1].parse().ok()?, used_mb: c[2].parse().ok()?, available_mb: c[3].parse().ok()? })
    })
}

#[derive(Deserialize, Serialize, Clone, Default, Debug)]
pub struct Adapter {
    pub alias: String,
    #[serde(default)]
    pub description: String,
    pub index: i64,
    #[serde(default)]
    pub category: String,
}

impl Adapter {
    /// Virtual adapters (Hyper-V/WSL vEthernet, VMware, VirtualBox, VPN taps) are never the LAN.
    pub fn is_virtual(&self) -> bool {
        let s = format!("{} {}", self.alias, self.description).to_lowercase();
        // Not "hyper-v" alone: inside a Hyper-V VM the only, real NIC is "Microsoft Hyper-V Network
        // Adapter"; the host's switch adapters are "vEthernet (...)", "Hyper-V Virtual Ethernet Adapter".
        ["vethernet", "vmware", "virtualbox", "virtual", "wsl", "tap-", "loopback"].iter().any(|w| s.contains(w))
    }
}

#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct FwRule {
    pub name: String,
    pub enabled: bool,
    pub action: String,
    pub profile: String,
    pub direction: String,
}

#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct FwProgram {
    pub program: String,
    #[serde(default)]
    pub rules: Vec<FwRule>,
}

impl FwProgram {
    /// An enabled inbound allow rule that covers the Private profile.
    pub fn private_allow(&self) -> bool {
        self.rules.iter().any(|r| r.enabled && r.action == "Allow" && r.direction == "Inbound" && (r.profile.contains("Private") || r.profile == "Any"))
    }
}

#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct Listener {
    pub address: String,
    pub pid: u32,
    #[serde(default)]
    pub image: Option<String>,
}

#[derive(Deserialize, Serialize, Clone, Default, Debug)]
pub struct NetFacts {
    pub adapter: Option<Adapter>,
    #[serde(default)]
    pub firewall: Vec<FwProgram>,
    #[serde(default)]
    pub port80: Vec<Listener>,
    /// Listeners on the fallback HTTP port Caddy serves on (the heartbeat's); empty on 80/443.
    #[serde(default)]
    pub fallback_http: Vec<Listener>,
}

/// How long the network facts' PowerShell run may take (a broken CIM provider can stall it).
pub const NET_FACTS_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Adapter, firewall rules, and port 80 and fallback port listeners, through one read-only
/// PowerShell run of at most `NET_FACTS_LIMIT`.
pub fn net_facts(paths: &Paths, ip: Option<&str>) -> Result<NetFacts, String> {
    let powershell = |cmd: String| {
        let mut c = shell::hidden("powershell.exe");
        c.args(["-NoProfile", "-NonInteractive", "-Command", &cmd]);
        c
    };
    net_facts_within(paths, ip, &powershell, NET_FACTS_LIMIT)
}

/// `net_facts` with the command that runs the PowerShell text and the time limit passed in.
fn net_facts_within(paths: &Paths, ip: Option<&str>, command: &dyn Fn(String) -> std::process::Command, limit: std::time::Duration) -> Result<NetFacts, String> {
    let progs = [paths.caddy(), paths.mdns()].map(|p| shell::ps_quote(&p.to_string_lossy())).join(",");
    let fallback = heartbeat(paths).map(|h| h.web_ports).filter(|p| p.is_fallback()).map_or(0, |p| p.http);
    let cmd = format!("& {{\n{NET_PS1}\n}} -Ip {} -Programs {progs} -FallbackPort {fallback}", shell::ps_quote(ip.unwrap_or("")));
    let out = shell::collect(shell::output_within(&mut command(cmd), limit).ok_or_else(|| format!("network facts: PowerShell did not answer within {} s", limit.as_secs()))?);
    let json = out.text.lines().rev().find(|l| l.trim_start().starts_with('{')).unwrap_or("");
    let mut facts: NetFacts = serde_json::from_str(json).map_err(|e| format!("network facts unreadable: {e}: {}", tail(&out.text, 3)))?;
    for l in facts.port80.iter_mut().chain(facts.fallback_http.iter_mut()) {
        l.image = process_image(l.pid);
    }
    Ok(facts)
}

/// How Konak's own Caddy is told from other programs on a port. A fresh heartbeat names Caddy's
/// pid, and then only that process counts: another program can run the same bundled caddy.exe
/// (integration run 6 blocked port 80 that way). Without a fresh heartbeat there is no pid to
/// trust, so any process of the bundled caddy.exe counts.
#[derive(Clone, Copy, Debug)]
pub enum KonakCaddy<'a> {
    /// The fresh heartbeat's Caddy pid; `None` while the supervisor has no Caddy running.
    Pid(Option<u32>),
    /// The bundled caddy.exe path.
    Image(&'a str),
}

impl<'a> KonakCaddy<'a> {
    pub fn new(hb: Option<&Heartbeat>, now: u64, caddy: &'a str) -> Self {
        match hb.filter(|h| !h.stale(now)) {
            Some(h) => KonakCaddy::Pid(h.pids.caddy),
            None => KonakCaddy::Image(caddy),
        }
    }

    fn is(&self, l: &Listener) -> bool {
        match *self {
            KonakCaddy::Pid(pid) => Some(l.pid) == pid,
            KonakCaddy::Image(caddy) => l.image.as_deref().is_some_and(|i| norm_image(i) == norm_image(caddy)),
        }
    }
}

/// An image path for comparison: case and `/` versus `\` do not matter on Windows, and Tauri's
/// resource dir carries the `\\?\` prefix that process image paths do not.
fn norm_image(p: &str) -> String {
    let p = p.replace('/', "\\");
    p.strip_prefix(r"\\?\").unwrap_or(&p).to_lowercase()
}

/// Whether a listener on `ip` (or on all addresses) is Konak's Caddy.
fn konak_listener(l: &Listener, ip: &str, konak: KonakCaddy) -> bool {
    (l.address == ip || l.address == "0.0.0.0" || l.address == "::") && konak.is(l)
}

/// The other program holding port 80 on `ip`, as `httpd.exe (pid 1234)`. `None` when there is none
/// or its image cannot be read (pid 4 is always the System process: http.sys, e.g. IIS).
pub fn port80_owner(net: &NetFacts, ip: &str, konak: KonakCaddy) -> Option<String> {
    let other = net.port80.iter().find(|l| (l.address == ip || l.address == "0.0.0.0" || l.address == "::") && !konak_listener(l, ip, konak))?;
    let image = match (&other.image, other.pid) {
        (Some(path), _) => path.rsplit(['\\', '/']).next().unwrap_or(path).to_string(),
        (None, 4) => "System".to_string(),
        (None, _) => return None,
    };
    Some(format!("{image} (pid {})", other.pid))
}

/// Whether Konak's Caddy listens on port 80 of the LAN IP or on all addresses (IPv4 or IPv6).
pub fn konak_owns_port80(net: &NetFacts, ip: Option<&str>, konak: KonakCaddy) -> bool {
    ip.is_some_and(|ip| net.port80.iter().any(|l| konak_listener(l, ip, konak)))
}

/// LAN networking: the MCP `network_check` tool and the panel's host view.
pub struct Network {
    pub lan_ip: Option<String>,
    pub facts: NetFacts,
    pub konak_owns_port80: bool,
    /// The ports the supervisor last served on (its heartbeat), and the port 80 owner it found.
    pub web_ports: WebPorts,
    pub port80_owner: Option<String>,
}

pub fn network(paths: &Paths) -> Result<Network, String> {
    let lan_ip = crate::services::lan_ip();
    let facts = net_facts(paths, lan_ip.as_deref())?;
    let hb = heartbeat(paths);
    let caddy = paths.caddy().to_string_lossy().to_string();
    let konak_owns_port80 = konak_owns_port80(&facts, lan_ip.as_deref(), KonakCaddy::new(hb.as_ref(), now(), &caddy));
    let (web_ports, port80_owner) = hb.map(|h| (h.web_ports, h.port80_owner)).unwrap_or_default();
    Ok(Network { lan_ip, facts, konak_owns_port80, web_ports, port80_owner })
}

/// Output of a read-only script run as root in the distro, or `None` when it is not running. The
/// status scripts end with exit 0; a failed run is wsl's own error (`Wsl/Service/E_UNEXPECTED`, a
/// VM that did not answer), not script output, and counts as not answering
/// (`distro_not_responding`).
pub fn in_distro(paths: &Paths, d: &Distro, script: &str) -> Option<String> {
    d.running.then(|| {
        let out = shell::distro_script_within(&paths.distro, script, &[], shell::STATUS_LIMIT);
        if out.ok { out.text } else { "distro_not_responding".into() }
    })
}

pub const FORWARD_SH: &str = "command -v nft >/dev/null && { echo '## nft'; nft list ruleset 2>&1 | grep -E 'hook forward' || true; }\n\
command -v iptables-legacy >/dev/null && { echo '## iptables-legacy'; iptables-legacy -S FORWARD 2>&1 | head -3; }\ntrue\n";

/// Lists the running containers and their published host ports (`port <name> <host port>`); the
/// ports are probed from Windows afterwards (`probe_ports`).
pub const NETAVARK_SH: &str = r#"if nft list table inet netavark >/dev/null 2>&1; then echo 'table present'; else echo 'table missing'; fi
podman ps --format '{{.Names}}|{{.Ports}}' 2>/dev/null | while IFS='|' read -r name ports; do
  echo "container $name"
  for hp in $(printf '%s' "$ports" | grep -oE ':[0-9]+->' | tr -d ':>-' | sort -u); do echo "port $name $hp"; done
done
if ids=$(podman network ls --no-trunc --format '{{.ID}}' 2>/dev/null); then echo '## podman networks'; printf '%s\n' "$ids"; fi
if j=$(nft -j list table inet netavark 2>/dev/null) && [ "${j#\{}" != "$j" ]; then echo '## nft json'; printf '%s\n' "$j"
elif t=$(nft -a list table inet netavark 2>/dev/null); then echo '## nft text'; printf '%s\n' "$t"; fi
# After the rules, so a container started in between has its address listed (`stale_forwards`).
if ids=$(podman ps -aq 2>/dev/null); then
  if [ -z "$ids" ]; then echo '## container addresses'
  elif a=$(podman inspect --format '{{range .NetworkSettings.Networks}}{{.IPAddress}} {{end}}' $ids 2>/dev/null); then echo '## container addresses'; printf '%s\n' "$a"; fi
fi
"#;

/// Whether `port` is one of Konak's app ports: the block (`catalog::PORT_RANGE`) or the old block an
/// install made before 2026-11-27 keeps (`catalog::OLD_PORT_RANGE`).
fn konak_port(port: &u16) -> bool {
    crate::catalog::PORT_RANGE.contains(port) || crate::catalog::OLD_PORT_RANGE.contains(port)
}

/// The `port <name> <host port>` lines of `NETAVARK_SH` output, before its first `## ` section, for
/// Konak's own app ports only (`konak_port`): another port a container publishes is not one Caddy
/// uses, and on 127.0.0.1 it may well be another program's.
pub fn published_ports(out: &str) -> Vec<(String, u16)> {
    out.lines()
        .take_while(|l| !l.starts_with("## "))
        .filter_map(|l| {
            let mut w = l.strip_prefix("port ")?.split_whitespace();
            Some((w.next()?.to_string(), w.next()?.parse().ok()?))
        })
        .filter(|(_, p)| konak_port(p))
        .collect()
}

/// A published port probed from Windows.
#[derive(Debug, Clone, PartialEq)]
pub struct PortProbe {
    pub name: String,
    pub port: u16,
    pub open: bool,
}

/// Whether `127.0.0.1:<port>` answers from Windows: a connection, a minimal HTTP request, and at
/// least one byte back within `timeout`. That is Caddy's own path to the apps in both WSL modes
/// (localhost forwarding in NAT mode, the mirrored loopback in mirrored mode). A probe from inside
/// the distro does not work in mirrored mode: there WSL's WSLOUTPUT chain resets the packet mark, so
/// netavark's masquerade never fires for the distro's own 127.0.0.1 traffic. Reading a byte, not just
/// connecting, also catches a relay that accepts the connection but cannot reach the container.
pub fn port_answers(port: u16, timeout: std::time::Duration) -> bool {
    use std::io::{Read, Write};
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut s) = std::net::TcpStream::connect_timeout(&addr, timeout) else { return false };
    let _ = (s.set_read_timeout(Some(timeout)), s.set_write_timeout(Some(timeout)));
    s.write_all(b"HEAD / HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").is_ok() && matches!(s.read(&mut [0u8; 1]), Ok(1))
}

/// Probes every published port at once. A port that does not answer within 3 s gets a second try
/// of 10 s before it counts as closed: a cold Nextcloud or a busy Immich can take that long for
/// `HEAD /`, and a healthy slow app must not read as a stale forward.
pub fn probe_ports(ports: &[(String, u16)]) -> Vec<PortProbe> {
    use std::time::Duration;
    std::thread::scope(|s| {
        let handles: Vec<_> = ports.iter().map(|(name, port)| (name, *port, s.spawn(move || port_answers(*port, Duration::from_secs(3)) || port_answers(*port, Duration::from_secs(10))))).collect();
        handles.into_iter().map(|(name, port, h)| PortProbe { name: name.clone(), port, open: h.join().unwrap_or(false) }).collect()
    })
}

/// The lines of `NETAVARK_SH` output under `## <name>`, up to the next `## ` line.
fn section<'a>(out: &'a str, name: &str) -> Option<Vec<&'a str>> {
    let mut lines = out.lines().skip_while(|l| l.strip_prefix("## ") != Some(name));
    lines.next()?;
    Some(lines.take_while(|l| !l.starts_with("## ")).collect())
}

/// One rule of the `inet netavark` table, reduced to what the stale-rule check needs.
#[derive(Debug, PartialEq, Default)]
pub struct NftRule {
    pub chain: String,
    pub handle: Option<u64>,
    pub dports: Vec<u16>,
    pub jump: Option<String>,
    /// The address a `dnat` rule forwards to, without its port.
    pub dnat: Option<String>,
}

#[derive(Debug, PartialEq, Default)]
pub struct NftTable {
    pub chains: Vec<String>,
    pub rules: Vec<NftRule>,
}

/// `nft [-a] list table inet netavark`. Handles are read when `-a` printed them (`# handle N`).
pub fn parse_nft_text(text: &str) -> NftTable {
    let mut t = NftTable::default();
    let mut chain: Option<String> = None;
    for line in text.lines() {
        let (body, handle) = match line.split_once("# handle ") {
            Some((b, h)) => (b.trim(), h.trim().parse().ok()),
            None => (line.trim(), None),
        };
        if let Some(name) = body.strip_prefix("chain ").and_then(|r| r.strip_suffix('{')) {
            t.chains.push(name.trim().to_string());
            chain = Some(name.trim().to_string());
            continue;
        }
        if body == "}" {
            chain = None;
            continue;
        }
        let Some(c) = &chain else { continue };
        if body.is_empty() || body.starts_with("type ") {
            continue;
        }
        let words: Vec<&str> = body.split_whitespace().collect();
        let dports = words.windows(2).filter(|w| w[0] == "dport").filter_map(|w| w[1].parse().ok()).collect();
        let jump = words.windows(2).find(|w| w[0] == "jump" || w[0] == "goto").map(|w| w[1].to_string());
        // `dnat ip to 10.234.0.9:80` (inet table), or `dnat to ...`.
        let dnat = words.iter().position(|w| *w == "dnat").and_then(|i| words[i + 1..].iter().find(|w| **w != "ip" && **w != "to")).map(|a| a.split(':').next().unwrap_or_default().to_string());
        t.rules.push(NftRule { chain: c.clone(), handle, dports, jump, dnat });
    }
    t
}

/// `nft -j list table inet netavark` (libnftables JSON); `None` when it is not that.
pub fn parse_nft_json(text: &str) -> Option<NftTable> {
    let v: serde_json::Value = serde_json::from_str(text.trim()).ok()?;
    let mut t = NftTable::default();
    for item in v.get("nftables")?.as_array()? {
        if let Some(name) = item.get("chain").and_then(|c| c.get("name")).and_then(|n| n.as_str()) {
            t.chains.push(name.to_string());
        }
        let Some(r) = item.get("rule") else { continue };
        let mut rule = NftRule { chain: r.get("chain").and_then(|c| c.as_str()).unwrap_or_default().to_string(), handle: r.get("handle").and_then(|h| h.as_u64()), ..Default::default() };
        for e in r.get("expr").and_then(|e| e.as_array()).into_iter().flatten() {
            if let Some(m) = e.get("match").filter(|m| m.pointer("/left/payload/field").and_then(|f| f.as_str()) == Some("dport")) {
                rule.dports.extend(m.get("right").and_then(|p| p.as_u64()).and_then(|p| u16::try_from(p).ok()));
            }
            if let Some(target) = e.get("jump").or(e.get("goto")).and_then(|j| j.get("target")).and_then(|t| t.as_str()) {
                rule.jump = Some(target.to_string());
            }
            if let Some(addr) = e.pointer("/dnat/addr").and_then(|a| a.as_str()) {
                rule.dnat = Some(addr.to_string());
            }
        }
        t.rules.push(rule);
    }
    Some(t)
}

/// The network id prefix netavark puts in its chain names: `nv_<first 8 hex of the id>_<subnet>`.
fn nv_id(chain: &str) -> Option<&str> {
    let id = chain.strip_prefix("nv_")?.split('_').next()?;
    (id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit())).then_some(id)
}

/// A netavark network unknown to Konak's Podman that still forwards one of Konak's catalog ports.
#[derive(Debug, PartialEq)]
pub struct ForeignNetwork {
    pub id: String,
    pub ports: Vec<u16>,
    /// Rules outside the network's own chains that jump into them, as (chain, handle).
    pub jumps: Vec<(String, Option<u64>)>,
    pub chains: Vec<String>,
}

/// Spike finding N1: a removed distro's network keeps a DNAT jump for a Konak port in
/// `NETAVARK-HOSTPORT-DNAT`; when it sits before Konak's own jump, that port is black-holed.
pub fn foreign_konak_dnat(t: &NftTable, known: &[&str]) -> Vec<ForeignNetwork> {
    let mut found: Vec<ForeignNetwork> = vec![];
    for r in t.rules.iter().filter(|r| r.chain == "NETAVARK-HOSTPORT-DNAT") {
        let Some(id) = r.jump.as_deref().and_then(nv_id) else { continue };
        let ports: Vec<u16> = r.dports.iter().copied().filter(konak_port).collect();
        if ports.is_empty() || known.iter().any(|k| k.starts_with(id)) {
            continue;
        }
        match found.iter_mut().find(|n| n.id == id) {
            Some(n) => n.ports.extend(ports),
            None => found.push(ForeignNetwork { id: id.to_string(), ports, jumps: vec![], chains: vec![] }),
        }
    }
    for n in &mut found {
        let own = |c: &str| nv_id(c) == Some(n.id.as_str());
        n.chains = t.chains.iter().filter(|c| own(c)).cloned().collect();
        n.jumps = t.rules.iter().filter(|r| !own(&r.chain) && r.jump.as_deref().is_some_and(own)).map(|r| (r.chain.clone(), r.handle)).collect();
        n.ports.sort_unstable();
        n.ports.dedup();
    }
    found
}

/// Host ports that `NETAVARK-HOSTPORT-DNAT` forwards into one of Konak's own Podman networks.
pub fn own_dnat_ports(t: &NftTable, known: &[&str]) -> Vec<u16> {
    let own = |r: &&NftRule| r.jump.as_deref().and_then(nv_id).is_some_and(|id| known.iter().any(|k| k.starts_with(id)));
    let mut ports: Vec<u16> = t.rules.iter().filter(|r| r.chain == "NETAVARK-HOSTPORT-DNAT").filter(own).flat_map(|r| r.dports.iter().copied()).collect();
    ports.sort_unstable();
    ports.dedup();
    ports
}

/// A rule that forwards one of Konak's app ports to an address in Konak's pool (10.234.0.0/16) that
/// no running container has: the WSL VM's kernel keeps netavark's rules when only the distro
/// restarts, and the forward to a container's old address can come before the one to its new
/// address (VM round 16, N16-1). konak-boot.sh deletes the same rules at each boot.
#[derive(Debug, PartialEq)]
pub struct StaleForward {
    pub chain: String,
    pub handle: Option<u64>,
    pub port: u16,
    pub addr: String,
}

/// The `StaleForward`s of `t`, given the addresses of the running containers.
pub fn stale_forwards(t: &NftTable, current: &[&str]) -> Vec<StaleForward> {
    let in_pool = |a: &str| a.parse::<std::net::Ipv4Addr>().is_ok_and(|ip| ip.octets()[..2] == [10, 234]);
    t.rules
        .iter()
        .filter_map(|r| {
            let addr = r.dnat.as_deref().filter(|a| in_pool(a) && !current.contains(a))?;
            let port = r.dports.iter().copied().find(konak_port)?;
            Some(StaleForward { chain: r.chain.clone(), handle: r.handle, port, addr: addr.to_string() })
        })
        .collect()
}

/// Commands that delete only these rules.
fn stale_forward_fix(stale: &[StaleForward]) -> String {
    stale
        .iter()
        .map(|s| match s.handle {
            Some(h) => format!("nft delete rule inet netavark {} handle {h}", s.chain),
            None => format!("nft delete rule inet netavark {} handle <N> (N: the handle of its `dnat ip to {}` rule in `nft -a list chain inet netavark {}`)", s.chain, s.addr, s.chain),
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// Commands that delete only this network's jumps, then its chains.
fn foreign_fix(n: &ForeignNetwork) -> String {
    let mut cmds: Vec<String> = n
        .jumps
        .iter()
        .map(|(chain, handle)| match handle {
            Some(h) => format!("nft delete rule inet netavark {chain} handle {h}"),
            None => format!("nft delete rule inet netavark {chain} handle <N> (N: the handle of its `jump nv_{}_…` rule in `nft -a list chain inet netavark {chain}`)", n.id),
        })
        .collect();
    cmds.extend(n.chains.iter().map(|c| format!("nft delete chain inet netavark {c}")));
    cmds.join("; ")
}

pub const RESOURCES_SH: &str = "free -m\necho ---\ndf -P -m /\n";

/// Memory and root disk usage inside the distro; both `None` when it is not running.
pub fn distro_usage(paths: &Paths, d: &Distro) -> (Option<Usage>, Option<Usage>) {
    in_distro(paths, d, RESOURCES_SH).as_deref().map(|t| t.split_once("---").unwrap_or((t, ""))).map(|(m, df)| (parse_free(m), parse_df(df))).unwrap_or((None, None))
}

/// Whether the supervisor is up, so a first diagnose reflects the running system: its heartbeat is
/// fresh (not older than `HEARTBEAT_STALE_S`), the keepalive pid it names is a live wsl.exe, the
/// Caddy pid is a live process of the bundled caddy.exe, and the distro runs. Apps may still be
/// starting.
pub fn supervisor_ready(hb: Option<&Heartbeat>, now: u64, distro_running: bool, caddy: &str, image_of: &dyn Fn(u32) -> Option<String>) -> bool {
    let Some(h) = hb.filter(|h| !h.stale(now)) else { return false };
    let keepalive = h.pids.keepalive.and_then(image_of).is_some_and(|i| norm_image(&i).ends_with(r"\wsl.exe"));
    let caddy_up = h.pids.caddy.and_then(image_of).is_some_and(|i| norm_image(&i) == norm_image(caddy));
    distro_running && keepalive && caddy_up
}

/// The drive letter of a Windows path (`C:`), upper case; `None` for a share or a relative path.
fn drive_letter(p: &str) -> Option<String> {
    let b = p.as_bytes();
    (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':').then(|| p[..2].to_ascii_uppercase())
}

/// The drives other than Konak's (`konak`, the folder that holds the distro's disk) that hold one
/// of `folders`, once each, in letter order. A network drive (`network`) is left out: asking an
/// offline one for its free room can take seconds, on every poll of This PC.
fn folder_drives(konak: &Path, folders: &[String], network: &dyn Fn(&str) -> bool) -> Vec<String> {
    let own = drive_letter(&konak.to_string_lossy());
    let mut letters: Vec<String> = folders.iter().filter_map(|f| drive_letter(f)).filter(|l| Some(l) != own.as_ref()).collect();
    letters.sort();
    letters.dedup();
    letters.retain(|l| !network(l));
    letters
}

/// Whether Windows folder `path` is on the network: a share (`\\server\share`) or a mapped network
/// drive (`network`, `is_network_drive`). Asking an offline one for its free room can take seconds.
pub fn on_network(path: &str, network: &dyn Fn(&str) -> bool) -> bool {
    path.starts_with(r"\\") || path.starts_with("//") || drive_letter(path).is_some_and(|l| network(&l))
}

/// Whether drive `letter` (`D:`) is a mapped network drive. Windows answers from its own table,
/// without asking the server.
pub fn is_network_drive(letter: &str) -> bool {
    const DRIVE_REMOTE: u32 = 4;
    let wide: Vec<u16> = format!("{letter}\\").encode_utf16().chain(Some(0)).collect();
    // SAFETY: a NUL-terminated root path.
    unsafe { GetDriveTypeW(wide.as_ptr()) == DRIVE_REMOTE }
}

/// Free room on real drives, for This PC: Konak's drive (it holds the distro's disk, whose virtual
/// size says nothing about the room left), then each other drive with a folder of an installed app.
fn drives(paths: &Paths) -> (serde_json::Value, serde_json::Value) {
    use serde_json::json;
    let space = |dir: &Path, letter: Option<String>| disk_space_bytes(dir).map(|(free, total)| json!({"letter": letter, "free_bytes": free, "total_bytes": total, "low": drive_low(free)}));
    let konak = paths.distro_dir();
    let folders: Vec<String> = crate::installer::State::load(paths).apps.iter().flat_map(|a| crate::apps::windows_folders(paths, &a.id)).map(|f| f.path).collect();
    let others: Vec<serde_json::Value> = folder_drives(&konak, &folders, &is_network_drive).into_iter().filter_map(|l| space(Path::new(&format!("{l}\\")), Some(l))).collect();
    (space(&konak, drive_letter(&konak.to_string_lossy())).unwrap_or(serde_json::Value::Null), json!(others))
}

/// The panel's "This PC" view. `category` is the network category Konak last read (the panel's
/// `refresh_network`); when there is none, the LAN adapter's own category is used.
pub fn host_info(paths: &Paths, category: Option<String>) -> serde_json::Value {
    use serde_json::json;
    let d = distro(paths);
    let (mem, _) = distro_usage(paths, &d);
    let used_total = |u: Option<Usage>| u.map(|u| json!({"used_bytes": u.used_mb * MB, "total_bytes": u.total_mb * MB}));
    let (konak_drive, folder_drives) = drives(paths);
    let net = network(paths).map_err(|e| crate::log(paths, &format!("host info: {e}"))).ok();
    let adapter = net.as_ref().and_then(|n| n.facts.adapter.as_ref());
    let category = category.filter(|c| !c.is_empty()).or_else(|| adapter.map(|a| a.category.clone()).filter(|c| !c.is_empty()));
    let ready = supervisor_ready(heartbeat(paths).as_ref(), now(), d.running, &paths.caddy().to_string_lossy(), &process_image);
    json!({
        // The panel runs its first diagnose once this turns true.
        "ready": ready,
        "distro": {"name": d.name, "running": d.running},
        "memory": used_total(mem),
        // The PC's own memory: an install is refused only when this is short (`apps::memory_fit`).
        "pc_memory_bytes": host_ram().map(|(_, total)| total * MB),
        "data_drive": konak_drive,
        "folder_drives": folder_drives,
        "network": {
            "lan_ip": net.as_ref().map_or_else(crate::services::lan_ip, |n| n.lan_ip.clone()),
            "adapter": adapter.map(|a| a.alias.clone()),
            "category": category,
            // As the panel's firewall notice does: rules that cannot be read, or a dev run without elevation (never any rules), are not reported missing.
            "firewall_ok": crate::paths::skip_elevation() || net.as_ref().is_none_or(|n| !crate::installer::rules_missing(&n.facts.firewall)),
            "konak_owns_port80": net.as_ref().is_some_and(|n| n.konak_owns_port80),
        },
    })
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Check {
    pub check: &'static str,
    /// ok | warn | fail
    pub status: &'static str,
    pub evidence: String,
    pub fix: String,
    /// What the panel shows: `panel.diag_msg.<code>` and `panel.diag_fix.<code>` in its locale files,
    /// filled with `args`. `evidence` and `fix` stay the technical English text for MCP clients and logs.
    pub code: &'static str,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub args: BTreeMap<&'static str, String>,
}

impl Check {
    fn msg(mut self, code: &'static str, args: &[(&'static str, String)]) -> Self {
        self.code = code;
        self.args = args.iter().cloned().collect();
        self
    }
}

fn check(check: &'static str, status: &'static str, evidence: impl Into<String>, fix: &str) -> Check {
    Check { check, status, evidence: evidence.into(), fix: fix.to_string(), code: "", args: BTreeMap::new() }
}

/// Everything `diagnose` looks at, gathered once.
pub struct Facts {
    pub now: u64,
    pub distro: Distro,
    pub heartbeat: Option<Heartbeat>,
    pub lan_ip: Option<String>,
    pub net: Result<NetFacts, String>,
    /// Image path of the heartbeat's keepalive pid, when that process is alive.
    pub keepalive_image: Option<String>,
    /// Konak's bundled caddy.exe path.
    pub caddy: String,
    /// Outputs of `FORWARD_SH`, `NETAVARK_SH` and `WSLNET_SH`; `None` when the distro is not running.
    pub forward: Option<String>,
    pub netavark: Option<String>,
    pub wsl_net: Option<String>,
    /// Output of `STORE_SH`; `None` when the distro is not running.
    pub store: Option<String>,
    /// A read in the running distro got no answer within its limit (`shell::STATUS_LIMIT`); the
    /// reads after it were not tried, and every read is `None`.
    pub distro_hung: bool,
    /// (free, total) bytes of the drive that holds the distro's disk; `None` when it cannot be read.
    pub konak_drive: Option<(u64, u64)>,
    /// The published ports of `netavark`, probed from Windows on 127.0.0.1.
    pub probes: Vec<PortProbe>,
    /// Whether port 80 on the LAN IP can be bound now; `None` without a LAN IP.
    pub port80_bindable: Option<bool>,
}

/// WSL's networking mode (`wslinfo`, or the `loopback0` interface that only mirrored mode has) and
/// the distro's ephemeral port range, which mirrored mode also reserves on Windows.
pub const WSLNET_SH: &str = "if command -v wslinfo >/dev/null 2>&1 && m=$(wslinfo --networking-mode 2>/dev/null); then echo \"mode $m\"; fi\n\
[ -e /sys/class/net/loopback0 ] && echo 'marker loopback0'\n\
echo \"range $(cat /proc/sys/net/ipv4/ip_local_port_range 2>/dev/null)\"\ntrue\n";

/// The app store's mount: "<fstype> <options>" of what is mounted at the apps folder, or `none`.
pub const STORE_SH: &str = "findmnt -n -o FSTYPE,OPTIONS --mountpoint /var/lib/konak/apps 2>/dev/null || echo none\n";

/// Whether the bundled caddy.exe listens on port 80 under a pid the fresh heartbeat does not name:
/// Caddy restarted while the ports were listed, and the heartbeat has not caught up (R8).
fn caddy_moved(f: &Facts) -> bool {
    let Some(h) = f.heartbeat.as_ref().filter(|h| !h.stale(f.now)) else { return false };
    let Ok(net) = &f.net else { return false };
    net.port80.iter().any(|l| Some(l.pid) != h.pids.caddy && KonakCaddy::Image(&f.caddy).is(l))
}

pub fn gather(paths: &Paths) -> Facts {
    settle_caddy(gather_once(paths), || {
        std::thread::sleep(std::time::Duration::from_secs(1));
        (heartbeat(paths), now())
    })
}

/// Konak's own Caddy, restarted mid-check, is not "another program on port 80": the heartbeat names
/// its new pid within a supervisor tick, so it is read again (`next`, one second apart) while
/// `caddy_moved`, for at most 20 reads, and no longer once two new ticks name the same Caddy pid
/// as the first read (the caddy.exe on port 80 is then not a restart of Konak's).
fn settle_caddy(mut f: Facts, mut next: impl FnMut() -> (Option<Heartbeat>, u64)) -> Facts {
    let first = f.heartbeat.as_ref().map(|h| (h.last_tick_unix, h.pids.caddy));
    let mut ticks = vec![];
    for _ in 0..20 {
        if !caddy_moved(&f) {
            break;
        }
        (f.heartbeat, f.now) = next();
        if let (Some((t0, pid)), Some(h)) = (first, f.heartbeat.as_ref()) {
            if h.pids.caddy == pid && h.last_tick_unix != t0 && !ticks.contains(&h.last_tick_unix) {
                ticks.push(h.last_tick_unix);
            }
        }
        if ticks.len() >= 2 {
            break;
        }
    }
    f
}

fn gather_once(paths: &Paths) -> Facts {
    let distro = distro(paths);
    let heartbeat = heartbeat(paths);
    let lan_ip = crate::services::lan_ip();
    let net = net_facts(paths, lan_ip.as_deref());
    let keepalive_image = heartbeat.as_ref().and_then(|h| h.pids.keepalive).and_then(process_image);
    // A hung distro answers none of them: once one read hits its limit, the others are not tried.
    let mut distro_hung = false;
    let mut read = |script: &str| {
        if distro_hung {
            return None;
        }
        let out = in_distro(paths, &distro, script);
        distro_hung = out.as_deref() == Some("distro_not_responding");
        out.filter(|_| !distro_hung)
    };
    let (forward, netavark, wsl_net, store) = (read(FORWARD_SH), read(NETAVARK_SH), read(WSLNET_SH), read(STORE_SH));
    let konak_drive = disk_space_bytes(&paths.distro_dir());
    let probes = probe_ports(&netavark.as_deref().map(published_ports).unwrap_or_default());
    let port80_bindable = lan_ip.as_deref().map(|ip| crate::services::can_bind(ip, WebPorts::STANDARD.http));
    Facts { now: now(), distro, heartbeat, lan_ip, net, keepalive_image, caddy: paths.caddy().to_string_lossy().to_string(), forward, netavark, wsl_net, store, distro_hung, konak_drive, probes, port80_bindable }
}

/// A check that needs the distro's answer when there is none: the distro is stopped, or it is
/// running but hung.
fn distro_unavailable(name: &'static str, f: &Facts) -> Check {
    if f.distro_hung {
        let fix = "Wait a minute and diagnose again: right after a Windows start the distro can be slow. If it still does not answer, restart Windows, or quit Konak from the tray, run `wsl --shutdown` (it also stops every other WSL distro) and start Konak again.";
        return check(name, "fail", format!("distro not responding: {} gave no answer within {} s", f.distro.name, crate::shell::STATUS_LIMIT.as_secs()), fix).msg("distro_hung", &[]);
    }
    check(name, "warn", not_running(&f.distro), "Start Konak from the tray so the distro runs, then diagnose again.").msg("distro_down", &[])
}

pub fn forward_policy(f: &Facts) -> Check {
    const FIX: &str = "Another WSL distro's Docker set FORWARD to DROP in the shared WSL network namespace; there, run `iptables -P FORWARD ACCEPT` (or stop that Docker), then restart Konak's apps.";
    let Some(out) = &f.forward else { return distro_unavailable("forward_policy", f) };
    if !out.contains("## ") {
        return check("forward_policy", "warn", "neither nft nor iptables-legacy found in the distro", "Reinstall the container engine from Konak's setup.").msg("forward_policy.no_tool", &[]);
    }
    let drops: Vec<&str> = out.lines().filter(|l| l.contains("-P FORWARD DROP") || (l.contains("hook forward") && l.contains("policy drop"))).map(str::trim).collect();
    if drops.is_empty() {
        check("forward_policy", "ok", "no FORWARD chain with a DROP policy", "").msg("forward_policy.ok", &[])
    } else {
        check("forward_policy", "fail", drops.join("; "), FIX).msg("forward_policy.drop", &[])
    }
}

pub fn stale_netavark(f: &Facts) -> Check {
    // Never `nft delete table inet netavark`: every WSL distro shares one network namespace, so that
    // also wipes the port forwards of any other Podman distro on the PC.
    const FIX: &str = "In Konak's distro as root, run `podman network reload --all`: it rebuilds the port forwards of Konak's running containers and leaves other distros' rules alone. konak-boot.service runs the same reload at every boot of Konak's distro. Do not delete the shared `inet netavark` table.";
    let Some(all) = &f.netavark else { return distro_unavailable("stale_netavark", f) };
    // The container lines come before the first `## ` section (networks, rule dump).
    let head: Vec<&str> = all.lines().take_while(|l| !l.starts_with("## ")).collect();
    let containers = head.iter().filter(|l| l.starts_with("container ")).count();
    let mut closed: Vec<String> = f.probes.iter().filter(|p| !p.open).map(|p| format!("{}:{}", p.name, p.port)).collect();
    if containers > 0 && head.contains(&"table missing") {
        return check("stale_netavark", "fail", format!("{containers} containers running but the shared inet netavark table is missing (another Podman distro may have flushed it)"), FIX)
            .msg("stale_netavark.table_missing", &[("containers", containers.to_string())]);
    }
    // Only when Konak's Podman listed its networks: otherwise every network would look foreign.
    if let Some(known) = section(all, "podman networks") {
        let table = section(all, "nft json").and_then(|j| parse_nft_json(&j.join("\n"))).or_else(|| section(all, "nft text").map(|t| parse_nft_text(&t.join("\n"))));
        let foreign = table.as_ref().map(|t| foreign_konak_dnat(t, &known)).unwrap_or_default();
        // A port that answers on 127.0.0.1 without a forward into one of Konak's networks is answered
        // by someone else (another distro or a Windows program), not by Konak's app. Only judged when
        // the dump shows Konak forwards at all, so an unknown rule layout reports nothing.
        let own = table.as_ref().map(|t| own_dnat_ports(t, &known)).unwrap_or_default();
        let others: Vec<&PortProbe> = f.probes.iter().filter(|p| p.open && !own.is_empty() && !own.contains(&p.port)).collect();
        // Only with the running containers' addresses listed: otherwise every forward would look stale.
        let current = section(all, "container addresses").map(|l| l.iter().flat_map(|l| l.split_whitespace()).collect::<Vec<&str>>());
        let stale = match (&table, &current) {
            (Some(t), Some(c)) => stale_forwards(t, c),
            _ => vec![],
        };
        if foreign.is_empty() && stale.is_empty() && !others.is_empty() {
            let names: Vec<String> = others.iter().map(|p| format!("{}:{}", p.name, p.port)).collect();
            closed.extend(names.iter().cloned());
            return check("stale_netavark", "warn", format!("published ports answering on 127.0.0.1 from Windows, but with no port forward into Konak's networks, so another program answers: {}", names.join(", ")), FIX)
                .msg("stale_netavark.closed", &[("ports", closed.join(", "))]);
        }
        if !foreign.is_empty() {
            let evidence = foreign.iter().map(|n| format!("network {} is not one of Konak's Podman networks (left by a removed distro?) but still forwards port {}", n.id, n.ports.iter().map(u16::to_string).collect::<Vec<_>>().join(", "))).collect::<Vec<_>>().join("; ");
            let fix = format!(
                "In Konak's distro as root, delete only that network's rules: {}. Then run `podman network reload --all`. Do not delete the shared `inet netavark` table.",
                foreign.iter().map(foreign_fix).collect::<Vec<_>>().join("; ")
            );
            let ports = foreign.iter().flat_map(|n| n.ports.iter().map(u16::to_string)).collect::<Vec<_>>().join(", ");
            return Check { check: "stale_netavark", status: "fail", evidence, fix, code: "", args: BTreeMap::new() }.msg("stale_netavark.foreign", &[("ports", ports)]);
        }
        if !stale.is_empty() {
            let evidence = format!(
                "port forwards to addresses no running container has (left from before the distro restarted), which may take the app's port: {}",
                stale.iter().map(|s| format!("{} -> {}", s.port, s.addr)).collect::<Vec<_>>().join(", ")
            );
            let fix = format!(
                "In Konak's distro as root, delete only these rules: {}. konak-boot.service removes them at each boot of Konak's distro. Do not delete the shared `inet netavark` table.",
                stale_forward_fix(&stale)
            );
            let mut ports: Vec<u16> = stale.iter().map(|s| s.port).collect();
            ports.sort_unstable();
            ports.dedup();
            let ports = ports.iter().map(u16::to_string).collect::<Vec<_>>().join(", ");
            return Check { check: "stale_netavark", status: "fail", evidence, fix, code: "", args: BTreeMap::new() }.msg("stale_netavark.old_address", &[("ports", ports)]);
        }
    }
    if !closed.is_empty() {
        return check("stale_netavark", "warn", format!("published ports not answering on 127.0.0.1 from Windows: {} (container still starting, or stale DNAT rules)", closed.join(", ")), FIX)
            .msg("stale_netavark.closed", &[("ports", closed.join(", "))]);
    }
    let open = f.probes.iter().filter(|p| p.open).count();
    check("stale_netavark", "ok", format!("{containers} running containers, {open} published ports answering"), "")
        .msg("stale_netavark.ok", &[("containers", containers.to_string()), ("open", open.to_string())])
}

pub fn keepalive(f: &Facts) -> Check {
    const START: &str = "Start Konak (or quit and restart it from the tray); its supervisor restarts the keepalive within 10 s.";
    let Some(hb) = &f.heartbeat else { return check("keepalive", "warn", "no supervisor heartbeat: Konak's tray app has not run yet", START).msg("keepalive.no_heartbeat", &[]) };
    if hb.stale(f.now) {
        return check("keepalive", "fail", format!("supervisor heartbeat is {} s old (stale after {HEARTBEAT_STALE_S} s)", hb.age(f.now)), START).msg("keepalive.stale", &[("age", hb.age(f.now).to_string())]);
    }
    let pid = hb.pids.keepalive.map(|p| p.to_string()).unwrap_or_else(|| "none".into());
    let wsl = f.keepalive_image.as_deref().is_some_and(|i| i.to_lowercase().ends_with("wsl.exe"));
    if !wsl {
        return check("keepalive", "fail", format!("keepalive pid {pid} is not a live wsl.exe"), START).msg("keepalive.not_running", &[]);
    }
    if !f.distro.running {
        return check("keepalive", "fail", format!("keepalive pid {pid} alive but {}", not_running(&f.distro)), START).msg("distro_down", &[]);
    }
    check("keepalive", "ok", format!("keepalive pid {pid} alive, distro {} running", f.distro.name), "").msg("keepalive.ok", &[])
}

pub fn port80(f: &Facts) -> Check {
    let net = match &f.net {
        Ok(n) => n,
        Err(e) => return check("port80_owner", "warn", e.clone(), "Run the check again; PowerShell's NetTCPIP module must be available.").msg("port80_owner.net_error", &[]),
    };
    let Some(ip) = &f.lan_ip else { return check("port80_owner", "warn", "no LAN IP", "Connect the PC to the home network.").msg("no_network", &[]) };
    let caddy = KonakCaddy::new(f.heartbeat.as_ref(), f.now, &f.caddy);
    let relevant: Vec<&Listener> = net.port80.iter().filter(|l| l.address == *ip || l.address == "0.0.0.0" || l.address == "::").collect();
    let konak = |l: &Listener| caddy.is(l);
    // The first other program, as "httpd.exe (pid 4120)", for the panel's message.
    let owner = relevant.iter().find(|l| !konak(l)).map(|l| {
        let image = l.image.as_deref().map(|i| i.rsplit(['\\', '/']).next().unwrap_or(i).to_string()).unwrap_or_else(|| "?".into());
        format!("{image} (pid {})", l.pid)
    });
    let others: Vec<String> = relevant.iter().filter(|l| !konak(l)).map(|l| format!("{} pid {} {}", l.address, l.pid, l.image.as_deref().unwrap_or("(image unknown)"))).collect();
    // Konak's Caddy on the fallback port: apps stay reachable there, so a warning, not a failure.
    let fallback = f.heartbeat.as_ref().map(|h| h.web_ports).unwrap_or_default();
    let on_fallback = f.heartbeat.as_ref().is_some_and(|h| !h.stale(f.now) && h.web_ports.is_fallback()) && net.fallback_http.iter().any(|l| konak_listener(l, ip, caddy));
    let serving = format!("Konak serves its apps on the fallback ports instead: {} (HTTPS port {})", fallback.url(false, "<name>"), fallback.https);
    if !others.is_empty() {
        let evidence = format!("port 80 on {ip} held by another program: {}", others.join("; "));
        if on_fallback {
            return check("port80_owner", "warn", format!("{evidence}; {serving}"), "Stopping or reconfiguring that program frees port 80; Konak then returns to port 80 by itself within about 2 minutes.")
                .msg("port80_owner.fallback", &[("owner", owner.clone().unwrap_or_default()), ("port", fallback.http.to_string())]);
        }
        return check("port80_owner", "fail", evidence, "Stop or reconfigure that program so port 80 on the LAN IP is free; Konak's Caddy then takes it within 10 s.")
            .msg("port80_owner.taken", &[("owner", owner.unwrap_or_default())]);
    }
    // No Windows program listens, yet the port cannot be bound: under mirrored networking a Linux
    // service in a WSL distro holds it, and Windows lists no listener for it (.audit/mirrored/12).
    // In NAT mode no Linux socket can hold the LAN address, so no distro is blamed there.
    let held_unseen = relevant.is_empty() && f.port80_bindable == Some(false);
    // Unknown (Konak's distro down) counts as mirrored: there netstat cannot show the holder.
    let mirrored = f.wsl_net.as_deref().is_none_or(|o| parse_wsl_net(o).0.as_deref() == Some("mirrored"));
    let wsl_service = held_unseen && mirrored;
    let held_unseen = held_unseen && !mirrored;
    const UNSEEN_FIX: &str = "Find the program with `netstat -ano | findstr :80` in a command prompt, then stop or reconfigure it; Konak then takes port 80 by itself.";
    let unseen_evidence = format!("port 80 on {ip} cannot be bound, but Windows lists no program listening on it");
    const WSL_FIX: &str = "Stop or reconfigure the web server (nginx, apache2, caddy, ...) listening on port 80 in another WSL distro, e.g. `sudo systemctl stop nginx` there; Konak then takes port 80 by itself.";
    let wsl_evidence = format!("port 80 on {ip} cannot be bound but no Windows program listens on it: a service in a WSL distro probably holds it (mirrored networking)");
    if on_fallback {
        if wsl_service {
            return check("port80_owner", "warn", format!("{wsl_evidence}; {serving}"), WSL_FIX).msg("port80_owner.wsl_service", &[]);
        }
        if held_unseen {
            return check("port80_owner", "warn", format!("{unseen_evidence}; {serving}"), UNSEEN_FIX).msg("port80_owner.held_unseen", &[]);
        }
        return check("port80_owner", "warn", format!("port 80 on {ip} is free again; {serving} until port 80 tests free twice, a minute apart"), "Nothing to do: Konak returns to port 80 by itself within about 2 minutes.")
            .msg("port80_owner.returning", &[]);
    }
    match relevant.first() {
        Some(l) => check("port80_owner", "ok", format!("Konak's caddy (pid {}) listens on {}:80", l.pid, l.address), "").msg("port80_owner.ok", &[]),
        None if wsl_service => check("port80_owner", "fail", wsl_evidence, WSL_FIX).msg("port80_owner.wsl_service", &[]),
        None if held_unseen => check("port80_owner", "fail", unseen_evidence, UNSEEN_FIX).msg("port80_owner.held_unseen", &[]),
        None if f.heartbeat.as_ref().is_some_and(|h| !h.stale(f.now) && h.lan_blocked) => {
            check("port80_owner", "warn", format!("nothing listens on {ip}:80: Konak keeps Caddy off the LAN while its firewall rules are missing"), "Use Repair network access in the panel (one administrator prompt).").msg("port80_owner.lan_blocked", &[])
        }
        None => {
            let failures = f.heartbeat.as_ref().map_or(0, |h| h.caddy_failures);
            let why = if failures > 0 { format!("; Konak's caddy exited {failures} times in a row (see logs\\caddy.log)") } else { String::new() };
            check("port80_owner", "warn", format!("nothing listens on {ip}:80{why}"), "Start Konak from the tray; its supervisor starts Caddy.").msg("port80_owner.nothing", &[])
        }
    }
}

pub fn lan_adapter(f: &Facts) -> Check {
    let Some(ip) = &f.lan_ip else { return check("lan_adapter", "fail", "no IPv4 default route", "Connect the PC to the home network (Ethernet or Wi-Fi).").msg("no_network", &[]) };
    let adapter = f.net.as_ref().ok().and_then(|n| n.adapter.clone());
    let name = adapter.as_ref().map(|a| format!("{} ({})", a.alias, a.description)).unwrap_or_else(|| "unknown adapter".into());
    if adapter.as_ref().is_some_and(Adapter::is_virtual) {
        return check("lan_adapter", "fail", format!("LAN IP {ip} is on virtual adapter {name}"), "Disable the VPN or virtual switch that holds the default route, or give the physical adapter a lower interface metric.")
            .msg("lan_adapter.virtual", &[("adapter", adapter.as_ref().map(|a| a.alias.clone()).unwrap_or_default())]);
    }
    match f.heartbeat.as_ref().filter(|h| !h.stale(f.now)).and_then(|h| h.lan_ip.clone()) {
        Some(served) if served != *ip => check("lan_adapter", "warn", format!("supervisor serves {served}, current LAN IP is {ip} on {name}"), "Wait 10 s for the supervisor to follow the new IP; if it stays, restart Konak.")
            .msg("lan_adapter.ip_changed", &[]),
        _ => check("lan_adapter", "ok", format!("LAN IP {ip} on {name}"), "")
            .msg("lan_adapter.ok", &[("ip", ip.clone()), ("adapter", adapter.as_ref().map(|a| a.alias.clone()).unwrap_or_default())]),
    }
}

/// `WSLNET_SH` output: (mode, ephemeral port range). The mode is `wslinfo`'s, else `mirrored` when
/// the `loopback0` interface exists; `None` when neither tells.
pub fn parse_wsl_net(out: &str) -> (Option<String>, Option<(u16, u16)>) {
    let field = |key: &str| out.lines().find_map(|l| l.strip_prefix(key).map(str::trim)).filter(|v| !v.is_empty());
    let mode = field("mode ").map(str::to_lowercase).or_else(|| out.lines().any(|l| l.trim() == "marker loopback0").then(|| "mirrored".to_string()));
    let range = field("range ").and_then(|r| {
        let mut w = r.split_whitespace().map(str::parse::<u16>);
        Some((w.next()?.ok()?, w.next()?.ok()?))
    });
    (mode, range)
}

pub fn wsl_networking(f: &Facts) -> Check {
    let Some(out) = &f.wsl_net else { return distro_unavailable("wsl_networking", f) };
    let (mode, range) = parse_wsl_net(out);
    // No `wslinfo --networking-mode` (an older WSL) and no `loopback0`: every mode Konak can meet
    // there is NAT.
    let inferred = mode.is_none();
    let mode = mode.unwrap_or_else(|| "nat".to_string());
    let shown_range = range.map(|(lo, hi)| format!("{lo}-{hi}")).unwrap_or_else(|| "unknown".into());
    // Only mirrored mode reserves the distro's ephemeral range on Windows. On the fallback the pair
    // in use counts; on 80/443 a warning only when no fallback pair is left outside the range.
    let inside = |p: &WebPorts, (lo, hi): (u16, u16)| [p.http, p.https].iter().any(|x| (lo..=hi).contains(x));
    let blocked = range.filter(|_| mode == "mirrored").and_then(|r| match f.heartbeat.as_ref().map(|h| h.web_ports).filter(|p| p.is_fallback()) {
        Some(active) => inside(&active, r).then_some((active, r)),
        None => WebPorts::FALLBACKS.iter().all(|p| inside(p, r)).then_some((WebPorts::FALLBACKS[0], r)),
    });
    if let Some((pair, (lo, hi))) = blocked {
        let ports = format!("{}/{}", pair.http, pair.https);
        return check(
            "wsl_networking",
            "warn",
            format!("WSL networking mode mirrored; the fallback web ports {ports} lie inside the distro's ephemeral port range {lo}-{hi}, which mirrored mode reserves on Windows"),
            "Free port 80 on the LAN IP so Konak serves on 80/443; the fallback ports cannot be used while WSL reserves them.",
        )
        .msg("wsl_networking.fallback_reserved", &[("ports", ports), ("range", format!("{lo}-{hi}"))]);
    }
    let shown_range = if inferred { format!("{shown_range}; mode inferred: no wslinfo networking mode and no loopback0 interface") } else { shown_range };
    match mode.as_str() {
        "nat" => check("wsl_networking", "ok", format!("WSL networking mode nat; distro ephemeral port range {shown_range}"), "").msg("wsl_networking.nat", &[("mode", "nat".into())]),
        "mirrored" => check("wsl_networking", "ok", format!("WSL networking mode mirrored; distro ephemeral port range {shown_range} (reserved on Windows in this mode)"), "").msg("wsl_networking.mirrored", &[("mode", "mirrored".into())]),
        other => check(
            "wsl_networking",
            "warn",
            format!("WSL networking mode {other:?}: Konak is built for nat and mirrored"),
            "Check `networkingMode` in %UserProfile%\\.wslconfig (nat or mirrored) and run `wsl --version`; Konak never edits .wslconfig.",
        )
        .msg("wsl_networking.unknown", &[]),
    }
}

/// Konak's app store: the btrfs file system mounted at the apps folder, writable. Every app's
/// state lives there; without it no app starts, and btrfs turns it read-only after a write error
/// (its file's disk running full).
pub fn store(f: &Facts) -> Check {
    let Some(out) = &f.store else { return distro_unavailable("store", f) };
    let line = out.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("none");
    let (fstype, options) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    if fstype != "btrfs" {
        return check("store", "fail", format!("/var/lib/konak/apps: {line}"), "Quit Konak from the tray icon and start it again; it mounts the app storage at its start and says why when it cannot.").msg("store.not_mounted", &[]);
    }
    if options.trim().split(',').any(|o| o == "ro") {
        return check("store", "fail", format!("/var/lib/konak/apps: {line}"), "Free up space on the drive that holds Konak, then restart the PC.").msg("store.read_only", &[]);
    }
    check("store", "ok", format!("/var/lib/konak/apps: {line}"), "").msg("store.ok", &[])
}

/// Free room on Konak's drive below which the panel and diagnose warn: once that drive is full,
/// btrfs turns the app store, and with it every app's state, read-only.
pub const LOW_DRIVE_BYTES: u64 = 10 * 1024 * MB;

/// Whether `free` bytes on Konak's drive is low enough to warn (`LOW_DRIVE_BYTES`).
pub fn drive_low(free: u64) -> bool {
    free < LOW_DRIVE_BYTES
}

/// Konak's drive (the one that holds the distro's disk) before it fills, with its free room in GB.
pub fn drive_space(f: &Facts) -> Check {
    let Some((free, total)) = f.konak_drive else {
        return check("disk_space", "warn", "the free space of the drive that holds Konak could not be read", "Run the check again.").msg("disk_space.unknown", &[]);
    };
    let gb = format!("{:.1}", free as f64 / (1024 * MB) as f64);
    let evidence = format!("{gb} GB free of {:.1} GB on the drive that holds Konak", total as f64 / (1024 * MB) as f64);
    if drive_low(free) {
        return check("disk_space", "warn", evidence, "Free up space on that drive: when it is full, every app's storage turns read-only.").msg("disk_space.low", &[("free", gb)]);
    }
    check("disk_space", "ok", evidence, "").msg("disk_space.ok", &[("free", gb)])
}

pub fn diagnose(f: &Facts) -> Vec<Check> {
    vec![forward_policy(f), stale_netavark(f), keepalive(f), port80(f), lan_adapter(f), wsl_networking(f), store(f), drive_space(f)]
}

/// The checks of `facts` as the panel and MCP clients get them: redacted with the secret values of
/// the installed apps, read within `limit` (and only from a running distro, so nothing starts it).
/// When those values cannot be read in time, nothing the distro answered is shown (it could hold a
/// secret): the distro counts as hung, and the checks that need it say so.
pub fn redacted_checks(paths: &Paths, mut facts: Facts, limit: std::time::Duration) -> Vec<Check> {
    use crate::redact::Redactor;
    let patterns_only = || Redactor::new(vec![]);
    // A distro that hung during `gather` may have answered the reads before it: with no secret
    // values to redact them, those answers go too.
    let r = match (facts.distro.running && !facts.distro_hung).then(|| Redactor::load_within(paths, limit)) {
        None if !facts.distro_hung => patterns_only(),
        Some(Ok(r)) => r,
        _ => {
            facts = Facts { distro_hung: true, forward: None, netavark: None, wsl_net: None, store: None, probes: vec![], ..facts };
            patterns_only()
        }
    };
    diagnose(&facts)
        .into_iter()
        .map(|c| Check { evidence: r.apply(&c.evidence), fix: r.apply(&c.fix), args: c.args.iter().map(|(k, v)| (*k, r.apply(v))).collect(), ..c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// This PC's disk numbers are real drives: Konak's (which holds the distro's disk; a VHDX's
    /// virtual size says nothing about the room left), then each other drive an app's folder is on,
    /// once, in letter order.
    /// Ledger 04 Tier 1 #7: a hung WSL service (`wsl -l` never answers) ends at the limit and is
    /// told as not responding, not as a missing distro.
    #[test]
    fn a_hung_wsl_list_ends_at_its_limit() {
        let paths = crate::settings::tests::temp_paths("diag-hung");
        let hang = crate::shell::fake::hanging_wsl("diag-list");
        let started = std::time::Instant::now();
        let d = {
            let _wsl = crate::shell::fake::wsl_program(&hang);
            distro_within(&paths, std::time::Duration::from_secs(2))
        };
        let took = started.elapsed();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(took < std::time::Duration::from_secs(8), "{took:?}");
        assert!(d.exists && !d.running && d.may_be_running(), "{d:?}");
        assert_eq!(d.state.as_deref(), Some(NOT_RESPONDING));
        assert!(not_running(&d).starts_with("WSL is not responding"), "{}", not_running(&d));
    }

    #[test]
    fn the_folder_drives_are_the_other_drives_once() {
        let folders = [r"D:\Cloud", r"c:\Users\Jane\Pictures", r"d:\Films", r"E:\Photos\x", r"\\server\share", "relative"].map(String::from);
        let konak = Path::new(r"C:\Users\Jane\AppData\Local\Konak");
        assert_eq!(folder_drives(konak, &folders, &|_| false), ["D:", "E:"]);
        // A network drive is left out: an offline one would hold up every This PC poll.
        assert_eq!(folder_drives(konak, &folders, &|l| l == "E:"), ["D:"]);
        assert!(!is_network_drive("C:"), "the system drive is local");
        assert!(on_network(r"\\nas\Backups", &|_| false) && on_network("//nas/Backups", &|_| false));
        assert!(on_network(r"Z:\Backups", &|l| l == "Z:") && !on_network(r"D:\Backups", &|l| l == "Z:"));
        assert!(!on_network(r"C:\Users\x", &is_network_drive));
        let paths = crate::settings::tests::temp_paths("host-drives");
        let (konak, others) = drives(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(konak["free_bytes"].as_u64().is_some_and(|f| f > 0) && konak["letter"].is_string(), "{konak}");
        assert_eq!(others, serde_json::json!([]), "no app installed, no folder drive");
    }

    #[test]
    fn finds_this_process_parent() {
        let me = std::process::id();
        let parent = parent_pid(me).expect("the test runner has a parent");
        assert_ne!(parent, me);
        assert_eq!(parent_pid(u32::MAX), None);
    }

    #[test]
    fn decodes_utf16_and_utf8() {
        let s = "  NAME      STATE   VERSION\r\n* Ubuntu-24.04  Running 2\r\n";
        let utf16: Vec<u8> = [0xFF, 0xFE].into_iter().chain(s.encode_utf16().flat_map(u16::to_le_bytes)).collect();
        assert_eq!(decode_wsl(&utf16), s);
        assert_eq!(decode_wsl(s.as_bytes()), s);
        assert_eq!(decode_wsl("ab\0".as_bytes()), "ab");
    }

    #[test]
    fn parses_wsl_lists() {
        let text = "  NAME            STATE           VERSION\r\n* Ubuntu-24.04    Running         2\r\n  konak-podman    Stopped         2\r\n  docker-desktop  Durduruldu      2\r\n\r\n";
        let rows = parse_list_v(text);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0], ("Ubuntu-24.04".into(), "Running".into(), 2));
        assert_eq!(rows[2], ("docker-desktop".into(), "Durduruldu".into(), 2));
        // A Turkish header is skipped too: its last column is not a number.
        assert!(parse_list_v("  AD   DURUM   SÜRÜM\r\n").is_empty());
        assert_eq!(parse_running("Ubuntu-24.04\r\nkonak-podman\r\n\r\n"), vec!["Ubuntu-24.04", "konak-podman"]);
    }

    #[test]
    fn parses_free_and_df() {
        let free = "               total        used        free      shared  buff/cache   available\nMem:           15911        1203       13850           3        1088       14707\nSwap:           4096           0        4096\n";
        assert_eq!(parse_free(free), Some(Usage { total_mb: 15911, used_mb: 1203, available_mb: 14707 }));
        let df = "Filesystem     1048576-blocks  Used Available Capacity Mounted on\n/dev/sdd              1031018  4210    974364       1% /\n";
        assert_eq!(parse_df(df), Some(Usage { total_mb: 1031018, used_mb: 4210, available_mb: 974364 }));
        assert_eq!(parse_free("nonsense"), None);
    }

    /// A running distro that did not answer (hung after a Windows boot) is told as hung, with the
    /// way out, not as a missing tool or a stopped distro.
    #[test]
    fn a_hung_distro_is_told_as_hung() {
        let f = Facts { forward: None, netavark: None, wsl_net: None, store: None, distro_hung: true, ..facts() };
        for c in [forward_policy(&f), stale_netavark(&f), wsl_networking(&f), store(&f)] {
            assert_eq!((c.status, c.code), ("fail", "distro_hung"), "{}", c.check);
            // A slow distro (right after a Windows start) answers a minute later: that comes first.
            assert!(c.fix.starts_with("Wait a minute and diagnose again") && c.fix.contains("restart Windows"), "{}", c.fix);
        }
        let stopped = Facts { distro_hung: false, ..f };
        assert_eq!(forward_policy(&stopped).code, "distro_down");
    }

    /// Diagnose redacts what the distro answered with its `.env` secret values. When that read
    /// does not answer within its limit, no answer of the distro is shown unredacted: the checks
    /// that need the distro say it is hung, and the call still ends.
    #[test]
    fn diagnose_without_the_secret_values_shows_the_distro_hung() {
        let paths = crate::settings::tests::temp_paths("diag-redact-hung");
        let hang = crate::shell::fake::hanging_wsl("diag");
        let f = Facts { forward: Some("## nft\nhook forward secret-from-the-distro\n".into()), ..facts() };
        let started = std::time::Instant::now();
        let checks = std::thread::spawn(move || {
            let _wsl = crate::shell::fake::wsl_program(&hang);
            redacted_checks(&paths, f, std::time::Duration::from_secs(2))
        });
        while !checks.is_finished() && started.elapsed() < std::time::Duration::from_secs(10) {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert!(checks.is_finished(), "diagnose still runs after {:?}", started.elapsed());
        let checks = checks.join().unwrap();
        for name in ["forward_policy", "stale_netavark", "wsl_networking", "store"] {
            let c = checks.iter().find(|c| c.check == name).unwrap();
            assert_eq!((c.status, c.code), ("fail", "distro_hung"), "{name}");
        }
        assert!(!format!("{checks:?}").contains("secret-from-the-distro") && !format!("{checks:?}").contains("jellyfin"), "{checks:?}");
    }

    /// A distro that hung after some reads answered (gather stops at the first read that did not):
    /// those answers are not shown either; the secret values were never read to redact them.
    #[test]
    fn diagnose_of_a_distro_that_hung_midway_shows_none_of_its_answers() {
        let paths = crate::settings::tests::temp_paths("diag-hung-midway");
        let f = Facts { forward: Some("## nft
hook forward policy accept; secret-from-the-distro
".into()), netavark: None, wsl_net: None, store: None, distro_hung: true, ..facts() };
        let checks = redacted_checks(&paths, f, std::time::Duration::from_secs(2));
        for name in ["forward_policy", "stale_netavark", "wsl_networking", "store"] {
            let c = checks.iter().find(|c| c.check == name).unwrap();
            assert_eq!((c.status, c.code), ("fail", "distro_hung"), "{name}");
        }
        assert!(!format!("{checks:?}").contains("secret-from-the-distro") && !format!("{checks:?}").contains("jellyfin"), "{checks:?}");
    }

    /// A read that wsl itself failed (a WSL error, a non-zero exit) is not script output: the checks
    /// would read it as a missing tool or an unmounted store. It counts as not answering.
    #[test]
    fn a_failed_wsl_read_counts_as_not_answering() {
        let paths = crate::settings::tests::temp_paths("diag-wsl-failed");
        let running = Distro { name: "konak".into(), exists: true, running: true, state: None, version: Some(2) };
        let _fake = crate::shell::fake::distro(|_, _| crate::shell::Out { ok: false, code: Some(-1), text: "Wsl/Service/E_UNEXPECTED\r\n".into() });
        assert_eq!(in_distro(&paths, &running, FORWARD_SH).as_deref(), Some("distro_not_responding"));
        drop(_fake);
        let _fake = crate::shell::fake::distro(|_, _| crate::shell::Out { ok: true, code: Some(0), text: "## nft\n".into() });
        assert_eq!(in_distro(&paths, &running, FORWARD_SH).as_deref(), Some("## nft\n"));
    }

    fn facts() -> Facts {
        Facts {
            now: 1000,
            distro: Distro { name: "konak".into(), exists: true, running: true, state: Some("Running".into()), version: Some(2) },
            heartbeat: Some(Heartbeat { last_tick_unix: 995, lan_ip: Some("192.168.1.5".into()), names: vec!["konak".into()], pids: Pids { keepalive: Some(11), caddy: Some(22), mdns: Some(33) }, https_available: true, caddy_failures: 0, web_ports: WebPorts::STANDARD, port80_owner: None, lan_blocked: false, ip_sites_dropped: vec![] }),
            lan_ip: Some("192.168.1.5".into()),
            net: Ok(NetFacts {
                adapter: Some(Adapter { alias: "Ethernet".into(), description: "Intel(R) Ethernet I225-V".into(), index: 7, category: "Private".into() }),
                firewall: vec![],
                port80: vec![Listener { address: "192.168.1.5".into(), pid: 22, image: Some(r"C:\Konak\bin\caddy.exe".into()) }],
                fallback_http: vec![],
            }),
            keepalive_image: Some(r"C:\Windows\System32\wsl.exe".into()),
            caddy: r"C:\Konak\bin\caddy.exe".into(),
            forward: Some("## nft\n\t\ttype filter hook forward priority filter; policy accept;\n".into()),
            netavark: Some("table present\ncontainer jellyfin\nport jellyfin 17101\n".into()),
            wsl_net: Some("mode nat\nrange 32768\t60999\n".into()),
            store: Some("btrfs rw,noatime,discard=async\n".into()),
            distro_hung: false,
            konak_drive: Some((400 * 1024 * MB, 900 * 1024 * MB)),
            probes: vec![probe("jellyfin", 17101, true)],
            port80_bindable: Some(false),
        }
    }

    fn probe(name: &str, port: u16, open: bool) -> PortProbe {
        PortProbe { name: name.into(), port, open }
    }

    fn statuses(f: &Facts) -> Vec<&'static str> {
        diagnose(f).iter().map(|c| c.status).collect()
    }

    #[test]
    fn healthy_facts_pass_every_check() {
        let f = facts();
        let checks = diagnose(&f);
        assert_eq!(checks.iter().map(|c| c.check).collect::<Vec<_>>(), ["forward_policy", "stale_netavark", "keepalive", "port80_owner", "lan_adapter", "wsl_networking", "store", "disk_space"]);
        assert!(checks.iter().all(|c| c.status == "ok" && c.fix.is_empty()), "{checks:?}");
        assert_eq!(checks.iter().map(|c| c.code).collect::<Vec<_>>(), ["forward_policy.ok", "stale_netavark.ok", "keepalive.ok", "port80_owner.ok", "lan_adapter.ok", "wsl_networking.nat", "store.ok", "disk_space.ok"]);
    }

    /// The app store (the btrfs file mounted at the apps folder) is checked: mounted, btrfs and
    /// writable, each failure with its own code; without the distro, a warning.
    #[test]
    fn the_app_store_is_checked() {
        let mut f = facts();
        let mut code_of = |out: Option<&str>| {
            f.store = out.map(String::from);
            let c = store(&f);
            (c.status, c.code)
        };
        assert_eq!(code_of(Some("btrfs rw,noatime,discard=async\n")), ("ok", "store.ok"));
        assert_eq!(code_of(Some("none\n")), ("fail", "store.not_mounted"));
        assert_eq!(code_of(Some("ext4 rw,relatime\n")), ("fail", "store.not_mounted"));
        assert_eq!(code_of(Some("btrfs ro,noatime\n")), ("fail", "store.read_only"));
        assert_eq!(code_of(None), ("warn", "distro_down"));
    }

    /// Konak's drive is checked before it fills: under 10 GiB free is a warning (a full drive turns
    /// every app's state read-only); a drive that cannot be read is a warning too.
    #[test]
    fn a_nearly_full_konak_drive_is_a_warning() {
        let mut f = facts();
        let mut code_of = |drive: Option<(u64, u64)>| {
            f.konak_drive = drive;
            let c = drive_space(&f);
            (c.status, c.code, c.args.get("free").cloned(), c.fix.is_empty())
        };
        let gib = 1024 * MB;
        assert_eq!(code_of(Some((50 * gib, 900 * gib))), ("ok", "disk_space.ok", Some("50.0".into()), true));
        assert_eq!(code_of(Some((10 * gib, 900 * gib))), ("ok", "disk_space.ok", Some("10.0".into()), true));
        assert_eq!(code_of(Some((10 * gib - 1, 900 * gib))), ("warn", "disk_space.low", Some("10.0".into()), false));
        assert_eq!(code_of(Some((gib / 2, 60 * gib))), ("warn", "disk_space.low", Some("0.5".into()), false));
        assert_eq!(code_of(None), ("warn", "disk_space.unknown", None, false));
        assert!(drive_low(9 * gib) && !drive_low(11 * gib));
    }

    #[test]
    fn problems_are_reported_with_a_fix() {
        let mut f = facts();
        f.forward = Some("## nft\n\t\ttype filter hook forward priority filter; policy drop;\n## iptables-legacy\n-P FORWARD DROP\n".into());
        f.netavark = Some("table missing\ncontainer jellyfin\nport jellyfin 17101\n".into());
        f.probes = vec![probe("jellyfin", 17101, false)];
        f.keepalive_image = None;
        f.net.as_mut().unwrap().port80 = vec![Listener { address: "0.0.0.0".into(), pid: 4, image: Some(r"C:\Windows\System32\httpd.exe".into()) }];
        f.net.as_mut().unwrap().adapter = Some(Adapter { alias: "vEthernet (WSL)".into(), description: "Hyper-V Virtual Ethernet Adapter".into(), index: 3, category: "Public".into() });
        let checks = diagnose(&f);
        // wsl_networking never fails; it is ok here.
        assert!(checks[..5].iter().all(|c| c.status == "fail" && !c.fix.is_empty()), "{checks:?}");
        assert!(checks[0].evidence.contains("-P FORWARD DROP"));
        assert!(checks[3].evidence.contains("httpd.exe"));
        assert!(checks[1].fix.contains("podman network reload --all") && !checks[1].fix.contains("nft delete"));
        assert_eq!(checks.iter().map(|c| c.code).collect::<Vec<_>>(), ["forward_policy.drop", "stale_netavark.table_missing", "keepalive.not_running", "port80_owner.taken", "lan_adapter.virtual", "wsl_networking.nat", "store.ok", "disk_space.ok"]);
        assert_eq!(checks[3].args["owner"], "httpd.exe (pid 4)");
        assert_eq!(checks[4].args["adapter"], "vEthernet (WSL)");
        let nic = |alias: &str, description: &str| Adapter { alias: alias.into(), description: description.into(), index: 1, category: "Private".into() };
        assert!(!nic("Ethernet", "Microsoft Hyper-V Network Adapter").is_virtual(), "a VM's own NIC is its real adapter");
        assert!(nic("vEthernet (Default Switch)", "Hyper-V Virtual Ethernet Adapter").is_virtual());

        // Only a closed port while the table exists: a warning (container may still be starting).
        let mut f = facts();
        f.netavark = Some("table present\ncontainer immich\nport immich 17102\n".into());
        f.probes = vec![probe("immich", 17102, false)];
        assert_eq!(stale_netavark(&f).status, "warn");
        assert!(stale_netavark(&f).evidence.contains("immich:17102"));
    }

    // Run 3 of the spike (finding N1): the dead konak-subnettest network 872ecb86 still forwards
    // 17105, in front of the forgejo network 655c363a of Konak's own Podman.
    const N1_BEFORE: &str = include_str!("testdata/nft-stale-before-forgejo.txt");
    const N1_AFTER: &str = include_str!("testdata/nft-after-stale-cleanup.txt");
    const FORGEJO_NET: &str = "655c363a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6";
    const DEFAULT_NET: &str = "2f259bab93aaaaa2542ba43ef33eb990d0999ee1b9924b557b7be53c0b7a1bb9";

    #[test]
    fn parses_the_n1_dump_and_finds_the_foreign_network() {
        let t = parse_nft_text(N1_BEFORE);
        assert!(t.chains.contains(&"nv_872ecb86_10_234_0_0_nm24_dnat".to_string()));
        let dnat: Vec<&NftRule> = t.rules.iter().filter(|r| r.chain == "NETAVARK-HOSTPORT-DNAT").collect();
        assert_eq!(dnat.len(), 3);
        assert_eq!(dnat[0], &NftRule { chain: "NETAVARK-HOSTPORT-DNAT".into(), handle: None, dports: vec![17105], jump: Some("nv_872ecb86_10_234_0_0_nm24_dnat".into()), dnat: None });

        let found = foreign_konak_dnat(&t, &[FORGEJO_NET, DEFAULT_NET]);
        assert_eq!(
            found,
            vec![ForeignNetwork {
                id: "872ecb86".into(),
                ports: vec![17105],
                jumps: vec![("POSTROUTING".into(), None), ("NETAVARK-HOSTPORT-DNAT".into(), None)],
                chains: vec!["nv_872ecb86_10_234_0_0_nm24".into(), "nv_872ecb86_10_234_0_0_nm24_dnat".into()],
            }]
        );
        // The spike's 8000 forward (network ff1513d2, another distro) is outside Konak's ports.
        // Without forgejo's network known, its 17105 forward is foreign too.
        assert_eq!(foreign_konak_dnat(&t, &[DEFAULT_NET]).iter().map(|n| n.id.as_str()).collect::<Vec<_>>(), ["872ecb86", "655c363a"]);
        // After the manual cleanup nothing is left to report.
        assert!(foreign_konak_dnat(&parse_nft_text(N1_AFTER), &[DEFAULT_NET]).is_empty());
    }

    #[test]
    fn reads_handles_from_text_and_json() {
        let text = "table inet netavark { # handle 7\n\tchain NETAVARK-HOSTPORT-DNAT { # handle 4\n\t\tip daddr 127.0.0.1 tcp dport 17105 jump nv_872ecb86_10_234_0_0_nm24_dnat # handle 105\n\t}\n\tchain POSTROUTING { # handle 2\n\t\ttype nat hook postrouting priority srcnat; policy accept;\n\t\tip saddr 10.234.0.0/24 jump nv_872ecb86_10_234_0_0_nm24 # handle 103\n\t}\n\tchain nv_872ecb86_10_234_0_0_nm24 { # handle 50\n\t\tip daddr 10.234.0.0/24 accept # handle 51\n\t}\n\tchain nv_872ecb86_10_234_0_0_nm24_dnat { # handle 52\n\t\tip daddr 127.0.0.1 tcp dport 17105 dnat ip to 10.234.0.2:3000 # handle 53\n\t}\n}\n";
        let json = r#"{"nftables": [{"metainfo": {"version": "1.0.9", "json_schema_version": 1}},
            {"table": {"family": "inet", "name": "netavark", "handle": 7}},
            {"chain": {"family": "inet", "table": "netavark", "name": "NETAVARK-HOSTPORT-DNAT", "handle": 4}},
            {"chain": {"family": "inet", "table": "netavark", "name": "POSTROUTING", "handle": 2, "type": "nat", "hook": "postrouting", "prio": 100, "policy": "accept"}},
            {"chain": {"family": "inet", "table": "netavark", "name": "nv_872ecb86_10_234_0_0_nm24", "handle": 50}},
            {"chain": {"family": "inet", "table": "netavark", "name": "nv_872ecb86_10_234_0_0_nm24_dnat", "handle": 52}},
            {"rule": {"family": "inet", "table": "netavark", "chain": "NETAVARK-HOSTPORT-DNAT", "handle": 105, "expr": [
                {"match": {"op": "==", "left": {"payload": {"protocol": "ip", "field": "daddr"}}, "right": "127.0.0.1"}},
                {"match": {"op": "==", "left": {"payload": {"protocol": "tcp", "field": "dport"}}, "right": 17105}},
                {"jump": {"target": "nv_872ecb86_10_234_0_0_nm24_dnat"}}]}},
            {"rule": {"family": "inet", "table": "netavark", "chain": "POSTROUTING", "handle": 103, "expr": [
                {"match": {"op": "==", "left": {"payload": {"protocol": "ip", "field": "saddr"}}, "right": {"prefix": {"addr": "10.234.0.0", "len": 24}}}},
                {"jump": {"target": "nv_872ecb86_10_234_0_0_nm24"}}]}},
            {"rule": {"family": "inet", "table": "netavark", "chain": "nv_872ecb86_10_234_0_0_nm24", "handle": 51, "expr": [{"accept": null}]}},
            {"rule": {"family": "inet", "table": "netavark", "chain": "nv_872ecb86_10_234_0_0_nm24_dnat", "handle": 53, "expr": [
                {"match": {"op": "==", "left": {"payload": {"protocol": "tcp", "field": "dport"}}, "right": 17105}},
                {"dnat": {"family": "ip", "addr": "10.234.0.2", "port": 3000}}]}}]}"#;
        let from_json = parse_nft_json(json).unwrap();
        assert_eq!(parse_nft_text(text), from_json);
        assert_eq!(parse_nft_json("table inet netavark {"), None);
        let found = foreign_konak_dnat(&from_json, &[DEFAULT_NET]);
        assert_eq!(found[0].jumps, vec![("NETAVARK-HOSTPORT-DNAT".to_string(), Some(105)), ("POSTROUTING".to_string(), Some(103))]);
        assert_eq!(
            foreign_fix(&found[0]),
            "nft delete rule inet netavark NETAVARK-HOSTPORT-DNAT handle 105; nft delete rule inet netavark POSTROUTING handle 103; nft delete chain inet netavark nv_872ecb86_10_234_0_0_nm24; nft delete chain inet netavark nv_872ecb86_10_234_0_0_nm24_dnat"
        );
    }

    // VM round 16 (N16-1): after `wsl --terminate` the kernel kept the forwards to Nextcloud's and
    // Immich's old addresses (10.234.0.9, 10.234.0.55) in front of the current ones.
    const N16_AFTER_TERMINATE: &str = include_str!("testdata/nft-after-terminate.txt");
    const NEXTCLOUD_NET: &str = "a3e980c3c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00";
    const OTHER_NET: &str = "ff1513d2c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00";

    #[test]
    fn reads_dnat_targets_from_text_and_json() {
        let t = parse_nft_text(N16_AFTER_TERMINATE);
        let r = t.rules.iter().find(|r| r.handle == Some(31)).unwrap();
        assert_eq!((r.dports.as_slice(), r.dnat.as_deref()), (&[17103][..], Some("10.234.0.9")));
        assert_eq!(t.rules.iter().find(|r| r.handle == Some(20)).unwrap().dnat, None, "a jump forwards nowhere itself");
        let json = r#"{"nftables": [{"rule": {"family": "inet", "table": "netavark", "chain": "nv_a3e980c3_10_234_0_0_nm24_dnat", "handle": 31, "expr": [
            {"match": {"op": "==", "left": {"payload": {"protocol": "tcp", "field": "dport"}}, "right": 17103}},
            {"dnat": {"family": "ip", "addr": "10.234.0.9", "port": 80}}]}}]}"#;
        assert_eq!(parse_nft_json(json).unwrap().rules[0].dnat.as_deref(), Some("10.234.0.9"));
    }

    #[test]
    fn stale_netavark_reports_a_forward_to_an_old_address() {
        let mut f = facts();
        let head = "table present
container nextcloud-app-1
port nextcloud-app-1 17103
";
        let nets = format!("## podman networks
{NEXTCLOUD_NET}
{OTHER_NET}
");
        let addrs = "## container addresses
10.234.0.5 
10.234.1.3 
";
        f.probes = vec![probe("nextcloud-app-1", 17103, false)];
        f.netavark = Some(format!("{head}{nets}## nft text
{N16_AFTER_TERMINATE}{addrs}"));
        let c = stale_netavark(&f);
        assert_eq!((c.status, c.code, c.args["ports"].as_str()), ("fail", "stale_netavark.old_address", "17102, 17103"), "{c:?}");
        assert!(c.evidence.contains("10.234.0.9") && c.evidence.contains("10.234.0.55") && !c.evidence.contains("10.234.0.5,") && !c.evidence.contains("10.89."), "{c:?}");
        let chain = "nft delete rule inet netavark nv_a3e980c3_10_234_0_0_nm24_dnat handle";
        assert!(c.fix.contains(&format!("{chain} 31; {chain} 32; {chain} 33.")), "{c:?}");
        assert!(!c.fix.contains("handle 4") && !c.fix.contains("handle 51") && !c.fix.contains("delete table"), "{c:?}");
        // Also a starting container's address (`ps -a`), so its new forward is never called stale.
        assert!(NETAVARK_SH.contains("ids=$(podman ps -aq 2>/dev/null)"), "{NETAVARK_SH}");
        // Without the running containers' addresses nothing is called stale.
        f.netavark = Some(format!("{head}{nets}## nft text
{N16_AFTER_TERMINATE}"));
        assert_eq!(stale_netavark(&f).code, "stale_netavark.closed");
        // Once konak-boot removed them: ok.
        let clean: String = N16_AFTER_TERMINATE.lines().filter(|l| !l.contains("10.234.0.9:") && !l.contains("10.234.0.55:")).map(|l| format!("{l}
")).collect();
        f.probes = vec![probe("nextcloud-app-1", 17103, true)];
        f.netavark = Some(format!("{head}{nets}## nft text
{clean}{addrs}"));
        assert_eq!(stale_netavark(&f).status, "ok");
    }

    #[test]
    fn stale_netavark_reports_a_foreign_network_as_fail() {
        let mut f = facts();
        let probes = "table present\ncontainer forgejo\nport forgejo 17105\n";
        f.probes = vec![probe("forgejo", 17105, false)];
        f.netavark = Some(format!("{probes}## podman networks\n{FORGEJO_NET}\n{DEFAULT_NET}\n## nft text\n{N1_BEFORE}"));
        let c = stale_netavark(&f);
        assert_eq!(c.status, "fail");
        assert!(c.evidence.contains("network 872ecb86") && c.evidence.contains("17105") && !c.evidence.contains("655c363a"), "{c:?}");
        assert!(c.fix.contains("nft delete chain inet netavark nv_872ecb86_10_234_0_0_nm24_dnat") && !c.fix.contains("655c363a") && !c.fix.contains("delete table"), "{c:?}");
        // Without Konak's network list, nothing is called foreign: back to the closed-port warning.
        f.netavark = Some(format!("{probes}## nft text\n{N1_BEFORE}"));
        assert_eq!(stale_netavark(&f).status, "warn");
        // After the cleanup: ok.
        f.probes = vec![probe("forgejo", 17105, true)];
        f.netavark = Some(format!("table present\ncontainer forgejo\nport forgejo 17105\n## podman networks\n{FORGEJO_NET}\n## nft text\n{N1_AFTER}"));
        assert_eq!(stale_netavark(&f).status, "ok");
    }

    #[test]
    fn a_port_answered_without_a_konak_forward_is_not_konaks() {
        // Konak's forgejo network forwards 17105; 17101 answers but has no forward at all (03 R3:
        // another distro or a Windows program answers there).
        let dump = "table inet netavark {\n\tchain NETAVARK-HOSTPORT-DNAT {\n\t\tip daddr 127.0.0.1 tcp dport 17105 jump nv_655c363a_10_234_1_0_nm24_dnat\n\t\ttcp dport 8000 jump nv_ff1513d2_10_89_2_0_nm24_dnat\n\t}\n}\n";
        assert_eq!(own_dnat_ports(&parse_nft_text(dump), &[FORGEJO_NET]), vec![17105]);
        let mut f = facts();
        let head = "table present\ncontainer forgejo\nport forgejo 17105\ncontainer jellyfin\nport jellyfin 17101\n";
        f.netavark = Some(format!("{head}## podman networks\n{FORGEJO_NET}\n## nft text\n{dump}"));
        f.probes = vec![probe("forgejo", 17105, true), probe("jellyfin", 17101, true)];
        let c = stale_netavark(&f);
        assert_eq!((c.status, c.code, c.args["ports"].as_str()), ("warn", "stale_netavark.closed", "jellyfin:17101"), "{c:?}");
        assert!(c.evidence.contains("another program answers"), "{c:?}");
        // With both forwarded into Konak's networks: ok.
        let both = dump.replace("tcp dport 8000 jump nv_ff1513d2_10_89_2_0_nm24_dnat", "tcp dport 17101 jump nv_655c363a_10_234_1_0_nm24_dnat");
        f.netavark = Some(format!("{head}## podman networks\n{FORGEJO_NET}\n## nft text\n{both}"));
        assert_eq!(stale_netavark(&f).status, "ok");
        // Only Konak's app ports are probed at all.
        assert_eq!(published_ports("port db 5432\nport forgejo 17105\nport web 8080\n"), vec![("forgejo".to_string(), 17105)]);
    }

    #[test]
    fn a_slow_app_gets_a_second_longer_probe() {
        use std::io::{Read, Write};
        let slow = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = slow.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            // The first probe gives up after 3 s; the second connection is answered at once.
            let (first, _) = slow.accept().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(3500));
            drop(first);
            let (mut c, _) = slow.accept().unwrap();
            let _ = c.read(&mut [0u8; 64]);
            c.write_all(b"HTTP/1.0 302 Found\r\n\r\n").unwrap();
        });
        assert_eq!(probe_ports(&[("nextcloud".into(), port)]), vec![probe("nextcloud", port, true)]);
        server.join().unwrap();
    }

    #[test]
    fn ready_needs_a_fresh_heartbeat_with_live_keepalive_and_caddy() {
        let f = facts();
        let hb = f.heartbeat.clone().unwrap();
        let caddy = r"C:\Konak\bin\caddy.exe";
        let live = |pid: u32| match pid {
            11 => Some(r"C:\Windows\System32\wsl.exe".to_string()),
            22 => Some(r"c:\konak\bin\CADDY.EXE".to_string()),
            _ => None,
        };
        assert!(supervisor_ready(Some(&hb), 1000, true, caddy, &live));
        assert!(!supervisor_ready(None, 1000, true, caddy, &live), "no heartbeat");
        assert!(!supervisor_ready(Some(&hb), 1000 + HEARTBEAT_STALE_S + 10, true, caddy, &live), "stale");
        assert!(!supervisor_ready(Some(&hb), 1000, false, caddy, &live), "distro not running yet");
        assert!(!supervisor_ready(Some(&hb), 1000, true, caddy, &|pid| if pid == 22 { live(pid) } else { None }), "keepalive gone");
        let mut no_caddy = hb.clone();
        no_caddy.pids.caddy = None;
        assert!(!supervisor_ready(Some(&no_caddy), 1000, true, caddy, &live), "Caddy not started");
        assert!(!supervisor_ready(Some(&hb), 1000, true, r"D:\other\caddy.exe", &live), "a pid reused by another program");
    }

    #[test]
    fn port80_ownership_by_pid_or_image() {
        let caddy = r"C:\Konak\bin\caddy.exe";
        let net = |address: &str, pid: u32, image: Option<&str>| NetFacts { port80: vec![Listener { address: address.into(), pid, image: image.map(String::from) }], ..Default::default() };
        let ip = Some("192.168.1.5");
        let (pid, image) = (KonakCaddy::Pid(Some(22)), KonakCaddy::Image(caddy));
        assert!(konak_owns_port80(&net("192.168.1.5", 22, None), ip, pid));
        assert!(konak_owns_port80(&net("0.0.0.0", 9, Some(r"c:\konak\bin\CADDY.exe")), ip, image));
        assert!(konak_owns_port80(&net("0.0.0.0", 9, Some(r"C:\Konak\bin\caddy.exe")), ip, KonakCaddy::Image(r"\\?\C:\Konak\bin\caddy.exe")), "Tauri's \\\\?\\ prefix");
        assert!(!konak_owns_port80(&net("0.0.0.0", 9, Some(caddy)), ip, pid), "same caddy.exe, another pid");
        assert!(!konak_owns_port80(&net("0.0.0.0", 9, Some(caddy)), ip, KonakCaddy::Pid(None)), "fresh heartbeat, no Caddy running");
        assert!(!konak_owns_port80(&net("192.168.1.5", 4, Some(r"C:\Windows\System32\httpd.exe")), ip, pid));
        assert!(!konak_owns_port80(&net("10.0.0.2", 22, None), ip, pid), "another address");
        assert!(!konak_owns_port80(&net("192.168.1.5", 22, None), None, pid), "no LAN IP");
        // Item 45.2: all addresses of IPv6 (dual-stack) too, as `konak_listener` and `port80_owner` count it.
        assert!(konak_owns_port80(&net("::", 22, None), ip, pid), "::");
    }

    #[test]
    fn konak_caddy_is_the_fresh_heartbeats_pid_else_the_image() {
        let mut f = facts();
        let caddy = f.caddy.clone();
        assert!(matches!(KonakCaddy::new(f.heartbeat.as_ref(), f.now, &caddy), KonakCaddy::Pid(Some(22))));
        f.heartbeat.as_mut().unwrap().last_tick_unix = 0;
        assert!(matches!(KonakCaddy::new(f.heartbeat.as_ref(), f.now, &caddy), KonakCaddy::Image(_)), "stale heartbeat");
        assert!(matches!(KonakCaddy::new(None, f.now, &caddy), KonakCaddy::Image(_)), "no heartbeat");
    }

    #[test]
    fn another_process_of_the_bundled_caddy_on_port_80_is_another_program() {
        // Konak's Caddy (pid 22) serves on the fallback; a second process of the same caddy.exe holds 80.
        let mut f = facts();
        let blocker = Listener { address: "0.0.0.0".into(), pid: 5150, image: Some(r"C:\Konak\bin\caddy.exe".into()) };
        let net = f.net.as_mut().unwrap();
        net.port80 = vec![blocker];
        net.fallback_http = vec![Listener { address: "192.168.1.5".into(), pid: 22, image: Some(r"C:\Konak\bin\caddy.exe".into()) }];
        f.heartbeat.as_mut().unwrap().web_ports = WebPorts::FALLBACKS[0];
        let konak = KonakCaddy::new(f.heartbeat.as_ref(), f.now, r"\\?\C:\Konak\bin\caddy.exe");
        assert_eq!(port80_owner(f.net.as_ref().unwrap(), "192.168.1.5", konak).as_deref(), Some("caddy.exe (pid 5150)"));
        let c = port80(&f);
        assert_eq!((c.status, c.code), ("warn", "port80_owner.fallback"), "{c:?}");
        assert!(c.evidence.contains("pid 5150"), "{c:?}");
        assert_eq!(c.args.get("owner").map(String::as_str), Some("caddy.exe (pid 5150)"));
    }

    #[test]
    fn port80_taken_while_konak_serves_on_the_fallback_is_a_warning() {
        let mut f = facts();
        let httpd = Listener { address: "0.0.0.0".into(), pid: 4242, image: Some(r"C:\xampp\apache\bin\httpd.exe".into()) };
        let net = f.net.as_mut().unwrap();
        net.port80 = vec![httpd.clone()];
        net.fallback_http = vec![Listener { address: "192.168.1.5".into(), pid: 22, image: None }];
        f.heartbeat.as_mut().unwrap().web_ports = WebPorts::FALLBACKS[1];
        let c = port80(&f);
        assert_eq!(c.status, "warn", "{c:?}");
        assert!(c.evidence.contains("httpd.exe") && c.evidence.contains("pid 4242") && c.evidence.contains(":28080") && c.evidence.contains("HTTPS port 28443"), "{c:?}");
        assert!(c.fix.contains("returns to port 80 by itself"), "{c:?}");
        assert_eq!(port80_owner(f.net.as_ref().unwrap(), "192.168.1.5", KonakCaddy::new(f.heartbeat.as_ref(), f.now, &f.caddy)).as_deref(), Some("httpd.exe (pid 4242)"));

        // Item 45.2 (T8): Konak's Caddy on the fallback port of another address (an old LAN IP) does
        // not serve this LAN IP: a failure.
        f.net.as_mut().unwrap().fallback_http = vec![Listener { address: "10.0.0.9".into(), pid: 22, image: Some(r"C:\Konak\bin\caddy.exe".into()) }];
        assert_eq!(port80(&f).status, "fail");
        // Caddy runs on neither port: still a failure.
        f.net.as_mut().unwrap().fallback_http.clear();
        assert_eq!(port80(&f).status, "fail");
        // A stale heartbeat does not count as serving on the fallback.
        let mut g = facts();
        g.net.as_mut().unwrap().port80 = vec![httpd];
        // The bundled caddy.exe, as Get-NetTCPConnection reports it: with a stale heartbeat it matches
        // by image, so only the staleness check keeps this from counting as serving on the fallback.
        g.net.as_mut().unwrap().fallback_http = vec![Listener { address: "192.168.1.5".into(), pid: 22, image: Some(r"C:\Konak\bin\caddy.exe".into()) }];
        g.heartbeat.as_mut().unwrap().web_ports = WebPorts::FALLBACKS[1];
        g.heartbeat.as_mut().unwrap().last_tick_unix = 0;
        assert_eq!(port80(&g).status, "fail");

        // Port 80 free again, switch-back pending: a warning that needs nothing.
        let mut h = facts();
        h.net.as_mut().unwrap().port80.clear();
        // The heartbeat's Caddy pid; with a fresh heartbeat the image alone no longer counts.
        h.net.as_mut().unwrap().fallback_http = vec![Listener { address: "0.0.0.0".into(), pid: 22, image: Some(r"c:\konak\bin\CADDY.EXE".into()) }];
        h.heartbeat.as_mut().unwrap().web_ports = WebPorts::FALLBACKS[1];
        h.port80_bindable = Some(true);
        let c = port80(&h);
        assert!(c.status == "warn" && c.evidence.contains("free again"), "{c:?}");
    }

    /// Item 42.16: an install made before 2026-11-27 keeps its port of the old 47100-47199 block
    /// (`catalog::OLD_PORT_RANGE`), so the published-port probe and the stale and foreign forward
    /// checks know that block too.
    /// Item 48.1: the network facts (also the supervisor's port 80 owner lookup) end within their
    /// limit when PowerShell stalls; the stand-in runs for a minute and is killed.
    #[test]
    fn network_facts_have_a_time_limit() {
        let paths = crate::settings::tests::temp_paths("net-facts-limit");
        let address = shell::fake::hang_address("net-facts");
        let stalls = move |_: String| {
            let mut c = std::process::Command::new("ping.exe");
            c.args(["-n", "61", &address]);
            c
        };
        let started = std::time::Instant::now();
        let p = paths.clone();
        let facts = std::thread::spawn(move || net_facts_within(&p, None, &stalls, std::time::Duration::from_secs(1)));
        while !facts.is_finished() && started.elapsed() < std::time::Duration::from_secs(15) {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let finished = facts.is_finished();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(finished, "still runs after {:?}", started.elapsed());
        let e = facts.join().unwrap().unwrap_err();
        assert!(e.contains("did not answer"), "{e}");
    }

    #[test]
    fn diagnose_knows_the_old_port_block() {
        assert_eq!(published_ports("port cloud 47103\nport web 8080\n"), vec![("cloud".to_string(), 47103)]);
        let rule = |chain: &str, jump: Option<&str>, dnat: Option<&str>| NftRule { chain: chain.into(), handle: Some(7), dports: vec![47103], jump: jump.map(String::from), dnat: dnat.map(String::from) };
        let t = NftTable {
            chains: vec!["nv_872ecb86_10_234_9_0_nm24_dnat".into()],
            rules: vec![
                rule("NETAVARK-HOSTPORT-DNAT", Some("nv_872ecb86_10_234_9_0_nm24_dnat"), None),
                rule("nv_872ecb86_10_234_9_0_nm24_dnat", None, Some("10.234.9.5")),
            ],
        };
        let stale = stale_forwards(&t, &[]);
        assert_eq!(stale.iter().map(|s| s.port).collect::<Vec<_>>(), [47103], "{stale:?}");
        let foreign = foreign_konak_dnat(&t, &[]);
        assert_eq!(foreign.iter().map(|n| n.ports.clone()).collect::<Vec<_>>(), [vec![47103]], "{foreign:?}");
    }

    #[test]
    fn published_ports_are_probed_from_windows() {
        // Evidence 21/26 (mirrored mode): two apps, both answering from Windows.
        let out = "table present\ncontainer jellyfin\nport jellyfin 17101\ncontainer vaultwarden\nport vaultwarden 17104\ncontainer db\n## podman networks\nport not-a-probe 1\n";
        assert_eq!(published_ports(out), vec![("jellyfin".to_string(), 17101), ("vaultwarden".to_string(), 17104)]);
        let mut f = facts();
        f.netavark = Some(out.into());
        f.probes = vec![probe("jellyfin", 17101, true), probe("vaultwarden", 17104, true)];
        let c = stale_netavark(&f);
        assert_eq!((c.status, c.code), ("ok", "stale_netavark.ok"), "{c:?}");
        assert_eq!((c.args["containers"].as_str(), c.args["open"].as_str()), ("3", "2"));
        f.probes[1].open = false;
        let c = stale_netavark(&f);
        assert_eq!((c.status, c.code, c.args["ports"].as_str()), ("warn", "stale_netavark.closed", "vaultwarden:17104"));
        assert!(c.evidence.contains("from Windows"), "{c:?}");
    }

    #[test]
    fn port_probe_needs_an_answer_not_just_a_connection() {
        use std::io::{Read, Write};
        use std::time::Duration;
        // Loopback only: nothing on the LAN, no firewall prompt.
        let answering = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let (a, s) = (answering.local_addr().unwrap().port(), silent.local_addr().unwrap().port());
        let server = std::thread::spawn(move || {
            let (mut c, _) = answering.accept().unwrap();
            let mut req = [0u8; 64];
            let n = c.read(&mut req).unwrap();
            c.write_all(b"HTTP/1.0 200 OK\r\n\r\n").unwrap();
            String::from_utf8_lossy(&req[..n]).to_string()
        });
        assert!(port_answers(a, Duration::from_secs(3)));
        assert!(server.join().unwrap().starts_with("HEAD / HTTP/1.0\r\n"));
        // Accepted by the backlog but never answered (a relay that cannot reach the container).
        assert!(!port_answers(s, Duration::from_millis(300)));
        assert!(!port_answers(closed, Duration::from_millis(300)));
        let probes = probe_ports(&[("gone".into(), closed)]);
        assert_eq!(probes, vec![probe("gone", closed, false)]);
        drop(silent);
    }

    #[test]
    fn wsl_networking_mode_and_reserved_range() {
        assert_eq!(parse_wsl_net("mode mirrored\nmarker loopback0\nrange 44620\t48715\n"), (Some("mirrored".into()), Some((44620, 48715))));
        assert_eq!(parse_wsl_net("marker loopback0\nrange 44620\t48715\n").0.as_deref(), Some("mirrored"), "no wslinfo: the loopback0 marker");
        assert_eq!(parse_wsl_net("mode NAT\r\nrange 32768\t60999\r\n"), (Some("nat".into()), Some((32768, 60999))));
        assert_eq!(parse_wsl_net("range \n"), (None, None));

        let mut f = facts();
        let c = wsl_networking(&f);
        assert_eq!((c.status, c.code, c.args["mode"].as_str()), ("ok", "wsl_networking.nat", "nat"));
        // Evidence 01/10: mirrored mode, range 44620-48715; the fallback pairs lie outside it.
        f.wsl_net = Some("mode mirrored\nmarker loopback0\nrange 44620\t48715\n".into());
        let c = wsl_networking(&f);
        assert_eq!((c.status, c.code, c.args["mode"].as_str()), ("ok", "wsl_networking.mirrored", "mirrored"));
        assert!(c.evidence.contains("44620-48715"), "{c:?}");
        // Every fallback pair inside the range (not on the fallback now): the first is named.
        f.wsl_net = Some("mode mirrored\nrange 15000\t29000\n".into());
        let c = wsl_networking(&f);
        assert_eq!((c.status, c.code), ("warn", "wsl_networking.fallback_reserved"));
        assert_eq!((c.args["ports"].as_str(), c.args["range"].as_str()), ("18080/18443", "15000-29000"));
        // On the fallback, the active pair is the one checked.
        f.wsl_net = Some("mode mirrored\nrange 18000\t19000\n".into());
        f.heartbeat.as_mut().unwrap().web_ports = WebPorts::FALLBACKS[1];
        assert_eq!(wsl_networking(&f).code, "wsl_networking.mirrored");
        f.wsl_net = Some("mode mirrored\nrange 28000\t28500\n".into());
        assert_eq!(wsl_networking(&f).args["ports"], "28080/28443");
        // An old pair from before the candidate list, still in a heartbeat.
        f.heartbeat.as_mut().unwrap().web_ports = WebPorts { http: 47080, https: 47443 };
        f.wsl_net = Some("mode mirrored\nrange 44620\t48715\n".into());
        assert_eq!(wsl_networking(&f).code, "wsl_networking.fallback_reserved");
        // Mode unreadable, or a mode Konak does not support.
        f.heartbeat.as_mut().unwrap().web_ports = WebPorts::STANDARD;

        f.wsl_net = Some("mode virtioproxy\n".into());
        let c = wsl_networking(&f);
        assert!(c.code == "wsl_networking.unknown" && c.evidence.contains("virtioproxy") && c.args.is_empty(), "{c:?}");
    }

    /// In NAT mode no Linux socket can hold the Windows LAN address, so a port 80 that cannot be bound
    /// with no listener shown is not blamed on another WSL distro.
    #[test]
    fn port80_held_unseen_in_nat_mode_does_not_blame_wsl() {
        let mut f = facts();
        f.net.as_mut().unwrap().port80.clear();
        f.port80_bindable = Some(false);
        let c = port80(&f);
        assert_eq!((c.status, c.code), ("fail", "port80_owner.held_unseen"), "{c:?}");
        assert!(!c.evidence.contains("WSL distro"), "{c:?}");
    }

    /// With Konak's distro down the networking mode is unknown: a port 80 held by no Windows program
    /// keeps the WSL wording (in mirrored mode netstat cannot show a Linux listener).
    #[test]
    fn port80_held_unseen_with_the_mode_unknown_names_wsl() {
        let mut f = facts();
        f.net.as_mut().unwrap().port80.clear();
        f.port80_bindable = Some(false);
        f.wsl_net = None;
        assert_eq!(port80(&f).code, "port80_owner.wsl_service");
    }

    /// An older WSL with no `wslinfo --networking-mode` and no `loopback0` is in NAT mode: no warning.
    #[test]
    fn wsl_networking_without_wslinfo_or_loopback0_is_nat() {
        let mut f = facts();
        f.wsl_net = Some("range 32768\t60999\n".into());
        let c = wsl_networking(&f);
        assert_eq!((c.status, c.code), ("ok", "wsl_networking.nat"), "{c:?}");
        assert!(c.evidence.contains("inferred"), "{c:?}");
    }

    /// Only mirrored mode reserves the distro's ephemeral range on Windows; and while on 80/443 the
    /// check warns only when no fallback pair is left outside it.
    #[test]
    fn wsl_networking_warns_only_for_a_reservation_that_blocks_every_fallback() {
        let mut f = facts();
        f.wsl_net = Some("mode nat\nrange 1024\t65535\n".into());
        assert_eq!(wsl_networking(&f).code, "wsl_networking.nat", "NAT reserves nothing on Windows");
        f.wsl_net = Some("mode mirrored\nrange 18000\t19000\n".into());
        let c = wsl_networking(&f);
        assert_eq!((c.status, c.code), ("ok", "wsl_networking.mirrored"), "28080/28443 is still free: {c:?}");
        f.wsl_net = Some("mode mirrored\nrange 15000\t29000\n".into());
        let c = wsl_networking(&f);
        assert_eq!((c.status, c.code), ("warn", "wsl_networking.fallback_reserved"), "{c:?}");
    }

    #[test]
    fn port80_held_by_a_wsl_service_has_no_windows_listener() {
        // Evidence 12: a Linux listener under mirrored mode makes the Windows bind fail but shows no
        // Get-NetTCPConnection row.
        let mut f = facts();
        f.wsl_net = Some("mode mirrored\nmarker loopback0\nrange 44620\t48715\n".into());
        f.net.as_mut().unwrap().port80.clear();
        f.port80_bindable = Some(false);
        let c = port80(&f);
        assert_eq!((c.status, c.code), ("fail", "port80_owner.wsl_service"), "{c:?}");
        assert!(c.evidence.contains("WSL distro") && !c.fix.is_empty(), "{c:?}");
        // Bindable and nobody listens: Konak's Caddy is simply not running.
        f.port80_bindable = Some(true);
        assert_eq!(port80(&f).code, "port80_owner.nothing");
        // Kept off the LAN while the firewall rules are missing: the advice is Repair, not a restart.
        f.heartbeat.as_mut().unwrap().lan_blocked = true;
        let blocked = port80(&f);
        f.heartbeat.as_mut().unwrap().lan_blocked = false;
        assert_eq!((blocked.status, blocked.code), ("warn", "port80_owner.lan_blocked"), "{blocked:?}");
        // Konak serves on the fallback meanwhile: a warning.
        let mut g = facts();
        g.wsl_net = f.wsl_net.clone();
        g.net.as_mut().unwrap().port80.clear();
        g.net.as_mut().unwrap().fallback_http = vec![Listener { address: "192.168.1.5".into(), pid: 22, image: None }];
        g.heartbeat.as_mut().unwrap().web_ports = WebPorts::FALLBACKS[0];
        g.port80_bindable = Some(false);
        let c = port80(&g);
        assert_eq!((c.status, c.code), ("warn", "port80_owner.wsl_service"), "{c:?}");
        assert!(c.evidence.contains(":18080"), "{c:?}");
        g.port80_bindable = Some(true);
        assert_eq!(port80(&g).code, "port80_owner.returning");
        // A Windows program on port 80 is still named as before.
        g.net.as_mut().unwrap().port80 = vec![Listener { address: "0.0.0.0".into(), pid: 4242, image: Some(r"C:\xampp\apache\bin\httpd.exe".into()) }];
        g.port80_bindable = Some(false);
        assert_eq!(port80(&g).code, "port80_owner.fallback");
    }

    /// A bundled caddy.exe that is not Konak's (or a Konak Caddy that is down) holds port 80: the
    /// wait for a fresh heartbeat ends once two new ticks name the same Caddy pid, not after 20 s.
    #[test]
    fn the_wait_for_a_fresh_heartbeat_ends_after_two_ticks_with_the_same_caddy() {
        let mut f = facts();
        f.net.as_mut().unwrap().port80 = vec![Listener { address: "192.168.1.5".into(), pid: 77, image: Some(r"C:\Konak\bin\caddy.exe".into()) }];
        let reads = std::cell::Cell::new(0u64);
        let base = f.heartbeat.clone().unwrap();
        let f = settle_caddy(f, || {
            reads.set(reads.get() + 1);
            // A tick every two reads, Caddy's pid unchanged.
            let mut h = base.clone();
            h.last_tick_unix += reads.get() / 2;
            (Some(h), 1000 + reads.get())
        });
        assert_eq!(reads.get(), 4, "two new ticks seen");
        assert!(caddy_moved(&f), "still reported as another program");
        // A restart: the next tick names the listening pid, and the wait ends there.
        let mut g = facts();
        g.net.as_mut().unwrap().port80 = vec![Listener { address: "192.168.1.5".into(), pid: 77, image: Some(r"C:\Konak\bin\caddy.exe".into()) }];
        let mut moved = base.clone();
        moved.pids.caddy = Some(77);
        let g = settle_caddy(g, || (Some(moved.clone()), 1001));
        assert!(!caddy_moved(&g));
    }

    /// Caddy restarted between the heartbeat read and the port listing (R8): the bundled caddy.exe
    /// listens under a pid the heartbeat does not name yet, so the heartbeat is read again.
    #[test]
    fn a_bundled_caddy_under_a_new_pid_asks_for_a_fresh_heartbeat() {
        let mut f = facts();
        assert!(!caddy_moved(&f), "the heartbeat's pid listens");
        f.net.as_mut().unwrap().port80 = vec![Listener { address: "192.168.1.5".into(), pid: 77, image: Some(r"C:\Konak\bin\caddy.exe".into()) }];
        assert!(caddy_moved(&f));
        f.net.as_mut().unwrap().port80 = vec![Listener { address: "192.168.1.5".into(), pid: 77, image: Some(r"C:\xampp\apache\bin\httpd.exe".into()) }];
        assert!(!caddy_moved(&f), "another program is not Konak's Caddy");
    }

    #[test]
    fn port80_owner_names_the_program() {
        let caddy = KonakCaddy::Image(r"C:\Konak\bin\caddy.exe");
        let net = |l: Vec<Listener>| NetFacts { port80: l, ..Default::default() };
        let l = |address: &str, pid: u32, image: Option<&str>| Listener { address: address.into(), pid, image: image.map(String::from) };
        assert_eq!(port80_owner(&net(vec![l("0.0.0.0", 4, None)]), "10.0.0.2", caddy).as_deref(), Some("System (pid 4)"));
        assert_eq!(port80_owner(&net(vec![l("10.0.0.2", 77, None)]), "10.0.0.2", caddy), None, "image unknown");
        assert_eq!(port80_owner(&net(vec![l("10.0.0.9", 77, Some(r"C:\x\iis.exe"))]), "10.0.0.2", caddy), None, "another address");
        assert_eq!(port80_owner(&net(vec![l("10.0.0.2", 22, Some(r"C:\Konak\bin\caddy.exe"))]), "10.0.0.2", caddy), None, "Konak's own Caddy");
        assert_eq!(port80_owner(&net(vec![]), "10.0.0.2", caddy), None);
    }

    #[test]
    fn heartbeat_from_before_the_fallback_reads_as_80_and_443() {
        let hb: Heartbeat = serde_json::from_str(r#"{"last_tick_unix":5,"lan_ip":"10.0.0.2","names":["konak"],"pids":{"keepalive":1,"caddy":2,"mdns":3},"https_available":true,"caddy_failures":0}"#).unwrap();
        assert_eq!(hb.web_ports, WebPorts::STANDARD);
        assert!(hb.port80_owner.is_none());
    }

    /// The IP sites Caddy dropped (`ip_sites_dropped`) read as none from an older heartbeat.
    #[test]
    fn heartbeat_carries_the_dropped_ip_sites() {
        let old: Heartbeat = serde_json::from_str(r#"{"last_tick_unix":5,"lan_ip":"10.0.0.2"}"#).unwrap();
        assert!(old.ip_sites_dropped.is_empty());
        let new: Heartbeat = serde_json::from_str(r#"{"last_tick_unix":5,"lan_ip":"10.0.0.2","ip_sites_dropped":["movies"]}"#).unwrap();
        assert_eq!(new.ip_sites_dropped, ["movies"]);
    }

    #[test]
    fn stopped_distro_and_stale_heartbeat() {
        let mut f = facts();
        f.distro.running = false;
        f.forward = None;
        f.netavark = None;
        f.wsl_net = None;
        f.store = None;
        f.probes.clear();
        f.heartbeat.as_mut().unwrap().last_tick_unix = 900;
        assert_eq!(statuses(&f), ["warn", "warn", "fail", "ok", "ok", "warn", "warn", "ok"]);
        assert_eq!(wsl_networking(&f).code, "distro_down");
        assert!(forward_policy(&f).evidence.starts_with("distro not running"));
        assert!(keepalive(&f).evidence.contains("100 s old"));

        let mut f = facts();
        f.heartbeat = None;
        f.lan_ip = Some("10.0.0.9".into());
        f.net.as_mut().unwrap().port80.clear();
        f.port80_bindable = Some(true);
        assert_eq!(statuses(&f), ["ok", "ok", "warn", "warn", "ok", "ok", "ok", "ok"]);

        // Caddy keeps exiting: the port check says so.
        let mut f = facts();
        f.net.as_mut().unwrap().port80.clear();
        f.heartbeat.as_mut().unwrap().caddy_failures = 4;
        f.port80_bindable = Some(true);
        assert!(port80(&f).evidence.contains("exited 4 times in a row"));

        // A fresh heartbeat on another IP: the supervisor has not followed yet.
        let mut f = facts();
        f.lan_ip = Some("10.0.0.9".into());
        assert_eq!(lan_adapter(&f).status, "warn");
    }

    /// A typographic apostrophe in the install path (a user `O’Brien`) keeps both programs in the
    /// read-only firewall check, so their rules are not reported missing.
    #[test]
    fn net_facts_keeps_a_program_path_with_a_typographic_apostrophe() {
        let home = std::env::temp_dir().join(format!("konak-net-O\u{2019}Brien-{}", std::process::id()));
        let paths = Paths { home: home.clone(), distro: String::new(), bin: home.join("bin"), media: home.clone(), photos: home.clone(), data: home.clone() };
        let facts = net_facts(&paths, None).unwrap();
        let programs: Vec<&str> = facts.firewall.iter().map(|f| f.program.as_str()).collect();
        assert_eq!(programs.len(), 2, "{programs:?}");
        assert!(programs[1].ends_with(r"\bin\mdns-responder.exe"), "{programs:?}");
    }
}
