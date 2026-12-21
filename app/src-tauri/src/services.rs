//! Keeps Konak's runtime pieces alive while the app runs (in the tray):
//! - a keepalive session so WSL never idles the distro out;
//! - Caddy on the LAN IP: `konak.local` (home page and root certificate) plus one name per app, and by
//!   the IP itself: the home page on the web port, and each claimed HTTP app with `lan_access` on its
//!   IP port (the app port + 100);
//! - the mDNS responder announcing all those names.
//!
//! Spike step 3 showed that checking only at logon is not enough (an external `wsl --terminate`
//! left everything down), so this loop checks every few seconds. Each tick re-reads the installed
//! apps from `state.json`, so a change made anywhere (UI, MCP, another process) is picked up; Caddy
//! and mDNS restart only when the app list, the LAN IP or the web ports change.
//!
//! Web ports: Caddy serves on 80/443 whenever port 80 on the LAN IP is free. While another program
//! holds it (IIS, XAMPP, Apache, http.sys, ...), Caddy serves on the first free pair of
//! `WebPorts::FALLBACKS` instead, and
//! it returns to 80/443 by itself once port 80 is free again (`PortChoice`). App settings that embed
//! the app's own address are then re-rendered for the new ports (`apps::rerender_for_ports`).
//!
//! LAN IP: the apps whose settings carry their address by the LAN IP (`${KONAK_LAN_URL}`) are
//! re-rendered when it changes (`apps::rerender_for_lan_ip`), after any re-render for new ports.

use crate::installer::{InstalledApp, State};
use crate::paths::Paths;
use crate::records::Serve;
use crate::shell;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::net::{SocketAddr, UdpSocket};
use std::path::Path;
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_secs(10);
pub const HOME_NAME: &str = "konak";

/// The HTTP and HTTPS ports Caddy serves the `.local` names on.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub struct WebPorts {
    pub http: u16,
    pub https: u16,
}

impl Default for WebPorts {
    fn default() -> Self {
        WebPorts::STANDARD
    }
}

impl WebPorts {
    pub const STANDARD: WebPorts = WebPorts { http: 80, https: 443 };
    /// Pairs tried in order while another program holds port 80 on the LAN IP; the first pair whose
    /// two ports both bind on the LAN IP wins (`first_free_fallback`). The old 47080/47443 pair lies
    /// inside the TCP/UDP range 44620-48715 that WSL's mirrored networking reserves on Windows (the
    /// distro's `ip_local_port_range`), so it never binds there. These pairs are:
    /// - below 32768, where Linux's default ephemeral range starts, so outside it in NAT mode and
    ///   outside mirrored WSL's 44620-48715;
    /// - below the Windows dynamic range (49152+), where Hyper-V and WinNAT reserve blocks;
    /// - outside every range in `netsh int ipv4 show excludedportrange protocol=tcp` on the dev PC
    ///   (2026-11-26: 5357, 13508 and blocks from 50000 up);
    /// - not a common dev-server default (3000, 4200, 5000, 5173, 8000, 8080, 8443, 8888, 9000).
    pub const FALLBACKS: [WebPorts; 3] = [WebPorts { http: 18080, https: 18443 }, WebPorts { http: 28080, https: 28443 }, WebPorts { http: 15080, https: 15443 }];

    pub fn is_fallback(self) -> bool {
        self != WebPorts::STANDARD
    }

    /// `:<port>` for the scheme, or nothing when it is the scheme's default port.
    pub fn suffix(self, https: bool) -> String {
        match (https, self.http, self.https) {
            (false, 80, _) | (true, _, 443) => String::new(),
            (false, p, _) | (true, _, p) => format!(":{p}"),
        }
    }

    /// `http://<name>.local`, with the port when it is not the scheme's default.
    pub fn url(self, https: bool, name: &str) -> String {
        format!("{}://{name}.local{}", if https { "https" } else { "http" }, self.suffix(https))
    }
}

/// The web ports Caddy serves on now, from the supervisor heartbeat, so every process (UI, MCP)
/// reads the same. 80/443 before the first heartbeat. For display only; app settings are rendered
/// with `render_ports`.
pub fn active_ports(paths: &Paths) -> WebPorts {
    render_ports(paths).unwrap_or_default()
}

/// The web ports to render app settings for: as `active_ports`, but a heartbeat that exists and
/// cannot be read is an error, so a torn or failed read never becomes 80/443 in an app's `.env`.
pub fn render_ports(paths: &Paths) -> Result<WebPorts, String> {
    Ok(crate::diag::read_heartbeat(paths)?.map(|h| h.web_ports).unwrap_or_default())
}

/// The LAN IP to render app settings for (`${KONAK_LAN_URL}`): the supervisor's (`lan_ip`), from its
/// heartbeat, so every process reads the same; `None` before the first heartbeat or without a LAN IP.
/// A heartbeat that exists and cannot be read is an error, as in `render_ports`.
pub fn render_lan_ip(paths: &Paths) -> Result<Option<String>, String> {
    Ok(crate::diag::read_heartbeat(paths)?.and_then(|h| h.lan_ip))
}

/// Writes `text` to a temporary file next to `path` and renames it over `path`, so a reader sees the
/// old or the new content, never a truncated file. A reader can hold the target open for a moment;
/// the rename is retried briefly.
fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let result = std::fs::write(&tmp, text).and_then(|()| {
        let mut tries = 0;
        loop {
            match std::fs::rename(&tmp, path) {
                Err(_) if tries < 5 => {
                    tries += 1;
                    std::thread::sleep(Duration::from_millis(50));
                }
                r => return r,
            }
        }
    });
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// The fallback pair to serve on: `before` while it is a fallback pair whose two ports are `free`
/// (a Caddy restart keeps every app's address), otherwise the first free pair; `None` when no
/// pair is free.
pub fn first_free_fallback(before: Option<WebPorts>, free: impl Fn(u16) -> bool) -> Option<WebPorts> {
    let both = |p: &WebPorts| free(p.http) && free(p.https);
    before.filter(|b| b.is_fallback() && both(b)).or_else(|| WebPorts::FALLBACKS.into_iter().find(both))
}

/// The port choice, kept apart from sockets and clocks so it can be tested. Only port 80 decides
/// between 80/443 and a fallback pair; 443 follows it.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct PortChoice {
    /// `None` until the first test.
    pub ports: Option<WebPorts>,
    free_in_a_row: u32,
}

impl PortChoice {
    /// Caddy is about to start and none of Konak's runs: the bind tests alone chose `ports`.
    pub fn fresh(ports: WebPorts) -> Self {
        PortChoice { ports: Some(ports), free_in_a_row: 0 }
    }

    /// A periodic re-test while on the fallback: back to 80/443 only once port 80 was free on two
    /// tests in a row, so a program that restarts does not make Konak flap. On 80/443 nothing changes
    /// (Konak's own Caddy holds port 80 there).
    pub fn retest(self, port80_free: bool) -> Self {
        if !self.ports.is_some_and(WebPorts::is_fallback) {
            return self;
        }
        match (port80_free, self.free_in_a_row + 1) {
            (false, _) => PortChoice { free_in_a_row: 0, ..self },
            (true, n) if n >= 2 => PortChoice::fresh(WebPorts::STANDARD),
            (true, n) => PortChoice { free_in_a_row: n, ..self },
        }
    }
}

/// Port 80 is re-tested at most this often while on the fallback.
const PORT_RETEST: Duration = Duration::from_secs(60);

/// Whether `<ip>:<port>` can be bound now. Bind only, never listen: a listening konak.exe on the LAN
/// IP would make Windows Firewall ask the user. The bind fails the same way Caddy's would when
/// another program holds the address.
pub fn can_bind(ip: &str, port: u16) -> bool {
    use socket2::{Domain, Socket, Type};
    let Ok(addr) = format!("{ip}:{port}").parse::<SocketAddr>() else { return false };
    Socket::new(Domain::for_address(addr), Type::STREAM, None).and_then(|s| s.bind(&addr.into())).is_ok()
}

/// The web ports as the panel's `Status` carries them. `port80_owner` is set only while on the
/// fallback: the program holding port 80 (`httpd.exe (pid 1234)`), or `None` when it is unknown.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct WebStatus {
    pub http: u16,
    pub https: u16,
    pub port80_owner: Option<String>,
}

impl Default for WebStatus {
    fn default() -> Self {
        let p = WebPorts::STANDARD;
        WebStatus { http: p.http, https: p.https, port80_owner: None }
    }
}

impl WebStatus {
    pub fn ports(&self) -> WebPorts {
        WebPorts { http: self.http, https: self.https }
    }
}

/// One proxied app name.
#[derive(Clone, PartialEq, Debug)]
pub struct Route {
    pub id: String,
    pub name: String,
    pub port: u16,
    pub https: bool,
    /// Also served by the LAN IP on its IP port (`apps::lan_url`): the definition has `lan_access`
    /// and the app is not HTTPS (Konak's CA covers `.local` names only).
    pub lan: bool,
}

impl Route {
    pub fn url(&self, ports: WebPorts) -> String {
        ports.url(self.https, &self.name)
    }
}

/// Routes for the claimed installed apps that `serve` knows (their record, else the catalog). An unclaimed app is
/// reachable only from this PC (`http://127.0.0.1:<port>`) until its admin account exists.
pub fn routes(state: &State, serve: &dyn Fn(&str) -> Option<Serve>) -> Vec<Route> {
    routes_checked(state, serve).0
}

/// Routes, plus the ids of apps left out because their name is already taken (by an earlier app or
/// the home page) or is not a valid label. Caddy rejects a config with two sites of the same name, so
/// one bad entry in `state.json` must never reach it and take down every route; and a name goes into
/// the Caddyfile and the mDNS names as it is, so one only a hand edit could make never reaches them.
pub fn routes_checked(state: &State, serve: &dyn Fn(&str) -> Option<Serve>) -> (Vec<Route>, Vec<String>) {
    let mut seen = vec![HOME_NAME.to_string()];
    let (mut routes, mut skipped) = (vec![], vec![]);
    // A stopped app has no containers to answer: its site and name come back when it starts.
    for a in state.apps.iter().filter(|a| a.claimed && !a.stopped) {
        let Some(m) = serve(&a.id) else { continue };
        if seen.contains(&a.name) || !crate::catalog::valid_label(&a.name) {
            skipped.push(a.id.clone());
            continue;
        }
        seen.push(a.name.clone());
        routes.push(Route { id: a.id.clone(), name: a.name.clone(), port: m.port, https: m.https, lan: served_by_ip(a, &m) });
    }
    (routes, skipped)
}

/// Whether app `a` gets a site by the LAN IP (`Route.lan`): claimed and not stopped, like its name
/// site, and an HTTP app with `lan_access` (Konak's CA covers `.local` names only). A port of the
/// old block (`catalog::OLD_PORT_RANGE`) gets none: its IP port would lie in the range mirrored WSL
/// reserves, and one site Caddy cannot bind drops every app's IP site.
pub fn served_by_ip(a: &InstalledApp, m: &Serve) -> bool {
    a.claimed && !a.stopped && m.lan_access && !m.https && crate::catalog::PORT_RANGE.contains(&m.port)
}

