//! Running Windows and WSL commands without flashing console windows.

use std::io::Write;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// A command that never opens a console window. `WSL_UTF8` makes wsl.exe print UTF-8 instead of UTF-16.
/// `WSLENV` is cleared: no Windows variable is forwarded into Konak's distro, whose scripts run as root.
/// A bare name of a Windows tool (`powershell.exe`, `wsl.exe`, `certutil.exe`...) runs from the System32
/// folder by its full path: Windows would look in Konak's own install folder first, which is per user and
/// so writable by any program the user runs.
pub fn hidden(program: &str) -> Command {
    #[cfg(test)]
    let program = &fake::program(program);
    let tool = (!program.contains(['\\', '/', ':'])).then(|| system_tool(program)).filter(|p| p.is_file());
    let mut cmd = match tool {
        Some(path) => Command::new(path),
        None => Command::new(program),
    };
    cmd.creation_flags(CREATE_NO_WINDOW).env("WSL_UTF8", "1").env_remove("WSLENV");
    cmd
}

/// Put before every script Konak runs in its distro (`script_input`, `writer_command`): once
/// systemd is PID 1, the script re-enters PID 1's mount namespace. A `wsl -d` session has its own
/// private one, made when the distro started, so a mount systemd makes later (the state store,
/// an app's drvfs units) is not seen there until the distro restarts. Before systemd runs (the
/// first setup steps) nothing changes. Fed through stdin (`bash -s`), bash reads a pipe one byte at
/// a time, so this whole `if` is consumed and the new bash reads the rest of the script; run with
/// `bash -c`, the same string is run again; run from a file, the file. Once only
/// (`KONAK_IN_PID1_NS`). KONAK_PROC only exists so the prelude can be tested outside the distro.
pub(crate) const PID1_NS_SH: &str = r#"if [ -z "${KONAK_IN_PID1_NS:-}" ] && [ "$(cat "${KONAK_PROC:-/proc}/1/comm" 2>/dev/null)" = systemd ] && [ "$(stat -Lc %i "${KONAK_PROC:-/proc}/self/ns/mnt" 2>/dev/null)" != "$(stat -Lc %i "${KONAK_PROC:-/proc}/1/ns/mnt" 2>/dev/null)" ]; then
  export KONAK_IN_PID1_NS=1
  if [ -n "${BASH_EXECUTION_STRING:-}" ]; then exec nsenter --target 1 --mount -- bash -c "$BASH_EXECUTION_STRING" "$0" "$@"; fi
  if [ -n "${BASH_SOURCE[0]:-}" ]; then exec nsenter --target 1 --mount -- bash "${BASH_SOURCE[0]}" "$@"; fi
  exec nsenter --target 1 --mount -- bash -s -- "$@"
fi
"#;

/// What `distro_script` and `distro_read` feed bash: `PID1_NS_SH`, then the script with LF endings.
fn script_input(script: &str) -> String {
    format!("{PID1_NS_SH}{}", script.replace("\r\n", "\n"))
}

/// The `bash -c` string `DistroWriter` runs: `PID1_NS_SH`, then `RUN_B64`.
pub(crate) fn writer_command() -> String {
    format!("{PID1_NS_SH}{RUN_B64}")
}

/// The System32 folder, as Windows reports it (`GetSystemDirectoryW`); `%SystemRoot%\\System32` if
/// it does not answer.
pub fn system_dir() -> PathBuf {
    let mut buf = [0u16; 260];
    // SAFETY: the buffer and its length in characters.
    let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n > 0 && n < buf.len() {
        return PathBuf::from(std::ffi::OsString::from_wide(&buf[..n]));
    }
    PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into())).join("System32")
}

/// The full path of the Windows tool `name` in `system_dir` (PowerShell has its own folder there).
pub fn system_tool(name: &str) -> PathBuf {
    let sys = system_dir();
    if name.eq_ignore_ascii_case("powershell.exe") {
        return sys.join(r"WindowsPowerShell\v1.0\powershell.exe");
    }
    sys.join(name)
}

pub struct Out {
    pub ok: bool,
    pub code: Option<i32>,
    pub text: String,
}

fn decode(bytes: &[u8]) -> String {
    // Some wsl.exe builds ignore WSL_UTF8 for their own messages and print UTF-16LE.
    String::from_utf8_lossy(bytes).replace('\0', "")
}

pub fn run(program: &str, args: &[&str]) -> Out {
    match hidden(program).args(args).output() {
        Ok(o) => Out {
            ok: o.status.success(),
            code: o.status.code(),
            text: format!("{}{}", decode(&o.stdout), decode(&o.stderr)),
        },
        Err(e) => Out { ok: false, code: None, text: format!("cannot start {program}: {e}") },
    }
}

/// wsl.exe's arguments for a command as root in `distro`, then `rest`. It starts at `/`: without
/// `--cd`, wsl.exe would translate Konak's Windows working folder into `/mnt/<drive>/...`, which the
/// distro does not mount (base.sh turns automount off).
pub fn distro_args<'a>(distro: &'a str, rest: &[&'a str]) -> Vec<&'a str> {
    let mut args = vec!["-d", distro, "-u", "root", "--cd", "/"];
    args.extend_from_slice(rest);
    args
}

/// Runs a bash script as root inside the distro, fed through stdin. `--exec` starts bash directly:
/// with `--`, wsl.exe joins the arguments into one line for the login shell, which re-parses them.
pub fn distro_script(distro: &str, script: &str, args: &[&str]) -> Out {
    script_run(distro, script, args, None)
}

/// How long a read-only status script may take (`distro_script_within`). They answer in a second or
/// two; a distro that has not answered by then is hung.
pub const STATUS_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);

/// `distro_script` for read-only status reads: when it has not ended after `limit`, wsl.exe and
/// whatever it started are killed and the read fails with `distro_not_responding`. A hung distro
/// (seen after a Windows boot) otherwise kept each call, its wsl.exe and its thread for good, and
/// the panel's polling piled them up. The process tree sits in a job of its own, so it also dies
/// with Konak.
pub fn distro_script_within(distro: &str, script: &str, args: &[&str], limit: std::time::Duration) -> Out {
    script_run(distro, script, args, Some(limit))
}

fn script_run(distro: &str, script: &str, args: &[&str], limit: Option<std::time::Duration>) -> Out {
    let input = script_input(script);
    #[cfg(test)]
    if let Some(out) = fake::distro_script(&input, args) {
        // As `decode` does with real output: no NUL survives.
        return Out { text: out.text.replace('\0', ""), ..out };
    }
    // A limited read also runs under `timeout` in the distro: killing wsl.exe ends only the Windows
    // side, while bash and podman run on in the utility VM. It ends a little before the Windows side.
    let secs = limit.map(|l| l.as_secs().saturating_sub(2).max(1).to_string());
    let exec: Vec<&str> = match &secs {
        Some(s) => vec!["--exec", "timeout", "-k", "5", s, "bash", "-s", "--"],
        None => vec!["--exec", "bash", "-s", "--"],
    };
    let mut full = distro_args(distro, &exec);
    full.extend_from_slice(args);
    let child = hidden("wsl.exe")
        .args(&full)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return Out { ok: false, code: None, text: format!("cannot start wsl.exe: {e}") },
    };
    let Some(limit) = limit else {
        feed(&mut child, &input);
        return collect(child.wait_with_output());
    };
    // Without a job the limit can still kill wsl.exe itself, just not what it started.
    let job = Job::new().ok().filter(|j| j.assign(&child).is_ok());
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    // stdin is fed inside the waiting thread, so the limit also covers a wsl.exe that never reads
    // it (a script larger than the pipe's buffer would block the write).
    std::thread::spawn(move || {
        feed(&mut child, &input);
        let _ = tx.send(collect(child.wait_with_output()));
    });
    match rx.recv_timeout(limit) {
        // The distro's `timeout` ended the script (124; 137 after its kill): it did not answer.
        Ok(out) if matches!(out.code, Some(124 | 137)) => Out { ok: false, code: out.code, text: "distro_not_responding".into() },
        Ok(out) => out,
        Err(_) => {
            // Closing the job kills the whole tree; the waiting thread then ends by itself.
            match job {
                Some(job) => drop(job),
                None => {
                    let _ = run("taskkill.exe", &["/F", "/T", "/PID", &pid.to_string()]);
                }
            }
            Out { ok: false, code: None, text: "distro_not_responding".into() }
        }
    }
}