/// Files the generated Caddyfile points at.
pub struct CaddyFiles<'a> {
    pub storage: &'a Path,
    pub site: &'a Path,
    /// Root certificate and key; `None` when the CA is unavailable, which drops the HTTPS sites
    /// (never replaced by an unconstrained CA).
    pub ca: Option<(&'a Path, &'a Path)>,
}

fn q(p: &Path) -> String {
    format!("\"{}\"", p.to_string_lossy().replace('\\', "/"))
}

pub fn caddyfile(ip: &str, routes: &[Route], f: &CaddyFiles, ports: WebPorts) -> String {
    let (http, https) = (ports.http, ports.https);
    // skip_install_trust: Caddy must never touch the Windows trust store itself (it would pop a
    // dialog); trusting the root is an explicit user action (ca::trust_on_this_pc). persist_config off:
    // no autosave.json in %APPDATA%\Caddy, the Caddyfile is the only config.
    let mut s = format!("{{\n\tadmin off\n\tpersist_config off\n\tauto_https disable_redirects\n\tskip_install_trust\n\tstorage file_system {}\n", q(f.storage));
    if let Some((cert, key)) = f.ca {
        s += &format!("\tpki {{\n\t\tca local {{\n\t\t\troot {{\n\t\t\t\tcert {}\n\t\t\t\tkey {}\n\t\t\t}}\n\t\t}}\n\t}}\n", q(cert), q(key));
    }
    s += "}\n";
    // The home page answers by its name and by the bare LAN IP (on the web port, the fallback one
    // included), for a device that cannot resolve `.local` names. `no-cache`: the page is rewritten
    // when the apps change, so a browser asks again each time instead of showing an old list.
    for home in [format!("http://{HOME_NAME}.local:{http}"), format!("http://{ip}:{http}")] {
        s += &format!("{home} {{\n\tbind {ip}\n\troot * {}\n\theader Cache-Control no-cache\n\tfile_server\n}}\n", q(f.site));
    }
    // Caddy already replaces X-Forwarded-For with the client address; X-Real-IP it would pass through
    // as the client sent it, and some apps (Nextcloud's Apache, Vaultwarden's default) trust it.
    let proxy = |port: u16| format!("reverse_proxy 127.0.0.1:{port} {{\n\t\theader_up X-Real-IP {{remote_host}}\n\t}}");
    for r in routes {
        let host = format!("{}.local", r.name);
        if !r.https {
            s += &format!("http://{host}:{http} {{\n\tbind {ip}\n\t{}\n}}\n", proxy(r.port));
        } else if f.ca.is_some() {
            s += &format!("https://{host}:{https} {{\n\tbind {ip}\n\ttls internal\n\t{}\n}}\n", proxy(r.port));
            s += &format!("http://{host}:{http} {{\n\tbind {ip}\n\tredir https://{host}{}{{uri}} permanent\n}}\n", ports.suffix(true));
        }
        // The app's IP port (`catalog::lan_port`) on the LAN IP; the app itself stays on 127.0.0.1.
        // The proxy keeps the request's Host, which the app allows through `${KONAK_LAN_URL}`.
        if r.lan && !r.https {
            s += &format!("{} {{\n\tbind {ip}\n\t{}\n}}\n", crate::apps::lan_url(ip, r.port), proxy(r.port));
        }
    }
    // Any other name or address gets a 404 instead of Caddy's empty 200. Caddy matches the
    // named sites first. On 443 only when HTTPS sites exist, so the catch-all never brings up a
    // listener of its own; it issues no certificate, so an unknown SNI still fails the handshake
    // and only a request whose Host differs from its SNI reaches it.
    s += &format!("http://:{http} {{\n\tbind {ip}\n\trespond 404\n}}\n");
    if f.ca.is_some() && routes.iter().any(|r| r.https) {
        s += &format!("https://:{https} {{\n\tbind {ip}\n\ttls internal\n\trespond 404\n}}\n");
    }
    s
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// The static `konak.local` page (also served by the bare LAN IP): installed apps with links, each
/// with its IP address when it is served by one (`Route::lan`, with the LAN `ip`), and the root
/// certificate download. It is served over plain HTTP, so it never shows the fingerprint (a LAN
/// attacker could change both the file and the number); it points the user at the Konak window on
/// the PC instead.
pub fn home_page(routes: &[Route], ports: WebPorts, ip: Option<&str>, text: &dyn Fn(&str) -> String) -> String {
    let items: String = if routes.is_empty() {
        format!("<li>{}</li>", esc(&text("home.no_apps")))
    } else {
        routes
            .iter()
            .map(|r| {
                let label = text(&format!("apps.{}.name", r.id));
                let by_ip = match ip.filter(|_| r.lan && !r.https) {
                    Some(ip) => format!("<br><small>{} <a href=\"{1}\">{1}</a></small>", esc(&text("home.by_ip")), esc(&crate::apps::lan_url(ip, r.port))),
                    None => String::new(),
                };
                format!("<li><a href=\"{0}\">{1}</a> <span>{0}</span>{2}</li>", esc(&r.url(ports)), esc(&label), by_ip)
            })
            .collect()
    };
    format!(
        "<!doctype html>\n<html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
<title>Konak</title><style>body{{font-family:system-ui,sans-serif;max-width:40rem;margin:2rem auto;padding:0 1rem;line-height:1.5}}\
li{{margin:.4rem 0}}span{{color:#666;font-family:monospace;margin-left:.5rem}}</style></head><body>\
<h1>Konak</h1><h2>{}</h2><ul>{}</ul><h2>{}</h2><p>{}</p><p><a href=\"/konak-root.crt\" download>{}</a></p><p>{}</p></body></html>\n",
        esc(&text("home.apps")),
        items,
        esc(&text("home.cert_title")),
        esc(&text("home.cert_body")),
        esc(&text("home.cert_link")),
        esc(&text("home.cert_check")),
    )
}

#[derive(Serialize, Default)]
struct Pids {
    keepalive: Option<u32>,
    caddy: Option<u32>,
    mdns: Option<u32>,
}

/// Heartbeat written every tick to `supervisor.json`, for the MCP diagnose tool.
#[derive(Serialize)]
struct Heartbeat<'a> {
    last_tick_unix: u64,
    lan_ip: Option<&'a str>,
    names: Vec<String>,
    pids: Pids,
    /// Whether the running config serves the HTTPS sites (the CA was ready when it was written).
    https_available: bool,
    /// Caddy exits in a row without surviving a tick (port 80 taken, bad config); 0 when it runs.
    caddy_failures: u32,
    /// The ports Caddy serves on: 80/443, or the fallback while another program holds port 80.
    web_ports: WebPorts,
    /// The program holding port 80, while on the fallback and when it is known.
    port80_owner: Option<String>,
    /// Caddy and mDNS are kept off the LAN: Konak's firewall rules are missing (`set_lan_blocked`).
    lan_blocked: bool,
    /// The apps whose IP site Caddy runs without (`Procs::ip_sites_dropped`).
    ip_sites_dropped: Vec<String>,
}

#[derive(Default)]
struct Procs {
    keepalive: Option<Child>,
    /// The keepalive's last start failed (its failure is logged once per streak).
    keepalive_failing: bool,
    keepalive_restarts: Restarts,
    mdns_restarts: Restarts,
    caddy: Option<Child>,
    mdns: Option<Child>,
    /// LAN IP, routes, HTTPS availability and web ports the running Caddy/mDNS were started with.
    config: Option<(String, Vec<Route>, bool, WebPorts)>,
    /// Whether the CA was ready at the last check, and when to retry setting it up when it was not.
    ca_ready: bool,
    ca_retry_at: Option<Instant>,
    caddy_failures: u32,
    caddy_retry_at: Option<Instant>,
    /// When the Caddy of now was started; `None` when none was.
    caddy_started: Option<Instant>,
    /// The running config leaves out the IP sites: Caddy exited at once with them.
    ip_sites_off: bool,
    choice: PortChoice,
    last_port_test: Option<Instant>,
}

impl Procs {
    /// The apps whose IP site the running config leaves out (`ip_sites_off`), for the heartbeat.
    fn ip_sites_dropped(&self) -> Vec<String> {
        match &self.config {
            Some((_, routes, _, _)) if self.ip_sites_off => routes.iter().filter(|r| r.lan).map(|r| r.id.clone()).collect(),
            _ => vec![],
        }
    }
}

/// A Caddy that exits within this long of its start did not get its listeners up. Two ticks apart,
/// so the regular check (one tick after the start, plus the tick's own work) falls inside it, while
/// ticks run back to back by app operations do not count as a run.
const CADDY_EARLY: Duration = Duration::from_secs(2 * TICK.as_secs());
const CA_RETRY: Duration = Duration::from_secs(60);
/// Wait before re-rendering the apps again after a re-render failed or found an app busy.
const RERENDER_RETRY: Duration = Duration::from_secs(60);

/// Re-renders the claimed apps for new web ports; returns when it is done.
pub type Rerender = Box<dyn Fn(&Paths, WebPorts) -> Result<(), String> + Send + Sync>;
/// Re-renders the claimed apps that use `${KONAK_LAN_URL}` for a new LAN IP; returns when it is done.
pub type LanRerender = Box<dyn Fn(&Paths, &str) -> Result<(), String> + Send + Sync>;

/// What the claimed apps' settings must be rendered for again.
#[derive(Clone, Debug, PartialEq)]
enum RenderFor {
    Ports(WebPorts),
    LanIp(String),
}

/// The re-render a tick starts, if any: new web `ports` first (that render reads the IP of now too),
/// then a LAN `ip` the apps were not rendered for. Without a LAN IP the last one stays rendered: there
/// is no LAN to serve meanwhile, and a short drop does not restart the apps twice.
fn rerender_due(s: &State, ports: Option<WebPorts>, ip: Option<&str>) -> Option<RenderFor> {
    match (ports, ip) {
        (Some(p), _) if s.rendered_ports != p => Some(RenderFor::Ports(p)),
        (_, Some(ip)) if s.rendered_lan_ip.as_deref() != Some(ip) => Some(RenderFor::LanIp(ip.to_string())),
        _ => None,
    }
}

#[derive(Default)]
struct RerenderJob {
    running: bool,
    retry_at: Option<Instant>,
}

/// Wait before restarting a Caddy that exited `failures` times in a row: 10 s doubling to ~10 min.
pub fn caddy_backoff(failures: u32) -> Duration {
    TICK * 2u32.pow(failures.clamp(1, 7) - 1)
}

/// How long the keepalive or mDNS waits before its next start after `failures` short runs in a row:
/// the tick, doubling, up to `RESTART_MAX`.
fn restart_backoff(failures: u32) -> Duration {
    (TICK * 2u32.pow(failures.clamp(1, 6) - 1)).min(RESTART_MAX)
}

/// The longest wait before the keepalive or mDNS is started again.
const RESTART_MAX: Duration = Duration::from_secs(300);
/// A run of the keepalive or mDNS this long worked: the next start after it is not held back.
const RUN_LASTED: Duration = Duration::from_secs(60);

/// When the keepalive or mDNS may be started again. A run that ends before `RUN_LASTED`, or a start
/// that fails, doubles the wait, from the tick up to `RESTART_MAX`; a run that lasted resets it. A
/// wsl.exe that exits at once (an unregistered distro, WSL mid-update) is otherwise started, and
/// logged, at every tick.
#[derive(Default)]
struct Restarts {
    failures: u32,
    started_at: Option<Instant>,
    retry_at: Option<Instant>,
}

impl Restarts {
    fn may_start(&self, now: Instant) -> bool {
        self.retry_at.is_none_or(|t| now >= t)
    }

    fn started(&mut self, now: Instant) {
        self.started_at = Some(now);
    }

    /// The process ended, or did not start, at `now`; the wait before the next start.
    fn ended(&mut self, now: Instant) -> Duration {
        let lasted = self.started_at.take().is_some_and(|s| now.saturating_duration_since(s) >= RUN_LASTED);
        self.failures = if lasted { 0 } else { self.failures + 1 };
        let wait = if lasted { Duration::ZERO } else { restart_backoff(self.failures) };
        self.retry_at = Some(now + wait);
        wait
    }
}

pub struct Supervisor {
    paths: Paths,
    procs: Mutex<Procs>,
    started: Mutex<bool>,
    /// The background loop exists (it runs once per process; `stop_all` only idles it).
    looping: AtomicBool,
    /// What the panel shows; its own lock, so reading it never waits for a tick.
    web: Mutex<WebStatus>,
    job: Mutex<RerenderJob>,
    /// Called when the web ports or the port 80 owner change (the UI emits `status`).
    notify: OnceLock<Box<dyn Fn() + Send + Sync>>,
    /// Runs the re-render for new web ports; `apps::rerender_for_ports` when none is set.
    rerender: OnceLock<Rerender>,
    /// Runs the re-render for a new LAN IP; `apps::rerender_for_lan_ip` when none is set.
    lan_rerender: OnceLock<LanRerender>,
    /// Called at the end of every tick, off the process lock (the backup schedule).
    after_tick: OnceLock<Box<dyn Fn() + Send + Sync>>,
    /// Konak's firewall rules are missing: Caddy and mDNS stay off the LAN until a repair adds
    /// them. Listening there without a rule would make Windows ask "allow access?", and Allow
    /// opens the program on Public networks too.
    lan_blocked: AtomicBool,
    /// Apps whose route is taken out while an update works on them (`pause_route`); in memory only,
    /// an update that did not finish is resumed by `update::recover` at the next start.
    paused: Mutex<HashSet<String>>,
    /// A port 80 owner lookup runs (`look_up_port80_owner`): one at a time.
    owner_lookup: AtomicBool,
}

fn alive(c: &mut Option<Child>) -> bool {
    matches!(c.as_mut().map(|c| c.try_wait()), Some(Ok(None)))
}

fn kill(c: &mut Option<Child>) {
    if let Some(mut child) = c.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// IPv4 of the interface holding the default route. Connecting a UDP socket sends no packets.
pub fn lan_ip() -> Option<String> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    let ip = s.local_addr().ok()?.ip();
    (!ip.is_unspecified() && !ip.is_loopback()).then(|| ip.to_string())
}

/// Starts the process that keeps the distro running, and logs whether it started. A failure is
/// logged once per streak (`failing` says one is under way), not at every tick.
fn start_keepalive(paths: &Paths, failing: &mut bool) -> Option<Child> {
    match shell::spawn_hidden("wsl.exe", &shell::distro_args(&paths.distro, &["--", "sleep", "infinity"]), None) {
        Ok(c) => {
            *failing = false;
            crate::log(paths, "supervisor: keepalive (re)started");
            Some(c)
        }
        Err(e) => {
            if !std::mem::replace(failing, true) {
                crate::log(paths, &format!("supervisor: keepalive did not start: {e} (logged again only after it starts)"));
            }
            None
        }
    }
}

/// Keeps the keepalive running, started again as `Restarts` allows. One that ran and ended means
/// the distro stopped (or restarted), and the app store's mount with it, so the storage gate checks
/// the store again before the next operation.
fn keep_keepalive(paths: &Paths, p: &mut Procs, now: Instant) {
    if alive(&mut p.keepalive) {
        return;
    }
    if p.keepalive.take().is_some() {
        crate::installer::storage_forget_ready();
        let wait = p.keepalive_restarts.ended(now);
        if !wait.is_zero() {
            crate::log(paths, &format!("supervisor: keepalive ended soon after its start; next start in {} s", wait.as_secs()));
        }
    }
    if !p.keepalive_restarts.may_start(now) {
        return;
    }
    p.keepalive = start_keepalive(paths, &mut p.keepalive_failing);
    if p.keepalive.is_some() {
        p.keepalive_restarts.started(now);
    } else {
        p.keepalive_restarts.ended(now);
    }
}

/// Keeps the mDNS responder running on `ip` for `names`, started again as `Restarts` allows.
fn keep_mdns(paths: &Paths, p: &mut Procs, ip: &str, names: &[String], now: Instant) {
    if alive(&mut p.mdns) {
        return;
    }
    if p.mdns.take().is_some() {
        let wait = p.mdns_restarts.ended(now);
        if !wait.is_zero() {
            crate::log(paths, &format!("supervisor: mdns ended soon after its start; next start in {} s (see mdns.log)", wait.as_secs()));
        }
    }
    if !p.mdns_restarts.may_start(now) {
        return;
    }
    match shell::spawn_hidden(&paths.mdns().to_string_lossy(), &[ip, "86400", &names.join(",")], Some(&paths.log_dir().join("mdns.log"))) {
        Ok(c) => {
            p.mdns = Some(c);
            p.mdns_restarts.started(now);
            crate::log(paths, "supervisor: mdns (re)started");
        }
        Err(e) => {
            let wait = p.mdns_restarts.ended(now);
            crate::log(paths, &format!("supervisor: mdns did not start: {e}; next start in {} s", wait.as_secs()));
        }
    }
}

impl Supervisor {
    pub fn new(paths: Paths) -> Arc<Self> {
        Arc::new(Supervisor {
            paths,
            procs: Mutex::new(Procs::default()),
            started: Mutex::new(false),
            looping: AtomicBool::new(false),
            web: Mutex::new(WebStatus::default()),
            job: Mutex::new(RerenderJob::default()),
            notify: OnceLock::new(),
            rerender: OnceLock::new(),
            lan_rerender: OnceLock::new(),
            after_tick: OnceLock::new(),
            lan_blocked: AtomicBool::new(false),
            paused: Mutex::new(HashSet::new()),
            owner_lookup: AtomicBool::new(false),
        })
    }

    /// Keeps Caddy and mDNS off the LAN (`true`) or lets them run; takes effect at the next tick.
    pub fn set_lan_blocked(&self, blocked: bool) {
        if self.lan_blocked.swap(blocked, Ordering::SeqCst) != blocked {
            crate::log(&self.paths, if blocked { "supervisor: firewall rules missing; Caddy and mDNS stay off the LAN until Repair" } else { "supervisor: firewall rules present; Caddy and mDNS may run" });
        }
    }

    /// Set once, before `start`: run at the end of every tick. It must return quickly (start long
    /// work on a thread of its own).
    pub fn set_after_tick(&self, f: impl Fn() + Send + Sync + 'static) {
        let _ = self.after_tick.set(Box::new(f));
    }

    /// Set once, before `start`: called (on the supervisor's threads) when the web ports or the
    /// port 80 owner change.
    pub fn on_change(&self, f: impl Fn() + Send + Sync + 'static) {
        let _ = self.notify.set(Box::new(f));
    }

    /// Set once, before `start`: how the claimed apps are re-rendered when the web ports change.
    pub fn set_rerender(&self, f: impl Fn(&Paths, WebPorts) -> Result<(), String> + Send + Sync + 'static) {
        let _ = self.rerender.set(Box::new(f));
    }

    /// Set once, before `start`: how the claimed apps that use `${KONAK_LAN_URL}` are re-rendered
    /// when the LAN IP changes.
    pub fn set_lan_rerender(&self, f: impl Fn(&Paths, &str) -> Result<(), String> + Send + Sync + 'static) {
        let _ = self.lan_rerender.set(Box::new(f));
    }

    /// Leaves the app's route (its Caddy site and mDNS name) out from the next tick on, until
    /// `resume_route`; the caller ticks to apply it at once.
    pub fn pause_route(&self, id: &str) {
        self.paused.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(id.to_string());
    }

    pub fn resume_route(&self, id: &str) {
        self.paused.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(id);
    }

    pub fn route_paused(&self, id: &str) -> bool {
        self.paused.lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(id)
    }

    /// `routes` without the paused ones, and without the apps konak-boot skipped (their folder is
    /// missing: nothing answers until their mounts start, `apps::boot_skipped`).
    fn unpaused(&self, mut routes: Vec<Route>) -> Vec<Route> {
        let paused = self.paused.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        routes.retain(|r| !paused.contains(&r.id) && !crate::apps::boot_skipped(&r.id));
        routes
    }

    /// The web ports Caddy serves on, for the panel.
    pub fn web_status(&self) -> WebStatus {
        self.web.lock().unwrap().clone()
    }

    fn changed(&self) {
        if let Some(f) = self.notify.get() {
            f();
        }
    }

    /// Starts the background loop once; later calls do nothing. Ticks do nothing before this.
    /// After `stop_all` it lets the same loop tick again (a Konak update whose installer did not
    /// start), so the children come back on the next tick.
    pub fn start(self: &Arc<Self>) {
        *self.started.lock().unwrap() = true;
        if self.looping.swap(true, Ordering::SeqCst) {
            return;
        }
        let me = Arc::clone(self);
        std::thread::spawn(move || loop {
            me.tick();
            std::thread::sleep(TICK);
        });
    }

    /// Whether HTTPS sites can be served. Once ready, only the CA files are checked (cheap); while
    /// not, setting the CA up is retried once a minute, and the config is rewritten when it works.
    fn ca_ready(&self, p: &mut Procs) -> bool {
        let paths = &self.paths;
        if p.ca_ready {
            p.ca_ready = paths.ca_cert().exists() && paths.ca_key().exists();
        } else if p.ca_retry_at.is_none_or(|t| Instant::now() >= t) {
            // Caddy keeps its intermediate CA key in its storage folder, so HTTPS also needs that
            // folder locked down to the current user.
            p.ca_ready = crate::ca::ensure(paths)
                .and_then(|_| crate::ca::prepare_caddy_storage(paths))
                .map_err(|e| crate::log(paths, &format!("supervisor: CA unavailable, HTTPS sites off, retry in {} s: {e}", CA_RETRY.as_secs())))
                .is_ok();
            p.ca_retry_at = (!p.ca_ready).then(|| Instant::now() + CA_RETRY);
        }
        p.ca_ready
    }

    /// Writes the home page again from the running config (its texts follow Konak's Language setting,
    /// `crate::ui_text`); Caddy serves the file as it is, so nothing restarts.
    pub fn rewrite_home_page(&self) {
        let p = self.procs.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((ip, routes, _, ports)) = &p.config {
            let routes: Vec<Route> = routes.iter().map(|r| Route { lan: r.lan && !p.ip_sites_off, ..r.clone() }).collect();
            let _ = std::fs::create_dir_all(self.paths.site_dir());
            let _ = std::fs::write(self.paths.site_dir().join("index.html"), home_page(&routes, *ports, Some(ip), &crate::ui_text));
        }
    }

    /// Writes the home page, the downloadable root certificate and the Caddyfile.
    fn write_config(&self, ip: &str, routes: &[Route], https: bool, ports: WebPorts) {
        let p = &self.paths;
        let site = p.site_dir();
        let _ = std::fs::create_dir_all(&site);
        let _ = std::fs::create_dir_all(p.caddy_storage());
        let _ = std::fs::write(site.join("index.html"), home_page(routes, ports, Some(ip), &crate::ui_text));
        if https {
            let _ = std::fs::copy(p.ca_cert(), site.join("konak-root.crt"));
        }
        let (cert, key) = (p.ca_cert(), p.ca_key());
        let files = CaddyFiles { storage: &p.caddy_storage(), site: &site, ca: https.then_some((cert.as_path(), key.as_path())) };
        let _ = std::fs::write(p.caddyfile(), caddyfile(ip, routes, &files, ports));
    }

    /// Stops Caddy and mDNS and writes `config` for their next start, which comes at once, whatever
    /// the old one's failures were.
    fn take_config(&self, p: &mut Procs, config: (String, Vec<Route>, bool, WebPorts)) {
        kill(&mut p.caddy);
        kill(&mut p.mdns);
        p.caddy_failures = 0;
        p.caddy_retry_at = None;
        p.mdns_restarts = Restarts::default();
        p.ip_sites_off = false;
        let (ip, routes, https, ports) = &config;
        self.write_config(ip, routes, *https, *ports);
        p.config = Some(config);
    }

    /// A Caddy that exited within `CADDY_EARLY` of its start, with IP sites in its config, most likely
    /// could not bind one of their addresses (Caddy exits at once when a listener fails), which
    /// would also keep every `.local` name and the home page down. Its config is written again
    /// without the IP sites for an immediate start, until the next `take_config`. Returns the
    /// dropped sites (`id (url)`), or `None` when this exit is an ordinary failure.
    fn drop_ip_sites(&self, p: &mut Procs) -> Option<String> {
        let (ip, routes, https, ports) = p.config.clone().filter(|_| p.caddy_started.is_some_and(|t| t.elapsed() < CADDY_EARLY) && !p.ip_sites_off)?;
        let dropped: Vec<String> = routes.iter().filter(|r| r.lan).map(|r| format!("{} ({})", r.id, crate::apps::lan_url(&ip, r.port))).collect();
        if dropped.is_empty() {
            return None;
        }
        p.ip_sites_off = true;
        p.caddy_retry_at = None;
        let names_only: Vec<Route> = routes.into_iter().map(|r| Route { lan: false, ..r }).collect();
        self.write_config(&ip, &names_only, https, ports);
        Some(dropped.join(", "))
    }

    /// The web ports for this tick, and whether the program holding port 80 should be looked up.
    /// Port 80 is tested before Caddy starts on its own (first start, or after it exited), and once
    /// a minute while on the fallback. A restart for a new app list keeps the current choice: Konak's
    /// own Caddy held the port until a moment ago. The fallback pair is picked on a fresh start only,
    /// for the same reason, and then the pair in use stays while it is free.
    fn choose_ports(&self, p: &mut Procs, ip: &str) -> (WebPorts, bool) {
        self.choose_ports_with(p, ip, &can_bind)
    }

    /// `choose_ports` with the bind test passed in (`can_bind`), so the choice can be tested without
    /// sockets.
    fn choose_ports_with(&self, p: &mut Procs, ip: &str, can_bind: &dyn Fn(&str, u16) -> bool) -> (WebPorts, bool) {
        let before = p.choice.ports;
        let starting = !alive(&mut p.caddy) && p.caddy_retry_at.is_none_or(|t| Instant::now() >= t);
        let mut owner = false;
        if starting || before.is_none() {
            let ports = if can_bind(ip, WebPorts::STANDARD.http) {
                if !can_bind(ip, WebPorts::STANDARD.https) {
                    crate::log(&self.paths, &format!("supervisor: port 443 on {ip} is held by another program; HTTPS sites fail until it is free"));
                }
                WebPorts::STANDARD
            } else {
                first_free_fallback(before, |port| can_bind(ip, port)).unwrap_or_else(|| {
                    // As with a single fallback pair: Caddy tries the first one, fails, and backs off.
                    let all = WebPorts::FALLBACKS.map(|f| format!("{}/{}", f.http, f.https)).join(", ");
                    crate::log(&self.paths, &format!("supervisor: port 80 and every fallback pair ({all}) on {ip} are held by other programs; trying the first pair anyway"));
                    WebPorts::FALLBACKS[0]
                })
            };
            p.choice = PortChoice::fresh(ports);
            p.last_port_test = Some(Instant::now());
            owner = ports.is_fallback();
        } else if before.is_some_and(WebPorts::is_fallback) && p.last_port_test.is_none_or(|t| t.elapsed() >= PORT_RETEST) {
            let free = can_bind(ip, WebPorts::STANDARD.http);
            p.choice = p.choice.retest(free);
            p.last_port_test = Some(Instant::now());
            // The holder may have changed (IIS stopped, XAMPP started).
            owner = !free;
        }
        let ports = p.choice.ports.unwrap_or_default();
        if before != p.choice.ports {
            let why = if ports.is_fallback() { "port 80 is held by another program" } else { "port 80 is free" };
            crate::log(&self.paths, &format!("supervisor: {why} on {ip}; serving on ports {}/{}", ports.http, ports.https));
        }
        (ports, owner)
    }

    /// Records the ports for the panel; true when they changed. The owner is cleared off the fallback.
    fn set_web(&self, ports: WebPorts) -> bool {
        let mut w = self.web.lock().unwrap();
        let owner = if ports.is_fallback() { w.port80_owner.clone() } else { None };
        let new = WebStatus { http: ports.http, https: ports.https, port80_owner: owner };
        let changed = *w != new;
        *w = new;
        changed
    }

    /// Whether a port 80 owner lookup may start now; it ends with `end_owner_lookup`.
    fn begin_owner_lookup(&self) -> bool {
        !self.owner_lookup.swap(true, Ordering::SeqCst)
    }

    fn end_owner_lookup(&self) {
        self.owner_lookup.store(false, Ordering::SeqCst);
    }

    /// Finds the program holding port 80 (one read-only PowerShell run) on its own thread, one
    /// lookup at a time: a PowerShell that stalls (a broken CIM provider) would otherwise add a
    /// thread and a powershell.exe at every retest while another program holds port 80.
    fn look_up_port80_owner(self: &Arc<Self>, ip: String) {
        if !self.begin_owner_lookup() {
            return;
        }
        struct Ends(Arc<Supervisor>);
        impl Drop for Ends {
            fn drop(&mut self) {
                self.0.end_owner_lookup();
            }
        }
        let me = Arc::clone(self);
        std::thread::spawn(move || {
            let _ends = Ends(Arc::clone(&me));
            let caddy = me.paths.caddy().to_string_lossy().to_string();
            let hb = crate::diag::heartbeat(&me.paths);
            let konak = crate::diag::KonakCaddy::new(hb.as_ref(), crate::installer::now(), &caddy);
            let owner = crate::diag::net_facts(&me.paths, Some(&ip)).ok().and_then(|n| crate::diag::port80_owner(&n, &ip, konak));
            let mut w = me.web.lock().unwrap();
            // Back on port 80 meanwhile: there is no owner to show.
            if w.http == WebPorts::STANDARD.http || w.port80_owner == owner {
                return;
            }
            crate::log(&me.paths, &format!("supervisor: port 80 is held by {}", owner.as_deref().unwrap_or("an unknown program")));
            w.port80_owner = owner;
            drop(w);
            me.changed();
        });
    }

    /// Re-renders the claimed apps for new web ports or a new LAN IP on its own thread, one run at
    /// a time (of either kind), and again a minute after a failure. The runs themselves are
    /// idempotent (`apps::rerender_for_ports`, `apps::rerender_for_lan_ip`).
    fn start_rerender(self: &Arc<Self>, what: RenderFor) {
        {
            let mut job = self.job.lock().unwrap();
            if job.running || job.retry_at.is_some_and(|t| Instant::now() < t) {
                return;
            }
            job.running = true;
        }
        let target = match &what {
            RenderFor::Ports(p) => format!("ports {}/{}", p.http, p.https),
            RenderFor::LanIp(ip) => format!("LAN IP {ip}"),
        };
        crate::log(&self.paths, &format!("supervisor: re-rendering the claimed apps for {target}"));
        let me = Arc::clone(self);
        std::thread::spawn(move || {
            let result = match (&what, me.rerender.get(), me.lan_rerender.get()) {
                (RenderFor::Ports(p), Some(f), _) => f(&me.paths, *p),
                (RenderFor::Ports(p), None, _) => crate::apps::rerender_for_ports(&me.paths, *p, &|_, _| {}),
                (RenderFor::LanIp(ip), _, Some(f)) => f(&me.paths, ip),
                (RenderFor::LanIp(ip), _, None) => crate::apps::rerender_for_lan_ip(&me.paths, ip, &|_, _| {}),
            };
            let mut job = me.job.lock().unwrap();
            job.running = false;
            job.retry_at = result.is_err().then(|| Instant::now() + RERENDER_RETRY);
            drop(job);
            match result {
                Ok(()) => crate::log(&me.paths, &format!("supervisor: apps re-rendered for {target}")),
                Err(e) => crate::log(&me.paths, &format!("supervisor: re-render for {target} not finished, retry in {} s: {e}", RERENDER_RETRY.as_secs())),
            }
        });
    }

    /// Starts Caddy unless it runs or is backing off. A Caddy that exited on its own (port 80
    /// taken, for example) is restarted with a growing delay, so it does not restart and log every
    /// tick forever.
    fn keep_caddy(&self, p: &mut Procs) {
        if alive(&mut p.caddy) {
            p.caddy_failures = 0;
            p.caddy_retry_at = None;
            return;
        }
        if let Some(mut old) = p.caddy.take() {
            let code = old.try_wait().ok().flatten().and_then(|s| s.code());
            if let Some(dropped) = self.drop_ip_sites(p) {
                crate::log(&self.paths, &format!("supervisor: caddy exited ({code:?}) right after its start with IP sites in its config, so one of their addresses is probably held by another program (see caddy.log); started again without the IP sites for {dropped}; they are tried again when the apps, the web ports or the LAN IP change"));
            } else {
                p.caddy_failures += 1;
                let wait = caddy_backoff(p.caddy_failures);
                p.caddy_retry_at = Some(Instant::now() + wait);
                crate::log(&self.paths, &format!("supervisor: caddy exited ({code:?}), {} in a row, next start in {} s (see caddy.log)", p.caddy_failures, wait.as_secs()));
            }
        }
        if p.caddy_retry_at.is_some_and(|t| Instant::now() < t) {
            return;
        }
        let cf = self.paths.caddyfile();
        let log = self.paths.log_dir().join("caddy.log");
        match shell::spawn_hidden(&self.paths.caddy().to_string_lossy(), &["run", "--config", &cf.to_string_lossy(), "--adapter", "caddyfile"], Some(&log)) {
            Ok(c) => {
                p.caddy = Some(c);
                p.caddy_started = Some(Instant::now());
                crate::log(&self.paths, "supervisor: caddy started");
            }
            Err(e) => {
                p.caddy_failures += 1;
                p.caddy_retry_at = Some(Instant::now() + caddy_backoff(p.caddy_failures));
                crate::log(&self.paths, &format!("supervisor: caddy did not start: {e}"));
            }
        }
    }

    pub fn tick(self: &Arc<Self>) {
        if !*self.started.lock().unwrap() {
            return;
        }
        let mut p = self.procs.lock().unwrap();
        // stop_all may have run while this tick waited for the lock.
        if !*self.started.lock().unwrap() {
            return;
        }

        keep_keepalive(&self.paths, &mut p, Instant::now());

        // A state.json that cannot be read keeps the running config rather than dropping every app.
        let state = State::try_load(&self.paths);
        let (routes, skipped) = match &state {
            Ok(s) => routes_checked(s, &|id| crate::apps::serve(&self.paths, id)),
            Err(_) => match &p.config {
                Some((_, r, _, _)) => (r.clone(), vec![]),
                None => (vec![], vec![]),
            },
        };
        let routes = self.unpaused(routes);
        let mut names = vec![HOME_NAME.to_string()];
        names.extend(routes.iter().map(|r| r.name.clone()));
        let ip = lan_ip();
        let (mut web_changed, mut active) = (false, None);
        let blocked = self.lan_blocked.load(Ordering::SeqCst);
        if blocked && (p.caddy.is_some() || p.mdns.is_some()) {
            kill(&mut p.caddy);
            kill(&mut p.mdns);
            // Written again (and the processes started) once the block is lifted.
            p.config = None;
        }
        if let Some(ip) = ip.as_ref().filter(|_| !blocked) {
            let https = self.ca_ready(&mut p);
            let (ports, look_up_owner) = self.choose_ports(&mut p, ip);
            web_changed = self.set_web(ports);
            if look_up_owner {
                self.look_up_port80_owner(ip.clone());
            }
            active = Some(ports);
            let config = Some((ip.clone(), routes.clone(), https, ports));
            if p.config != config {
                self.take_config(&mut p, (ip.clone(), routes.clone(), https, ports));
                crate::log(&self.paths, &format!("supervisor: LAN IP {ip}, names {}", names.join(",")));
                if !skipped.is_empty() {
                    crate::log(&self.paths, &format!("supervisor: no route for {}: name already in use or not valid", skipped.join(",")));
                }
            }
            self.keep_caddy(&mut p);
            keep_mdns(&self.paths, &mut p, ip, &names, Instant::now());
        }

        let pid = |c: &Option<Child>| c.as_ref().map(Child::id);
        let beat = Heartbeat {
            last_tick_unix: crate::installer::now(),
            lan_ip: ip.as_deref(),
            names,
            pids: Pids { keepalive: pid(&p.keepalive), caddy: pid(&p.caddy), mdns: pid(&p.mdns) },
            https_available: p.config.as_ref().is_some_and(|c| c.2),
            caddy_failures: p.caddy_failures,
            web_ports: p.config.as_ref().map(|c| c.3).unwrap_or_default(),
            port80_owner: self.web.lock().unwrap().port80_owner.clone(),
            lan_blocked: blocked,
            ip_sites_dropped: p.ip_sites_dropped(),
        };
        // Written before any re-render starts, so an app operation reads the new ports from it.
        if let Err(e) = write_atomic(&self.paths.supervisor_file(), &serde_json::to_string_pretty(&beat).unwrap()) {
            crate::log(&self.paths, &format!("supervisor: heartbeat not written: {e}"));
        }
        drop(p);

        if web_changed {
            self.changed();
        }
        // Apps whose settings still carry the other ports or LAN IP: re-render them, off the lock.
        if let Some(what) = state.as_ref().ok().and_then(|s| rerender_due(s, active, ip.as_deref())) {
            self.start_rerender(what);
        }
        if let Some(f) = self.after_tick.get() {
            f();
        }
    }

    /// Restarts Caddy and the mDNS responder with a freshly written config at once, e.g. after the
    /// root CA files were replaced (Caddy reads them only when it starts).
    pub fn restart_web(self: &Arc<Self>) {
        self.procs.lock().unwrap().config = None;
        self.tick();
    }

    /// Stops the children: later ticks (the loop, an op thread) do nothing until `start` again.
    pub fn stop_all(&self) {
        *self.started.lock().unwrap() = false;
        let mut p = self.procs.lock().unwrap();
        kill(&mut p.mdns);
        kill(&mut p.caddy);
        kill(&mut p.keepalive);
        p.config = None;
        p.choice = PortChoice::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog;
    use std::path::PathBuf;

    fn route(name: &str, port: u16, https: bool) -> Route {
        Route { id: name.into(), name: name.into(), port, https, lan: false }
    }

    /// A tick re-renders for new web ports first; then, for a LAN IP the apps were not rendered for.
    /// Without a LAN IP the last rendered one stays (nothing to serve meanwhile, no churn).
    #[test]
    fn a_new_lan_ip_is_due_for_a_rerender_after_the_ports() {
        let ip = "192.168.1.5";
        let s = State { rendered_lan_ip: Some(ip.into()), ..State::default() };
        assert_eq!(rerender_due(&s, Some(WebPorts::STANDARD), Some(ip)), None);
        assert_eq!(rerender_due(&s, Some(WebPorts::STANDARD), None), None);
        assert_eq!(rerender_due(&s, None, Some(ip)), None);
        assert_eq!(rerender_due(&s, Some(WebPorts::STANDARD), Some("10.0.0.7")), Some(RenderFor::LanIp("10.0.0.7".into())));
        // Kept off the LAN (no active ports): the apps still follow the IP.
        assert_eq!(rerender_due(&s, None, Some("10.0.0.7")), Some(RenderFor::LanIp("10.0.0.7".into())));
        let fb = WebPorts::FALLBACKS[0];
        assert_eq!(rerender_due(&s, Some(fb), Some("10.0.0.7")), Some(RenderFor::Ports(fb)));
        // A state from before the LAN IP was recorded: the first IP is due (cheap when no app uses it).
        assert_eq!(rerender_due(&State::default(), Some(WebPorts::STANDARD), Some(ip)), Some(RenderFor::LanIp(ip.into())));
    }

    /// The LAN IP an app's settings are rendered with is the supervisor's, from its heartbeat; none
    /// before the first heartbeat, and an unreadable heartbeat is an error, never an empty address.
    #[test]
    fn the_render_lan_ip_comes_from_the_heartbeat() {
        let paths = crate::settings::tests::temp_paths("render-lan-ip");
        let none = render_lan_ip(&paths);
        std::fs::write(paths.supervisor_file(), r#"{"last_tick_unix":5,"lan_ip":"192.168.1.5","names":["konak"],"pids":{},"https_available":true,"caddy_failures":0}"#).unwrap();
        let some = render_lan_ip(&paths);
        std::fs::write(paths.supervisor_file(), "{torn").unwrap();
        let torn = render_lan_ip(&paths);
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(none, Ok(None));
        assert_eq!(some, Ok(Some("192.168.1.5".into())));
        assert!(torn.is_err());
    }

    /// A keepalive that cannot start is logged as such, once per streak of failed ticks (not every
    /// 10 s), and again after a tick that started it.
    #[test]
    fn a_keepalive_that_cannot_start_is_logged_as_such() {
        let paths = crate::settings::tests::temp_paths("keepalive-log");
        let mut failing = false;
        // Unit tests never start wsl.exe (shell::fake), so the spawn fails here.
        let child = start_keepalive(&paths, &mut failing);
        let _ = start_keepalive(&paths, &mut failing);
        let _ = start_keepalive(&paths, &mut failing);
        let streak = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
        failing = false; // as after a tick that started it
        let _ = start_keepalive(&paths, &mut failing);
        let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(child.is_none() && failing);
        assert_eq!(streak.matches("supervisor: keepalive did not start: ").count(), 1, "{streak}");
        assert_eq!(log.matches("supervisor: keepalive did not start: ").count(), 2, "{log}");
        assert!(!log.contains("(re)started"), "{log}");
    }

    /// A keepalive whose wsl.exe exits at once is started again after the tick, then after twice as
    /// long each time, up to 5 minutes; a run that lasted starts it again at once.
    #[test]
    fn a_keepalive_that_ends_at_once_backs_off() {
        let paths = crate::settings::tests::temp_paths("keepalive-backoff");
        let dir = paths.home.join("fake");
        std::fs::create_dir_all(&dir).unwrap();
        let quick = dir.join("exits.cmd");
        std::fs::write(&quick, "@exit /b 1\r\n").unwrap();
        let _wsl = shell::fake::wsl_program(&quick.to_string_lossy());
        let mut p = Procs::default();
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let tick = |s: u64, p: &mut Procs| {
            keep_keepalive(&paths, p, at(s));
            // Wait for the stand-in to exit, as a keepalive whose distro is gone does.
            let deadline = Instant::now() + Duration::from_secs(5);
            while p.keepalive.as_mut().is_some_and(|c| c.try_wait().ok().flatten().is_none()) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        for s in [0, 1, 11, 12, 25, 33, 34, 70, 74] {
            tick(s, &mut p);
        }
        // Started at 0, 11 (after 10 s), 33 (after 20 s) and 74 (after 40 s).
        let quick_starts = std::fs::read_to_string(paths.install_log()).unwrap_or_default().matches("keepalive (re)started").count();
        // A run that lasted: started again at the next tick.
        p.keepalive_restarts.started(at(200));
        tick(300, &mut p);
        let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(quick_starts, 4, "{log}");
        assert_eq!(log.matches("keepalive (re)started").count(), 5, "{log}");
        let waits: Vec<u64> = (1..=8).map(|n| restart_backoff(n).as_secs()).collect();
        assert_eq!(waits, [10, 20, 40, 80, 160, 300, 300, 300]);
    }

    /// An mDNS responder that cannot start is not logged as started, and is tried again with the
    /// same back-off.
    #[test]
    fn an_mdns_that_cannot_start_is_not_logged_as_started() {
        let paths = crate::settings::tests::temp_paths("mdns-backoff");
        let mut p = Procs::default();
        let t0 = Instant::now();
        // The test home has no mdns-responder.exe: every spawn fails.
        for s in [0, 1, 11, 12, 31] {
            keep_mdns(&paths, &mut p, "192.168.1.5", &["konak".to_string()], t0 + Duration::from_secs(s));
        }
        let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(!log.contains("mdns (re)started"), "{log}");
        assert_eq!(log.matches("supervisor: mdns did not start: ").count(), 3, "tried at 0, 11 and 31 s: {log}");
    }

    /// Item 45.3 (T9): the supervisor's port choice with a fake bind test. Fresh start: 80 free is
    /// 80/443 (443 held only logs); 80 held takes the first fallback pair whose two ports are free;
    /// none free tries the first pair with a log line. On a fallback, the periodic re-test binds
    /// port 80 only.
    #[test]
    fn the_port_choice_follows_the_bind_test() {
        let paths = crate::settings::tests::temp_paths("choose-ports");
        let s = Supervisor::new(paths.clone());
        let ip = "192.168.1.5";
        let [pair0, pair1, _] = WebPorts::FALLBACKS;
        let tried = std::cell::RefCell::new(vec![]);
        let fresh = |held: &[u16]| {
            let mut p = Procs::default();
            tried.borrow_mut().clear();
            let r = s.choose_ports_with(&mut p, ip, &|i, port| {
                assert_eq!(i, ip);
                tried.borrow_mut().push(port);
                !held.contains(&port)
            });
            (r, p.choice.ports)
        };
        let free = fresh(&[]);
        let https_held = fresh(&[443]);
        let log_443 = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
        let pair0_https_held = fresh(&[80, pair0.https]);
        let tried_pairs = tried.borrow().clone();
        let all_held = fresh(&[80, pair0.http, pair1.https, WebPorts::FALLBACKS[2].http]);
        // On pair 1, Caddy running (its retry far off): only the re-test of port 80, once a minute.
        let mut p = Procs { choice: PortChoice::fresh(pair1), caddy_retry_at: Some(Instant::now() + Duration::from_secs(3600)), ..Procs::default() };
        tried.borrow_mut().clear();
        let held = s.choose_ports_with(&mut p, ip, &|_, port| {
            tried.borrow_mut().push(port);
            false
        });
        let retested = tried.borrow().clone();
        tried.borrow_mut().clear();
        let within_a_minute = s.choose_ports_with(&mut p, ip, &|_, port| {
            tried.borrow_mut().push(port);
            true
        });
        let not_again = tried.borrow().clone();
        let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(free, ((WebPorts::STANDARD, false), Some(WebPorts::STANDARD)));
        assert_eq!(https_held, ((WebPorts::STANDARD, false), Some(WebPorts::STANDARD)));
        assert!(log_443.contains(&format!("supervisor: port 443 on {ip} is held by another program")), "{log_443}");
        assert_eq!(pair0_https_held, ((pair1, true), Some(pair1)), "both ports of a pair must be free");
        assert!(tried_pairs.contains(&pair0.https), "{tried_pairs:?}");
        assert_eq!(all_held, ((pair0, true), Some(pair0)));
        assert!(log.contains("every fallback pair") && log.contains("trying the first pair anyway"), "{log}");
        assert_eq!((held, retested), ((pair1, true), vec![80]), "a re-test binds port 80 only, and looks the owner up");
        assert_eq!((within_a_minute, not_again), ((pair1, false), vec![]), "no second re-test within the minute");
    }

    /// A change of Konak's Language writes the home page again from the running config, without
    /// a Caddy restart; with no config yet there is nothing to write.
    #[test]
    fn the_home_page_is_written_again_from_the_running_config() {
        let paths = crate::settings::tests::temp_paths("home-again");
        let s = Supervisor::new(paths.clone());
        let page = paths.site_dir().join("index.html");
        s.rewrite_home_page();
        let before = page.exists();
        let route = Route { id: "memos".into(), name: "My notes".into(), port: 17100, https: false, lan: false };
        s.procs.lock().unwrap().config = Some(("192.168.1.5".into(), vec![route], false, WebPorts::STANDARD));
        s.rewrite_home_page();
        let html = std::fs::read_to_string(&page).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(!before);
        assert!(html.contains("My notes"), "{html}");
    }

    /// One port 80 owner lookup at a time; once it ended, the next may start.
    #[test]
    fn port80_owner_lookups_run_one_at_a_time() {
        let s = Supervisor::new(crate::settings::tests::temp_paths("owner-lookup"));
        assert!(s.begin_owner_lookup());
        assert!(!s.begin_owner_lookup(), "a second lookup while the first runs");
        s.end_owner_lookup();
        assert!(s.begin_owner_lookup());
    }

    /// A Konak update whose installer did not start: `start` after `stop_all` lets the one loop
    /// tick again, without a second loop.
    #[test]
    fn start_after_stop_all_resumes_the_same_loop() {
        let s = Supervisor::new(crate::settings::tests::temp_paths("resume"));
        s.looping.store(true, Ordering::SeqCst); // the loop of an earlier `start`, not spawned here
        s.start();
        assert!(*s.started.lock().unwrap());
        s.stop_all();
        assert!(!*s.started.lock().unwrap());
        s.start();
        assert!(*s.started.lock().unwrap(), "ticks again");
        assert!(s.looping.load(Ordering::SeqCst));
    }

    #[test]
    fn caddy_restarts_back_off() {
        let secs: Vec<u64> = (1..=9).map(|n| caddy_backoff(n).as_secs()).collect();
        assert_eq!(secs, [10, 20, 40, 80, 160, 320, 640, 640, 640]);
        assert_eq!(caddy_backoff(0).as_secs(), 10);
    }

    #[test]
    fn caddyfile_for_http_and_https_apps() {
        let (storage, site, cert, key) =
            (PathBuf::from(r"C:\K\caddy"), PathBuf::from(r"C:\K\site"), PathBuf::from(r"C:\K\ca\root.crt"), PathBuf::from(r"C:\K\ca\root.key"));
        let files = CaddyFiles { storage: &storage, site: &site, ca: Some((&cert, &key)) };
        let routes = [route("jellyfin", 17101, false), route("vault", 17103, true)];
        let c = caddyfile("192.168.1.5", &routes, &files, WebPorts::STANDARD);
        assert!(c.contains("skip_install_trust") && c.contains("persist_config off"));
        assert!(c.contains("storage file_system \"C:/K/caddy\""));
        assert!(c.contains("\t\t\troot {\n\t\t\t\tcert \"C:/K/ca/root.crt\"\n\t\t\t\tkey \"C:/K/ca/root.key\"\n"));
        assert!(c.contains("http://konak.local:80 {\n\tbind 192.168.1.5\n\troot * \"C:/K/site\"\n\theader Cache-Control no-cache\n\tfile_server\n}"));
        let proxy = |port: u16| format!("\treverse_proxy 127.0.0.1:{port} {{\n\t\theader_up X-Real-IP {{remote_host}}\n\t}}\n}}");
        assert!(c.contains(&format!("http://jellyfin.local:80 {{\n\tbind 192.168.1.5\n{}", proxy(17101))));
        assert!(c.contains(&format!("https://vault.local:443 {{\n\tbind 192.168.1.5\n\ttls internal\n{}", proxy(17103))));
        assert!(c.contains("http://vault.local:80 {\n\tbind 192.168.1.5\n\tredir https://vault.local{uri} permanent\n}"));
        assert!(c.ends_with("http://:80 {\n\tbind 192.168.1.5\n\trespond 404\n}\nhttps://:443 {\n\tbind 192.168.1.5\n\ttls internal\n\trespond 404\n}\n"));
        assert_eq!(c.matches('{').count(), c.matches('}').count());

        // Without the CA, HTTPS apps are dropped rather than served by some other CA.
        let no_ca = caddyfile("192.168.1.5", &routes, &CaddyFiles { storage: &storage, site: &site, ca: None }, WebPorts::STANDARD);
        assert!(!no_ca.contains("pki") && !no_ca.contains("vault.local") && no_ca.contains("jellyfin.local"));
        assert!(no_ca.contains("http://:80 {\n\tbind 192.168.1.5\n\trespond 404\n}") && !no_ca.contains(":443") && !no_ca.contains("tls internal"));
        // No HTTPS app: no 443 listener at all.
        let http_only = caddyfile("192.168.1.5", &routes[..1], &files, WebPorts::STANDARD);
        assert!(http_only.contains("http://:80 {") && !http_only.contains(":443"));
    }

    #[test]
    fn caddyfile_on_the_fallback_ports() {
        let (storage, site, cert, key) = (PathBuf::from("s"), PathBuf::from("w"), PathBuf::from("c"), PathBuf::from("k"));
        let files = CaddyFiles { storage: &storage, site: &site, ca: Some((&cert, &key)) };
        let routes = [route("jellyfin", 17101, false), route("vault", 17103, true)];
        let c = caddyfile("192.168.1.5", &routes, &files, WebPorts::FALLBACKS[0]);
        assert!(c.contains("http://konak.local:18080 {\n\tbind 192.168.1.5\n"));
        assert!(c.contains("http://jellyfin.local:18080 {\n\tbind 192.168.1.5\n\treverse_proxy 127.0.0.1:17101 "));
        assert!(c.contains("https://vault.local:18443 {\n\tbind 192.168.1.5\n\ttls internal\n"));
        // The redirect keeps the visitor on the fallback HTTPS port.
        assert!(c.contains("http://vault.local:18080 {\n\tbind 192.168.1.5\n\tredir https://vault.local:18443{uri} permanent\n}"));
        assert!(c.ends_with("http://:18080 {\n\tbind 192.168.1.5\n\trespond 404\n}\nhttps://:18443 {\n\tbind 192.168.1.5\n\ttls internal\n\trespond 404\n}\n"));
        assert!(!c.contains(":80 ") && !c.contains(":443 ") && !c.contains(":80{") && !c.contains(":443{"), "{c}");
        assert_eq!(c.matches('{').count(), c.matches('}').count());
    }

    #[test]
    fn urls_carry_the_port_only_on_the_fallback() {
        assert_eq!(route("movies", 17101, false).url(WebPorts::STANDARD), "http://movies.local");
        assert_eq!(route("vault", 17104, true).url(WebPorts::STANDARD), "https://vault.local");
        let fb = WebPorts::FALLBACKS[1];
        assert_eq!(route("movies", 17101, false).url(fb), "http://movies.local:28080");
        assert_eq!(route("vault", 17104, true).url(fb), "https://vault.local:28443");
        assert!(!WebPorts::STANDARD.is_fallback() && WebPorts::FALLBACKS.iter().all(|p| p.is_fallback()));
        assert_eq!(WebPorts::default(), WebPorts::STANDARD);
        let page = home_page(&[route("movies", 17101, false)], fb, None, &|k: &str| k.to_string());
        assert!(page.contains("<a href=\"http://movies.local:28080\">"));
    }

    #[test]
    fn fallback_pairs_stay_out_of_reserved_ranges_and_the_first_free_pair_wins() {
        for p in WebPorts::FALLBACKS {
            for port in [p.http, p.https] {
                // Mirrored WSL's reserved range, Linux's default ephemeral range, Windows' dynamic range.
                assert!(port < 32768 && !(44620..=48715).contains(&port), "{port}");
                assert!(!crate::catalog::PORT_RANGE.contains(&port), "{port}");
            }
        }
        assert_eq!(first_free_fallback(None, |_| true), Some(WebPorts::FALLBACKS[0]));
        // Both ports of a pair must be free: a taken HTTPS port skips the pair.
        assert_eq!(first_free_fallback(None, |p| p != WebPorts::FALLBACKS[0].https), Some(WebPorts::FALLBACKS[1]));
        assert_eq!(first_free_fallback(None, |p| p == WebPorts::FALLBACKS[2].http || p == WebPorts::FALLBACKS[2].https), Some(WebPorts::FALLBACKS[2]));
        assert_eq!(first_free_fallback(None, |_| false), None);
        // Ledger 04 R6: a Caddy restart keeps the pair in use while it is free, even when an earlier
        // pair has come free (every app's address stays); a taken one is left; 80/443 is no pair.
        let second = Some(WebPorts::FALLBACKS[1]);
        assert_eq!(first_free_fallback(second, |_| true), second);
        assert_eq!(first_free_fallback(second, |p| p != WebPorts::FALLBACKS[1].http), Some(WebPorts::FALLBACKS[0]));
        assert_eq!(first_free_fallback(Some(WebPorts::STANDARD), |_| true), Some(WebPorts::FALLBACKS[0]));
    }

    #[test]
    fn port_choice_returns_to_80_only_after_two_free_tests() {
        assert_eq!(PortChoice::fresh(WebPorts::STANDARD).ports, Some(WebPorts::STANDARD));
        // Any fallback pair, here the second, goes back to 80/443 the same way.
        let pair = WebPorts::FALLBACKS[1];
        let fallback = PortChoice::fresh(pair);
        assert_eq!(fallback.ports, Some(pair));
        let run = |tests: &[bool]| tests.iter().fold(fallback, |c, &free| c.retest(free)).ports.unwrap();
        assert_eq!(run(&[true]), pair, "one free test is not enough");
        assert_eq!(run(&[true, true]), WebPorts::STANDARD);
        assert_eq!(run(&[true, false, true]), pair, "a taken test resets the count");
        assert_eq!(run(&[true, false, true, true]), WebPorts::STANDARD);
        assert_eq!(run(&[false, false, false]), pair);
        // Back on 80/443 the count starts over, and a re-test there changes nothing.
        let back = fallback.retest(true).retest(true);
        assert_eq!(back, PortChoice::fresh(WebPorts::STANDARD));
        assert_eq!(back.retest(false), back);
        assert_eq!(PortChoice::default().retest(true), PortChoice::default());
    }

    #[test]
    fn bind_test_sees_a_taken_port() {
        // Loopback only: nothing on the LAN, no firewall prompt.
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        assert!(!can_bind("127.0.0.1", port));
        drop(l);
        assert!(can_bind("127.0.0.1", port));
        assert!(!can_bind("not an ip", 80));
    }

    #[test]
    fn routes_use_serve() {
        use crate::installer::InstalledApp;
        let app = |id: &str, name: &str| InstalledApp { id: id.into(), name: name.into(), installed_unix: 0, claimed: true, stopped: false, last_update: None, skipped_revision: None };
        let s = State { apps: vec![app("gone-from-catalog", "old"), app("other", "other")], ..State::default() };
        let serve = |id: &str| (id == "gone-from-catalog").then(|| crate::records::Serve { port: 17150, https: true, health_path: "/".into(), secrets: vec![], lan_access: false });
        let (r, skipped) = routes_checked(&s, &serve);
        assert!(skipped.is_empty());
        assert_eq!(r.len(), 1);
        assert_eq!((r[0].id.as_str(), r[0].port, r[0].https), ("gone-from-catalog", 17150, true));
    }

    #[test]
    fn paused_routes_are_left_out_until_resumed() {
        let paths = crate::settings::tests::temp_paths("route-pause");
        let sup = Supervisor::new(paths.clone());
        let all = vec![route("jellyfin", 17101, false), route("immich", 17102, false)];
        sup.pause_route("jellyfin");
        let paused: Vec<String> = sup.unpaused(all.clone()).into_iter().map(|r| r.id).collect();
        sup.resume_route("jellyfin");
        let resumed = sup.unpaused(all.clone());
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(paused, ["immich"]);
        assert_eq!(resumed, all);
    }

    /// A stopped app, or one konak-boot skipped (its folder is missing), cannot answer: its site and
    /// `.local` name are withdrawn (no 502 for LAN users) and come back once it starts.
    #[test]
    fn stopped_and_boot_skipped_apps_get_no_route_until_they_start() {
        use crate::installer::InstalledApp;
        let app = |id: &str, name: &str, stopped| InstalledApp { id: id.into(), name: name.into(), installed_unix: 0, claimed: true, stopped, last_update: None, skipped_revision: None };
        let s = State { apps: vec![app("jellyfin", "movies", false), app("nextcloud", "git", true)], ..State::default() };
        let r = routes(&s, &|id| catalog::get(id).map(crate::records::Serve::from));
        assert_eq!(r.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["jellyfin"]);
        let paths = crate::settings::tests::temp_paths("route-skipped");
        let sup = Supervisor::new(paths.clone());
        let all = vec![route("skip-test-a", 17101, false), route("skip-test-b", 17102, false)];
        let _one = crate::apps::tests::BOOT_SKIP_TEST.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::apps::note_boot_skipped(&["skip-test-a".to_string()]);
        let skipped: Vec<String> = sup.unpaused(all.clone()).into_iter().map(|r| r.id).collect();
        crate::apps::clear_boot_skipped("skip-test-a");
        let started = sup.unpaused(all.clone());
        let _ = std::fs::remove_dir_all(&paths.home);
        assert_eq!(skipped, ["skip-test-b"]);
        assert_eq!(started, all);
    }

    #[test]
    fn unclaimed_apps_get_no_route() {
        use crate::installer::InstalledApp;
        let app = |id: &str, name: &str, claimed| InstalledApp { id: id.into(), name: name.into(), installed_unix: 0, claimed, stopped: false, last_update: None, skipped_revision: None };
        let s = State { apps: vec![app("jellyfin", "movies", true), app("nextcloud", "git", false)], ..State::default() };
        let r = routes(&s, &|id| catalog::get(id).map(crate::records::Serve::from));
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].name, "movies");
    }

    #[test]
    fn a_duplicate_name_drops_only_the_later_route() {
        use crate::installer::InstalledApp;
        let app = |id: &str, name: &str| InstalledApp { id: id.into(), name: name.into(), installed_unix: 0, claimed: true, stopped: false, last_update: None, skipped_revision: None };
        let s = State { apps: vec![app("jellyfin", "media"), app("immich", "media"), app("vaultwarden", "konak"), app("nextcloud", "cloud")], ..State::default() };
        let (r, skipped) = routes_checked(&s, &|id| catalog::get(id).map(crate::records::Serve::from));
        assert_eq!(r.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["jellyfin", "nextcloud"]);
        assert_eq!(skipped, ["immich", "vaultwarden"]);
        let files = CaddyFiles { storage: Path::new("s"), site: Path::new("w"), ca: None };
        assert_eq!(caddyfile("10.0.0.2", &r, &files, WebPorts::STANDARD).matches("http://media.local:80").count(), 1);
    }

    /// A name that is not a valid label (only a hand-edited state.json can hold one) gets no route,
    /// so it never reaches the Caddyfile or the mDNS names; the other apps keep theirs.
    #[test]
    fn an_invalid_name_drops_only_its_route() {
        use crate::installer::InstalledApp;
        let app = |id: &str, name: &str| InstalledApp { id: id.into(), name: name.into(), installed_unix: 0, claimed: true, stopped: false, last_update: None, skipped_revision: None };
        let bad = "x {\n}\nimport /etc/passwd\nhttp://y";
        let s = State { apps: vec![app("jellyfin", bad), app("immich", "Photos"), app("nextcloud", "cloud")], ..State::default() };
        let (r, skipped) = routes_checked(&s, &|id| catalog::get(id).map(crate::records::Serve::from));
        assert_eq!(r.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["nextcloud"]);
        assert_eq!(skipped, ["jellyfin", "immich"]);
    }

    #[test]
    fn home_page_lists_apps_escaped() {
        let text = |k: &str| if k == "apps.jellyfin.name" { "Jelly<fin>".to_string() } else { k.to_string() };
        let page = home_page(&[route("jellyfin", 17101, false)], WebPorts::STANDARD, None, &text);
        assert!(page.contains("<a href=\"http://jellyfin.local\">Jelly&lt;fin&gt;</a>"));
        assert!(page.contains("/konak-root.crt"));
        assert!(home_page(&[], WebPorts::STANDARD, None, &text).contains("home.no_apps"));
    }

    fn lan_route(name: &str, port: u16) -> Route {
        Route { lan: true, ..route(name, port, false) }
    }

    /// The heartbeat the supervisor writes carries the dropped IP sites in the form
    /// `diag::read_heartbeat` reads.
    #[test]
    fn the_heartbeat_carries_the_dropped_ip_sites() {
        let beat = Heartbeat { last_tick_unix: 1, lan_ip: Some("10.0.0.2"), names: vec![], pids: Pids::default(), https_available: false, caddy_failures: 0, web_ports: WebPorts::STANDARD, port80_owner: None, lan_blocked: false, ip_sites_dropped: vec!["movies".into()] };
        let read: crate::diag::Heartbeat = serde_json::from_str(&serde_json::to_string(&beat).unwrap()).unwrap();
        assert_eq!(read.ip_sites_dropped, ["movies"]);
    }

    /// A claimed, running HTTP app with `lan_access` gets a site on `<LAN IP>:<its IP port>` (the app
    /// port + 100) that proxies to its app port on 127.0.0.1; an app without it, or an HTTPS app, gets none. The bare IP on the web
    /// port serves the home page, on the fallback port while Konak uses one.
    #[test]
    fn caddyfile_serves_lan_apps_and_the_home_page_by_ip() {
        let (storage, site, cert, key) = (PathBuf::from("s"), PathBuf::from(r"C:\K\site"), PathBuf::from("c"), PathBuf::from("k"));
        let files = CaddyFiles { storage: &storage, site: &site, ca: Some((&cert, &key)) };
        let routes = [lan_route("movies", 17101), route("cloud", 17102, false), Route { lan: true, ..route("vault", 17103, true) }];
        let c = caddyfile("192.168.1.5", &routes, &files, WebPorts::STANDARD);
        let proxy = |port: u16| format!("\treverse_proxy 127.0.0.1:{port} {{\n\t\theader_up X-Real-IP {{remote_host}}\n\t}}\n}}");
        assert!(c.contains(&format!("{} {{\n\tbind 192.168.1.5\n{}", crate::apps::lan_url("192.168.1.5", 17101), proxy(17101))), "{c}");
        assert!(c.contains("http://192.168.1.5:17201 {\n\tbind 192.168.1.5\n\treverse_proxy 127.0.0.1:17101 {"), "{c}");
        assert!(!c.contains("192.168.1.5:17101") && !c.contains("192.168.1.5:17202") && !c.contains("192.168.1.5:17203"), "{c}");
        assert!(c.contains("http://192.168.1.5:80 {\n\tbind 192.168.1.5\n\troot * \"C:/K/site\"\n\theader Cache-Control no-cache\n\tfile_server\n}"), "{c}");
        // Never on every address: each site binds the LAN IP.
        assert_eq!(c.matches("\tbind 192.168.1.5\n").count(), c.matches(" {\n\tbind").count());
        assert!(!c.contains("0.0.0.0"));
        assert_eq!(c.matches('{').count(), c.matches('}').count());

        let fb = caddyfile("192.168.1.5", &routes, &files, WebPorts::FALLBACKS[0]);
        assert!(fb.contains("http://192.168.1.5:18080 {\n\tbind 192.168.1.5\n\troot * \"C:/K/site\"\n\theader Cache-Control no-cache\n\tfile_server\n}"), "{fb}");
        assert!(fb.contains("http://192.168.1.5:17201 {\n\tbind 192.168.1.5\n"), "{fb}");
        assert!(!fb.contains("http://192.168.1.5:80 "), "{fb}");
    }

    /// Only a claimed, running app whose definition has `lan_access` and is not HTTPS is served by IP.
    #[test]
    fn routes_are_served_by_ip_only_with_lan_access_over_http() {
        use crate::installer::InstalledApp;
        let app = |id: &str, claimed, stopped| InstalledApp { id: id.into(), name: id.into(), installed_unix: 0, claimed, stopped, last_update: None, skipped_revision: None };
        let s = State { apps: vec![app("lan", true, false), app("plain", true, false), app("tls", true, false), app("unclaimed", false, false), app("stopped", true, true), app("old-port", true, false)], ..State::default() };
        let serve = |id: &str| {
            let (https, lan_access) = match id {
                "plain" => (false, false),
                "tls" => (true, true),
                _ => (false, true),
            };
            // A record from before the port block moved keeps its old port, and gets no IP site.
            let port = if id == "old-port" { 47150 } else { 17150 };
            Some(crate::records::Serve { port, https, health_path: "/".into(), secrets: vec![], lan_access })
        };
        let r = routes(&s, &serve);
        assert_eq!(r.iter().map(|r| (r.id.as_str(), r.lan)).collect::<Vec<_>>(), [("lan", true), ("plain", false), ("tls", false), ("old-port", false)]);
        // The definition's `lan_access` reaches the route through `Serve`.
        use crate::catalog::AppDefinition;
        let mut m = catalog::all().iter().find(|m| !m.https()).unwrap().clone();
        m.definition_mut().lan_access = false;
        assert!(!crate::records::Serve::from(&m).lan_access);
        m.definition_mut().lan_access = true;
        assert!(crate::records::Serve::from(&m).lan_access);
    }

    /// A child process that has already exited with an error, standing in for a Caddy that could not
    /// bind one of its addresses.
    fn exited_caddy() -> Option<Child> {
        let mut c = std::process::Command::new("cmd").args(["/c", "exit", "1"]).spawn().unwrap();
        let _ = c.wait();
        Some(c)
    }

    fn lan_config() -> (String, Vec<Route>, bool, WebPorts) {
        ("127.0.0.1".into(), vec![lan_route("movies", 17101), route("cloud", 17102, false)], false, WebPorts::STANDARD)
    }

    /// A Caddy that exits right after its start with IP sites in its config is started again at
    /// once without them, so one busy IP address never takes down the `.local` names and the home
    /// page; the drop is logged with the sites, and a new config tries them again.
    #[test]
    fn a_caddy_that_fails_with_ip_sites_starts_again_without_them() {
        let paths = crate::settings::tests::temp_paths("caddy-ip-sites");
        let sup = Supervisor::new(paths.clone());
        let mut p = Procs::default();
        sup.take_config(&mut p, lan_config());
        let first = std::fs::read_to_string(paths.caddyfile()).unwrap();
        let live_first = p.ip_sites_dropped();
        p.caddy = exited_caddy();
        p.caddy_started = Some(Instant::now());
        sup.keep_caddy(&mut p);
        let dropped_ids = p.ip_sites_dropped();
        let dropped = std::fs::read_to_string(paths.caddyfile()).unwrap();
        let page = std::fs::read_to_string(paths.site_dir().join("index.html")).unwrap();
        let (off, failures) = (p.ip_sites_off, p.caddy_failures);
        // It exits again without them: an ordinary failure, with the back-off; the sites stay off.
        p.caddy = exited_caddy();
        p.caddy_retry_at = None;
        sup.keep_caddy(&mut p);
        let (still_off, retry) = (p.ip_sites_off, p.caddy_retry_at.is_some());
        let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
        // A new config (apps, ports or LAN IP changed) tries them again.
        sup.take_config(&mut p, lan_config());
        let again = std::fs::read_to_string(paths.caddyfile()).unwrap();
        let live_again = p.ip_sites_dropped();
        let _ = std::fs::remove_dir_all(&paths.home);
        // The heartbeat names the dropped sites, so the panel and MCP hide their addresses.
        assert!(live_first.is_empty() && live_again.is_empty());
        assert_eq!(dropped_ids, ["movies"]);
        assert!(first.contains("http://127.0.0.1:17201 {"), "{first}");
        assert!(off && !dropped.contains("http://127.0.0.1:17201 {"), "{dropped}");
        assert!(dropped.contains("http://movies.local:80 {") && dropped.contains("http://cloud.local:80 {") && dropped.contains("http://127.0.0.1:80 {"), "{dropped}");
        assert!(!page.contains("127.0.0.1:17201"), "{page}");
        // Only the start that followed (no caddy.exe in a test home) counted as a failure.
        assert_eq!(failures, 1, "{log}");
        assert!(log.contains("without the IP sites") && log.contains("movies (http://127.0.0.1:17201)"), "{log}");
        assert!(still_off && retry, "{log}");
        assert_eq!(log.matches("without the IP sites").count(), 1, "{log}");
        assert!(!p.ip_sites_off && again.contains("http://127.0.0.1:17201 {"), "{again}");
    }

    /// Two ticks back to back (an app operation ticks right after another tick) check a Caddy that
    /// is still starting: when it then exits for a busy IP address, it still counts as an early exit
    /// and starts again without the IP sites at once, with no back-off first.
    #[test]
    fn a_check_right_after_the_start_does_not_count_as_a_run() {
        let paths = crate::settings::tests::temp_paths("caddy-back-to-back");
        let sup = Supervisor::new(paths.clone());
        let mut p = Procs::default();
        sup.take_config(&mut p, lan_config());
        p.caddy = Some(std::process::Command::new("cmd").args(["/c", "ping", "-n", "30", "127.0.0.1"]).stdout(std::process::Stdio::null()).spawn().unwrap());
        p.caddy_started = Some(Instant::now());
        sup.keep_caddy(&mut p);
        if let Some(c) = p.caddy.as_mut() {
            let _ = c.kill();
            let _ = c.wait();
        }
        sup.keep_caddy(&mut p);
        let (off, failures) = (p.ip_sites_off, p.caddy_failures);
        let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(off, "{log}");
        assert!(log.contains("without the IP sites"), "{log}");
        // Only the start that followed (no caddy.exe in a test home) counted as a failure.
        assert_eq!(failures, 1, "{log}");
    }

    /// A Caddy that ran (exited after `CADDY_EARLY`) is an ordinary failure: its IP sites
    /// stay, and it backs off as before. So does one without IP sites.
    #[test]
    fn a_caddy_that_ran_or_had_no_ip_sites_keeps_its_config() {
        let paths = crate::settings::tests::temp_paths("caddy-ran");
        let sup = Supervisor::new(paths.clone());
        let mut p = Procs::default();
        sup.take_config(&mut p, lan_config());
        // Started long enough ago that a regular check would have seen it run.
        p.caddy_started = Instant::now().checked_sub(CADDY_EARLY * 2);
        p.caddy = exited_caddy();
        sup.keep_caddy(&mut p);
        let ran = (p.ip_sites_off, std::fs::read_to_string(paths.caddyfile()).unwrap());
        let (ip, mut routes, https, ports) = lan_config();
        routes.retain(|r| !r.lan);
        sup.take_config(&mut p, (ip, routes, https, ports));
        p.caddy = exited_caddy();
        p.caddy_retry_at = None;
        sup.keep_caddy(&mut p);
        let no_sites = p.ip_sites_off;
        let log = std::fs::read_to_string(paths.install_log()).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&paths.home);
        assert!(!ran.0 && ran.1.contains("http://127.0.0.1:17201 {"), "{}", ran.1);
        assert!(!no_sites);
        assert!(!log.contains("without the IP sites"), "{log}");
    }

    /// The home page lists each app with its `.local` address and, when it has one, its IP address.
    #[test]
    fn home_page_lists_the_ip_address_where_there_is_one() {
        let routes = [lan_route("movies", 17101), route("cloud", 17102, false)];
        let page = home_page(&routes, WebPorts::STANDARD, Some("192.168.1.5"), &|k: &str| k.to_string());
        assert!(page.contains("<a href=\"http://movies.local\">"), "{page}");
        assert!(page.contains("<a href=\"http://192.168.1.5:17201\">http://192.168.1.5:17201</a>"), "{page}");
        assert!(page.contains("<a href=\"http://cloud.local\">"), "{page}");
        assert!(!page.contains(":17102"), "{page}");
        assert_eq!(page.matches("home.by_ip").count(), 1, "{page}");
        let no_ip = home_page(&routes, WebPorts::STANDARD, None, &|k: &str| k.to_string());
        assert!(!no_ip.contains("17101") && !no_ip.contains("home.by_ip"), "{no_ip}");
    }

    #[test]
    fn home_page_has_no_fingerprint_and_points_at_the_pc() {
        // Plain HTTP: a fingerprint here would come from the same attacker as the file.
        let page = home_page(&[], WebPorts::STANDARD, None, &|k: &str| k.to_string());
        assert!(!page.contains("fingerprint") && !page.contains("<code>"));
        assert!(page.contains("<p>home.cert_check</p>"));
    }
}