/// Runs `cmd` (stdin closed) and returns its output, or `None` when it did not end within `limit`;
/// then it is killed with what it started.
pub fn output_within(cmd: &mut Command, limit: std::time::Duration) -> Option<std::io::Result<std::process::Output>> {
    let child = match cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn() {
        Ok(c) => c,
        Err(e) => return Some(Err(e)),
    };
    let job = Job::new().ok().filter(|j| j.assign(&child).is_ok());
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(limit) {
        Ok(out) => Some(out),
        Err(_) => {
            match job {
                Some(job) => drop(job),
                None => {
                    let _ = run("taskkill.exe", &["/F", "/T", "/PID", &pid.to_string()]);
                }
            }
            None
        }
    }
}

/// Feeds the script through stdin and closes it. Scripts are authored with LF endings;
/// `script_input` strips any CR git or an editor added.
fn feed(child: &mut Child, input: &str) {
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.as_bytes());
    }
}

/// A finished process's `Out`; a failure to start it is one too.
pub(crate) fn collect(output: std::io::Result<std::process::Output>) -> Out {
    match output {
        Ok(o) => Out {
            ok: o.status.success(),
            code: o.status.code(),
            text: format!("{}{}", decode(&o.stdout), decode(&o.stderr)),
        },
        Err(e) => Out { ok: false, code: None, text: e.to_string() },
    }
}

/// `distro_script`, but stdout is handed to `read` as it arrives (binary-safe: wsl.exe passes the
/// Linux process's stdout through unchanged), for streams too large to hold. stderr is collected
/// meanwhile. When `read` fails, the process is killed. A non-zero exit is an error carrying the
/// end of stderr, even when `read` succeeded (a stream cut short by a failing command).
pub fn distro_read<T>(distro: &str, script: &str, args: &[&str], read: impl FnOnce(&mut dyn std::io::Read) -> Result<T, String>) -> Result<T, String> {
    distro_read_coded(distro, script, args, read).map_err(|(_, e)| e)
}

/// `distro_read`, with the script's exit code next to the error (`None` when the script did not
/// end with a failing exit: `read` failed, or wsl.exe could not be run or waited for).
pub fn distro_read_coded<T>(distro: &str, script: &str, args: &[&str], read: impl FnOnce(&mut dyn std::io::Read) -> Result<T, String>) -> Result<T, (Option<i32>, String)> {
    use std::io::Read;
    let input = script_input(script);
    // The fake's text is the raw stdout; a failed run is an error with it.
    #[cfg(test)]
    if let Some(out) = fake::distro_script(&input, args) {
        let value = read(&mut out.text.as_bytes()).map_err(|e| (None, e))?;
        return if out.ok { Ok(value) } else { Err((out.code, format!("exit {:?}: {}", out.code, tail(&out.text, 4)))) };
    }
    let mut full = distro_args(distro, &["--exec", "bash", "-s", "--"]);
    full.extend_from_slice(args);
    let mut child = hidden("wsl.exe")
        .args(&full)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| (None, format!("cannot start wsl.exe: {e}")))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.as_bytes());
    }
    let mut stderr = child.stderr.take();
    let errors = std::thread::spawn(move || {
        let mut buf = vec![];
        if let Some(e) = stderr.as_mut() {
            let _ = e.read_to_end(&mut buf);
        }
        decode(&buf)
    });
    let mut stdout = child.stdout.take().ok_or((None, "no stdout".to_string()))?;
    let result = read(&mut stdout);
    if result.is_err() {
        let _ = child.kill();
    }
    drop(stdout);
    let status = child.wait().map_err(|e| (None, e.to_string()))?;
    let err_text = errors.join().unwrap_or_default();
    let value = result.map_err(|e| (None, e))?;
    if !status.success() {
        return Err((status.code(), format!("exit {:?}: {}", status.code(), tail(&err_text, 4))));
    }
    Ok(value)
}

/// Runs a base64-encoded script given as `$1`, with the arguments after it as `$1...`, so the
/// script's stdin stays free for data.
const RUN_B64: &str = r#"s=$(printf %s "$1" | base64 -d) || exit 2; shift; eval "$s""#;

/// A bash script run as root inside the distro whose stdin is fed by the caller through `Write`
/// (binary-safe), for streams too large to hold: the counterpart of `distro_read`. The script travels
/// as an argument, so it must not read stdin for anything but the data. stdout and stderr are
/// collected meanwhile. End it with `finish` (closes stdin, waits, fails on a non-zero exit) or
/// `abort` (kills it).
pub struct DistroWriter {
    child: Child,
    stdin: Option<std::process::ChildStdin>,
    output: Vec<std::thread::JoinHandle<String>>,
}

impl DistroWriter {
    pub fn start(distro: &str, script: &str, args: &[&str]) -> Result<Self, String> {
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(script.replace("\r\n", "\n"));
        let command = writer_command();
        let mut full = distro_args(distro, &["--exec", "bash", "-c", &command, "konak", &b64]);
        full.extend_from_slice(args);
        let mut child = hidden("wsl.exe")
            .args(&full)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot start wsl.exe: {e}"))?;
        let collect = |mut r: Box<dyn std::io::Read + Send>| {
            std::thread::spawn(move || {
                let mut buf = vec![];
                let _ = r.read_to_end(&mut buf);
                decode(&buf)
            })
        };
        let mut output = vec![];
        if let Some(o) = child.stdout.take() {
            output.push(collect(Box::new(o)));
        }
        if let Some(e) = child.stderr.take() {
            output.push(collect(Box::new(e)));
        }
        Ok(DistroWriter { stdin: child.stdin.take(), child, output })
    }

    fn wait(&mut self) -> (Option<std::process::ExitStatus>, String) {
        self.stdin = None;
        let status = self.child.wait().ok();
        let text = self.output.drain(..).map(|h| h.join().unwrap_or_default()).collect::<Vec<_>>().join("");
        (status, text)
    }

    /// Closes stdin and waits; the script's output, or an error with its last lines.
    pub fn finish(mut self) -> Result<String, String> {
        match self.wait() {
            (Some(s), text) if s.success() => Ok(text),
            (s, text) => Err(format!("exit {:?}: {}", s.and_then(|s| s.code()), tail(&text, 4))),
        }
    }

    /// Kills wsl.exe and returns the end of what the script printed (why a write may have failed).
    /// The script in the distro is not killed with it: it sees its stdin end (see `Drop`).
    pub fn abort(mut self) -> String {
        let _ = self.child.kill();
        tail(&self.wait().1, 4)
    }
}

impl Drop for DistroWriter {
    /// Dropped without `finish` or `abort` (an early return, a panic): wsl.exe is killed. That ends
    /// only the Windows side; the script in the distro sees its stdin end as if the stream were
    /// complete. So a writer script must check what it got before anything takes effect: today's
    /// one (app-restore.sh) unpacks with tar into a staging subvolume, which refuses a truncated
    /// archive, and activation is a separate command run only after `finish` returned Ok.
    fn drop(&mut self) {
        if !self.output.is_empty() {
            let _ = self.child.kill();
            self.wait();
        }
    }
}

impl std::io::Write for DistroWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.stdin.as_mut().ok_or_else(|| std::io::Error::from(std::io::ErrorKind::BrokenPipe))?.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.stdin.as_mut().map_or(Ok(()), |s| s.flush())
    }
}

/// A Windows job object that kills every process in it when its last handle closes.
pub struct Job(HANDLE);

// SAFETY: a job handle may be used and closed from any thread.
unsafe impl Send for Job {}
unsafe impl Sync for Job {}

impl Job {
    pub fn new() -> std::io::Result<Job> {
        // SAFETY: plain Win32 calls; the handle is owned by `Job` and closed in Drop, and the info
        // struct is passed with its own size.
        unsafe {
            let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if h.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            let job = Job(h);
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let size = std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32;
            if SetInformationJobObject(h, JobObjectExtendedLimitInformation, (&raw const info).cast(), size) == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(job)
        }
    }

    pub fn assign(&self, child: &Child) -> std::io::Result<()> {
        // SAFETY: both handles are valid for the duration of the call.
        if unsafe { AssignProcessToJobObject(self.0, child.as_raw_handle()) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: the handle came from CreateJobObjectW and is closed once.
        unsafe { CloseHandle(self.0) };
    }
}

/// The app's job, held until the process exits. Windows closes the handle however konak.exe ends
/// (Quit, a crash, Task Manager, the installer), which kills caddy, mdns-responder and the
/// keepalive with it, so none of them can outlive the app and keep port 80 or a file locked.
fn app_job() -> Option<&'static Job> {
    static JOB: OnceLock<Option<Job>> = OnceLock::new();
    JOB.get_or_init(|| Job::new().ok()).as_ref()
}

/// A long-running child, placed in the app's job (see `app_job`).
pub fn spawn_hidden(program: &str, args: &[&str], log: Option<&std::path::Path>) -> std::io::Result<Child> {
    let mut cmd = hidden(program);
    cmd.args(args).stdin(Stdio::null());
    match log.and_then(|p| std::fs::OpenOptions::new().create(true).append(true).open(p).ok()) {
        Some(f) => {
            let f2 = f.try_clone()?;
            cmd.stdout(f).stderr(f2);
        }
        None => {
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
        }
    }
    let child = cmd.spawn()?;
    if let Some(job) = app_job() {
        // Without the job the child still runs; it just would not die with the app.
        let _ = job.assign(&child);
    }
    Ok(child)
}

/// Unit tests never start wsl.exe: `hidden` gives a program that does not exist instead (so every
/// distro call fails as with a missing distro), unless `KONAK_TEST_DISTRO` names a throwaway distro
/// for the ignored live tests. A test can answer `distro_script` calls itself (`fake::distro`).
#[cfg(test)]
pub(crate) mod fake {
    use super::Out;
    use std::cell::RefCell;

    type Runner = Box<dyn Fn(&str, &[&str]) -> Out>;

    thread_local! {
        static RUNNER: RefCell<Option<Runner>> = RefCell::new(None);
        static WSL: RefCell<Option<String>> = const { RefCell::new(None) };
    }

    pub(super) fn program(program: &str) -> String {
        let wsl = program.eq_ignore_ascii_case("wsl.exe") || program.to_ascii_lowercase().ends_with(r"\wsl.exe");
        if !wsl || std::env::var_os("KONAK_TEST_DISTRO").is_some() {
            return program.to_string();
        }
        WSL.with(|w| w.borrow().clone()).unwrap_or_else(|| "konak-unit-tests-never-start-wsl.exe".into())
    }

    /// A wsl.exe stand-in that never answers in time: a batch file whose child (ping) runs for a
    /// minute, so a kill must reach the whole process tree, not only cmd.exe. Use it with
    /// `wsl_program`.
    pub(crate) fn hanging_wsl(tag: &str) -> String {
        let dir = std::env::temp_dir().join(format!("konak-hang-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hang.cmd");
        std::fs::write(&path, format!("@ping -n 61 {} >nul\r\n", hang_address(tag))).unwrap();
        path.to_string_lossy().into_owned()
    }

    /// The loopback address the stand-in of `tag` pings: its own per test run and tag, so a test
    /// counting what is left of its stand-in does not see another test's (or another run's).
    pub(crate) fn hang_address(tag: &str) -> String {
        let t = tag.bytes().map(u32::from).sum::<u32>() % 200 + 1;
        format!("127.{}.{t}.1", std::process::id() % 200 + 1)
    }

    /// Runs `program` instead of wsl.exe on this thread until the guard drops.
    pub(crate) fn wsl_program(program: &str) -> WslGuard {
        WSL.with(|w| *w.borrow_mut() = Some(program.to_string()));
        WslGuard
    }

    pub(crate) struct WslGuard;

    impl Drop for WslGuard {
        fn drop(&mut self) {
            WSL.with(|w| *w.borrow_mut() = None);
        }
    }

    /// `input` is what bash would be fed: every distro script must start with the namespace
    /// prelude; the runner gets the script after it.
    pub(super) fn distro_script(input: &str, args: &[&str]) -> Option<Out> {
        RUNNER.with(|r| {
            r.borrow().as_ref().map(|f| {
                let script = input.strip_prefix(super::PID1_NS_SH).expect("a distro script runs without the PID 1 namespace prelude");
                f(script, args)
            })
        })
    }

    /// Ends the fake when dropped.
    pub(crate) struct Guard;

    impl Drop for Guard {
        fn drop(&mut self) {
            RUNNER.with(|r| *r.borrow_mut() = None);
        }
    }

    /// `distro_script` and `distro_read` calls on this thread are answered by `f` (script, args)
    /// until the guard drops; for `distro_read` the text is the raw stdout.
    pub(crate) fn distro(f: impl Fn(&str, &[&str]) -> Out + 'static) -> Guard {
        RUNNER.with(|r| *r.borrow_mut() = Some(Box::new(f)));
        Guard
    }
}

/// `s` as a PowerShell single-quoted string literal. Windows PowerShell reads U+2018, U+2019,
/// U+201A and U+201B as single quotes too, so each of them is doubled like `'`: a path such as
/// `C:\Users\O’Brien` stays one string.
pub fn ps_quote(s: &str) -> String {
    let mut q = String::with_capacity(s.len() + 2);
    q.push('\'');
    for c in s.chars() {
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}') {
            q.push(c);
        }
        q.push(c);
    }
    q.push('\'');
    q
}

/// Last few lines of command output, for error messages.
pub fn tail(text: &str, lines: usize) -> String {
    let v: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    v[v.len().saturating_sub(lines)..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    use fake::hanging_wsl;

    /// A hung distro (wsl.exe never returns, as seen after a Windows boot) must not hold the
    /// panel's read-only calls forever: each would keep a wsl.exe and a blocking thread, and the
    /// panel's polling piled up hundreds of them.
    #[test]
    fn a_hung_distro_read_ends_at_its_limit() {
        let hang = hanging_wsl("read");
        let started = std::time::Instant::now();
        let out = std::thread::spawn(move || {
            let _wsl = fake::wsl_program(&hang);
            distro_script_within("konak", "echo hi", &[], std::time::Duration::from_secs(2))
        });
        while !out.is_finished() && started.elapsed() < std::time::Duration::from_secs(10) {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert!(out.is_finished(), "the call still runs after {:?}", started.elapsed());
        let out = out.join().unwrap();
        assert_eq!((out.ok, out.text.as_str()), (false, "distro_not_responding"));
        // The whole tree went, not only cmd.exe: no ping of the stand-in is left. A job's kill ends
        // its processes a moment later, so the count is given a few seconds to reach 0.
        let deadline = Instant::now() + Duration::from_secs(5);
        let left = loop {
            let left = run("powershell.exe", &["-NoProfile", "-Command", &format!("@(Get-CimInstance Win32_Process -Filter \"Name='PING.EXE' and CommandLine like '%-n 61 {}%'\").Count", fake::hang_address("read"))]);
            if left.text.trim() == "0" || Instant::now() > deadline {
                break left;
            }
            std::thread::sleep(Duration::from_millis(200));
        };
        assert_eq!(left.text.trim(), "0", "{}", left.text);
    }

    /// A script larger than the pipe's buffer, fed to a wsl.exe that never reads it, still ends at
    /// the limit: the limit counts from before stdin is written.
    #[test]
    fn a_large_script_to_a_hung_distro_ends_at_its_limit() {
        let hang = hanging_wsl("large");
        let started = Instant::now();
        let out = std::thread::spawn(move || {
            let _wsl = fake::wsl_program(&hang);
            let script = format!("# {}\necho hi\n", "x".repeat(4 << 20));
            distro_script_within("konak", &script, &[], Duration::from_secs(2))
        });
        while !out.is_finished() && started.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(out.is_finished(), "the call still runs after {:?}", started.elapsed());
        assert_eq!(out.join().unwrap().text, "distro_not_responding");
    }

    /// A status read also runs under `timeout` inside the distro, so the Linux side ends with the
    /// Windows side (killing wsl.exe does not reach the processes it started in the utility VM).
    /// Other scripts run as before.
    #[test]
    fn a_status_read_is_limited_inside_the_distro_too() {
        let dir = std::env::temp_dir().join(format!("konak-args-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("args.cmd");
        std::fs::write(&path, "@echo %*\r\n").unwrap();
        let _wsl = fake::wsl_program(&path.to_string_lossy());
        let limited = distro_script_within("konak", "echo hi", &["a"], Duration::from_secs(20));
        assert!(limited.text.contains("--exec timeout -k 5 18 bash -s -- a"), "{}", limited.text);
        let open = distro_script("konak", "echo hi", &["a"]);
        assert!(open.text.contains("--cd / --exec bash -s -- a"), "{}", open.text);
    }

    /// A read that answers in time is unchanged by the limit.
    #[test]
    fn a_distro_read_within_its_limit_keeps_its_output() {
        let dir = std::env::temp_dir().join(format!("konak-quick-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("quick.cmd");
        std::fs::write(&path, "@echo answered\r\n").unwrap();
        let _wsl = fake::wsl_program(&path.to_string_lossy());
        let out = distro_script_within("konak", "echo hi", &[], std::time::Duration::from_secs(20));
        assert!(out.ok && out.text.contains("answered"), "{}", out.text);
        // The distro's own `timeout` ended the script (exit 124, or 137 after its kill): not answering.
        for code in [124, 137] {
            let path = dir.join(format!("timeout{code}.cmd"));
            std::fs::write(&path, format!("@echo partial\r\n@exit /b {code}\r\n")).unwrap();
            let _wsl = fake::wsl_program(&path.to_string_lossy());
            let out = distro_script_within("konak", "echo hi", &[], std::time::Duration::from_secs(20));
            assert_eq!((out.ok, out.text.as_str()), (false, "distro_not_responding"), "exit {code}");
        }
    }

    /// Every command Konak runs in its distro starts at `/`: wsl.exe never translates Konak's
    /// Windows working folder into a `/mnt/<drive>` path, which the distro does not mount
    /// (base.sh turns automount off).
    #[test]
    fn distro_commands_start_at_the_root_folder() {
        assert_eq!(distro_args("konak", &["--exec", "bash"]), ["-d", "konak", "-u", "root", "--cd", "/", "--exec", "bash"]);
    }

    /// Windows variables a user (or another program) listed in WSLENV would reach Konak's root
    /// scripts in the distro (a PATH, an LD_PRELOAD): no command Konak starts forwards any.
    #[test]
    fn no_windows_variable_is_forwarded_into_the_distro() {
        let cmd = hidden("wsl.exe");
        assert!(cmd.get_envs().any(|(k, v)| k == "WSLENV" && v.is_none()), "WSLENV is cleared");
    }
    use std::time::{Duration, Instant};

    #[test]
    fn children_die_when_the_job_handle_closes() {
        let job = Job::new().unwrap();
        let mut child = hidden("ping.exe").args(["-n", "30", "127.0.0.1"]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        job.assign(&child).unwrap();
        assert!(child.try_wait().unwrap().is_none(), "ping runs for about 30 s");
        drop(job);
        let deadline = Instant::now() + Duration::from_secs(5);
        let exited = loop {
            if child.try_wait().unwrap().is_some() {
                break true;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                break false;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        assert!(exited, "the child outlived its job");
    }

    /// Every way Konak runs a script in its distro starts with the PID 1 namespace prelude: what
    /// `distro_script` and `distro_read` feed bash (the fake runner also refuses a script without
    /// it), and `DistroWriter`'s `bash -c` string. `spawn_hidden` and `run` start no distro script
    /// (the keepalive's `sleep`, `systemctl is-system-running`, wsl.exe's own verbs).
    #[test]
    fn every_distro_script_enters_pid1_namespace() {
        assert!(script_input("echo x\r\n").starts_with(PID1_NS_SH) && script_input("echo x\r\n").ends_with("echo x\n"));
        assert!(writer_command().starts_with(PID1_NS_SH) && writer_command().ends_with(RUN_B64));
        let seen = std::rc::Rc::new(std::cell::RefCell::new(vec![]));
        let log = seen.clone();
        let guard = fake::distro(move |script, _| {
            log.borrow_mut().push(script.to_string());
            Out { ok: true, code: Some(0), text: String::new() }
        });
        let _ = distro_script("konak-nonexistent", "echo a\n", &[]);
        let _ = distro_read("konak-nonexistent", "echo b\n", &[], |_| Ok(()));
        drop(guard);
        assert_eq!(*seen.borrow(), ["echo a\n", "echo b\n"], "the runner gets the script after the prelude");
    }

    /// System tools run by absolute path from the System32 folder, never from Konak's own install
    /// folder (per user, so writable by any program the user runs) or from the PATH.
    #[test]
    fn system_tools_run_from_system32() {
        let sys = std::path::PathBuf::from(std::env::var("SystemRoot").unwrap()).join("System32");
        let program = |p: &str| hidden(p).get_program().to_string_lossy().to_lowercase();
        let lower = |p: std::path::PathBuf| p.to_string_lossy().to_lowercase();
        for tool in ["whoami.exe", "icacls.exe", "certutil.exe", "reg.exe", "taskkill.exe", "ping.exe", "cmd.exe"] {
            assert_eq!(program(tool), lower(sys.join(tool)));
        }
        assert_eq!(program("powershell.exe"), lower(sys.join(r"WindowsPowerShell\v1.0\powershell.exe")));
        assert_eq!(program(r"C:\Konak\bin\caddy.exe"), r"c:\konak\bin\caddy.exe", "a full path stays as it is");
        assert_eq!(program("konak-no-such-tool.exe"), "konak-no-such-tool.exe", "not a system tool: left to Windows");
    }

    /// Windows PowerShell ends a single-quoted string at U+2018, U+2019, U+201A and U+201B as well as
    /// at `'`: a user name such as `O’Brien` must not cut a path short.
    #[test]
    fn ps_quote_doubles_every_quote_powershell_reads() {
        assert_eq!(ps_quote("O\u{2019}Brien's"), "'O\u{2019}\u{2019}Brien''s'");
        assert_eq!(ps_quote("\u{2018}\u{201a}\u{201b}"), "'\u{2018}\u{2018}\u{201a}\u{201a}\u{201b}\u{201b}'");
        assert_eq!(ps_quote(r"C:\plain"), r"'C:\plain'");
    }

    /// The same, through a real (unelevated, read-only) PowerShell: the string comes back intact.
    #[test]
    fn ps_quote_round_trips_through_powershell() {
        let s = "C:\\Users\\O\u{2019}Brien\\x';\u{2018}$(whoami)\u{201a}\u{201b}\"`";
        let out = run("powershell.exe", &["-NoProfile", "-NonInteractive", "-Command", &format!("[string]::Join(',', [int[]][char[]]{})", ps_quote(s))]);
        let want: Vec<String> = s.chars().map(|c| (c as u32).to_string()).collect();
        assert_eq!(out.text.trim(), want.join(","), "{}", out.text);
    }

    /// Unit tests cannot start wsl.exe: a distro call fails as with a missing distro.
    #[test]
    fn unit_tests_never_start_wsl() {
        if std::env::var_os("KONAK_TEST_DISTRO").is_some() {
            return;
        }
        let out = distro_script("konak", "echo hi", &[]);
        assert!(!out.ok && out.text.starts_with("cannot start wsl.exe"), "{}", out.text);
        assert!(run("wsl.exe", &["--version"]).text.starts_with("cannot start wsl.exe"));
        assert!(hidden(r"C:\Windows\System32\wsl.exe").output().is_err());
        assert!(distro_read("konak", "true", &[], |_| Ok(())).is_err());
        assert!(DistroWriter::start("konak", "true", &[]).is_err());
        let _fake = fake::distro(|_, args| Out { ok: true, code: Some(0), text: args.join(" ") });
        assert_eq!(distro_script("konak", "x", &["a", "b"]).text, "a b");
    }

    /// Needs a throwaway distro: `KONAK_TEST_DISTRO=konak-<name> cargo test distro_script -- --ignored`.
    #[test]
    #[ignore]
    fn distro_script_passes_arguments_verbatim() {
        let distro = std::env::var("KONAK_TEST_DISTRO").expect("set KONAK_TEST_DISTRO");
        assert!(distro.starts_with("konak-"), "only Konak's own distros");
        let args = ["a b", "$(echo INJECTED)", "x;echo SEMI", "/p?q=1&r", "'\"", "-"];
        let out = super::distro_script(&distro, "for a in \"$@\"; do printf '[%s]\\n' \"$a\"; done\n", &args);
        let want: String = args.iter().map(|a| format!("[{a}]\n")).collect();
        assert!(out.ok, "{}", out.text);
        assert_eq!(out.text, want);
    }
}
