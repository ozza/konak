//! The one MCP write request waiting for the user's answer in the Konak window.
//!
//! The pipe handler opens a request and gets a receiver. The only sender lives inside the pending
//! entry, and the only code that sends on it is `Slot::answer`, which the `mcp_answer` command
//! calls with the id the window was shown. So a pipe request turns into an operation only when the
//! user answered that exact id with `approve = true`; every other path ends as a denial.
//!
//! `handle` is the whole decision for one pipe request (validate, busy, open the slot, wait for the
//! answer, validate again, run), with what it needs from the running Konak behind `Host`, so the
//! tests can check that nothing runs without that approval.

use crate::pipe::{Action, Op, Outcome, Reply, Request, UpdatePlan};
use serde::Serialize;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// How long a request waits for an answer before it counts as denied.
pub const ANSWER_TIMEOUT_S: u64 = 300;

/// After a denial (the user's, the timeout's or hiding the window), the same request is refused
/// without a dialog for this long, so an agent cannot wear the person down by asking again.
pub const COOLDOWN_S: u64 = 120;

/// `Slot::open`'s error for a request inside the cooldown.
pub const DECLINED_RECENTLY: &str = "declined_recently";

/// After this many denials (of any requests) within `PAUSE_S`, every request is denied without a
/// dialog for `PAUSE_S`: the cooldown alone holds only for identical requests, so an agent that
/// varies its request (a new name, another app) could otherwise open a dialog, take the focus and
/// notify after every Deny.
pub const PAUSE_AFTER_DENIALS: usize = 3;
pub const PAUSE_S: u64 = 600;

/// `Slot::open`'s error while requests are paused.
pub const PAUSED: &str = "declined_too_often";

/// What the window shows, sent as the `mcp-confirm` event and returned by `mcp_pending`.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Payload {
    pub id: String,
    /// File name of the program on the other end of the pipe, when it could be read.
    pub requester: Option<String>,
    pub op: &'static str,
    /// Catalog id; empty for a backup.
    pub app: String,
    /// Rename target.
    pub name: Option<String>,
    pub delete_data: bool,
    /// Update: from and to, each step with its breaking and security flags, and the downtime.
    pub update: Option<UpdatePlan>,
    /// Update: the disk space it needs (two copies of the app), when it could be measured.
    pub disk_bytes: Option<u64>,
    /// Backup: exactly what the run holds, and its estimate.
    pub backup: Option<BackupChoice>,
    pub expires_unix: u64,
}

/// What a backup an MCP agent asks for holds, as the dialog lists it.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct BackupChoice {
    /// Resolved: the installed apps this run backs up (all of them when the choice names none).
    pub apps: Vec<String>,
    /// The libraries whose folder is copied (`catalog::LIBRARIES`).
    pub libraries: Vec<String>,
    /// The apps of `apps` whose own files are copied.
    pub content: Vec<String>,
    /// What the chosen user files add now (`backup::estimate_bytes`); `None` when not measured.
    pub estimate_bytes: Option<u64>,
    /// The backup settings' choice, not one made for this run.
    pub from_settings: bool,
}

struct Pending {
    payload: Payload,
    answer: Sender<bool>,
}

/// What makes two requests the same for the cooldown.
#[derive(Clone, Debug, PartialEq)]
struct Key {
    op: &'static str,
    app: String,
    name: Option<String>,
    delete_data: bool,
    /// An update's target revision.
    to: Option<u32>,
    /// A backup's apps, libraries and app files (not its estimate).
    backup: Option<[Vec<String>; 3]>,
}

impl Key {
    fn of(p: &Payload) -> Self {
        let backup = p.backup.as_ref().map(|b| [b.apps.clone(), b.libraries.clone(), b.content.clone()]);
        Key { op: p.op, app: p.app.clone(), name: p.name.clone(), delete_data: p.delete_data, to: p.update.as_ref().map(|u| u.to), backup }
    }
}

/// The slot, also after a thread panicked while holding it: its data stays valid (every change is
/// one assignment), and the window's close handler must never panic the event loop.
pub fn lock(slot: &Mutex<Slot>) -> std::sync::MutexGuard<'_, Slot> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
pub struct Slot {
    pending: Option<Pending>,
    /// Denied requests and when, kept for `COOLDOWN_S`.
    declined: Vec<(Key, u64)>,
    /// When the recent denials happened, kept for `PAUSE_S`.
    denials: Vec<u64>,
    /// Every request is denied without a dialog until then.
    paused_until: Option<u64>,
    /// A pause began and the window has not been told yet (`take_pause_notice`).
    pause_notice: Option<u64>,
}

/// 128 random bits from the OS generator, hex encoded.
pub fn new_id() -> Result<String, String> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(|e| format!("no random source: {e}"))?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

impl Slot {
    /// Opens a request. `DECLINED_RECENTLY` when the same request was denied less than
    /// `COOLDOWN_S` ago; `busy` while another one awaits an answer. An entry left past its expiry
    /// (its handler is gone) is dropped, which reads as a denial on its receiver.
    pub fn open(&mut self, payload: Payload, now: u64) -> Result<Receiver<bool>, String> {
        self.check(&payload, now)?;
        let (answer, rx) = channel();
        self.pending = Some(Pending { payload, answer });
        Ok(rx)
    }

    /// What `open` would refuse `payload` with now (the pause, the cooldown, another pending
    /// request), without opening it: `handle` asks before it measures a dialog's sizes, so a refused
    /// request costs no folder walk.
    pub fn check(&mut self, payload: &Payload, now: u64) -> Result<(), String> {
        self.declined.retain(|(_, at)| now.saturating_sub(*at) < COOLDOWN_S);
        if self.paused_until.is_some_and(|until| now < until) {
            return Err(PAUSED.into());
        }
        let key = Key::of(payload);
        if self.declined.iter().any(|(k, _)| *k == key) {
            return Err(DECLINED_RECENTLY.into());
        }
        if self.pending.as_ref().is_some_and(|p| now <= p.payload.expires_unix) {
            return Err("busy".into());
        }
        Ok(())
    }

    /// The request awaiting an answer, if it has not expired.
    pub fn current(&self, now: u64) -> Option<Payload> {
        self.pending.as_ref().map(|p| p.payload.clone()).filter(|p| now <= p.expires_unix)
    }

    /// The user's answer, with the breaking update steps the person `ticked`. Accepted only for the
    /// current, unexpired id; anything else is an error and changes nothing. The answer is sent while the caller holds the slot's lock, so a handler that
    /// fails to `withdraw` finds it already in its receiver.
    pub fn answer(&mut self, id: &str, approve: bool, ticked: &[u32], now: u64) -> Result<(), String> {
        match &self.pending {
            Some(p) if p.payload.id == id && now <= p.payload.expires_unix => {}
            Some(p) if p.payload.id == id => return Err("expired".into()),
            _ => return Err("no_such_request".into()),
        }
        let p = self.pending.take().expect("checked above");
        // The panel lets an update be approved only with every breaking step ticked; an approval
        // without them (a panel fault) is taken as a denial.
        let unticked = approve && p.payload.update.as_ref().is_some_and(|u| u.steps.iter().any(|s| s.breaking && !ticked.contains(&s.to)));
        let approve = approve && !unticked;
        if !approve {
            self.denied(Key::of(&p.payload), now);
        }
        // The handler may have stopped listening (client gone); then nothing runs either way.
        let _ = p.answer.send(approve);
        if unticked {
            return Err("breaking_not_ticked".into());
        }
        Ok(())
    }

    /// Denies the pending request, whatever its id, as if the user had clicked Deny: the window
    /// was hidden, so nobody can see the dialog any more. True when there was one.
    pub fn deny_current(&mut self, now: u64) -> bool {
        let Some(p) = self.pending.take() else { return false };
        self.denied(Key::of(&p.payload), now);
        let _ = p.answer.send(false);
        true
    }

    /// Withdraws a request on timeout (`timed_out`, a denial) or when the client left, which counts
    /// toward the pause but starts no cooldown. True when it was still pending; false when an answer
    /// already took it (the answer is then in the receiver).
    pub fn withdraw(&mut self, id: &str, now: u64, timed_out: bool) -> bool {
        match self.pending.take() {
            Some(p) if p.payload.id == id => {
                if timed_out {
                    self.denied(Key::of(&p.payload), now);
                } else {
                    self.count_toward_pause(now);
                }
                true
            }
            other => {
                self.pending = other;
                false
            }
        }
    }

    /// Drops request `id` when its handler failed (a panic in Konak): neither a cooldown nor a step
    /// toward the pause, since the client did nothing wrong, and a pause begun here could not tell
    /// the window.
    pub fn abandon(&mut self, id: &str) {
        if self.pending.as_ref().is_some_and(|p| p.payload.id == id) {
            self.pending = None;
        }
    }
}

impl Slot {
    /// A request was denied (by the user, the timeout or hiding the window): its cooldown starts,
    /// and the `PAUSE_AFTER_DENIALS`th denial within `PAUSE_S` pauses every request for `PAUSE_S`.
    fn denied(&mut self, key: Key, now: u64) {
        self.declined.push((key, now));
        self.count_toward_pause(now);
    }

    fn count_toward_pause(&mut self, now: u64) {
        self.denials.retain(|at| now.saturating_sub(*at) < PAUSE_S);
        self.denials.push(now);
        if self.denials.len() >= PAUSE_AFTER_DENIALS {
            self.denials.clear();
            self.paused_until = Some(now + PAUSE_S);
            self.pause_notice = Some(now + PAUSE_S);
        }
    }

    /// The end of a pause that began since the last call, once: the window shows one notice.
    pub fn take_pause_notice(&mut self) -> Option<u64> {
        self.pause_notice.take()
    }
}

/// What `handle` needs from the running Konak: `lib.rs` implements it over the app handle and the
/// pipe connection.
pub trait Host {
    /// The saved state, checked against `req` (`pipe::validate`).
    fn validate(&self, req: &Request) -> Result<Action, String>;
    /// Why `action` cannot start now (an operation on its app in progress; for a backup, a backup,
    /// restore or update running), or `None`.
    fn busy(&self, action: &Action) -> Option<String>;
    fn slot(&self) -> &Mutex<Slot>;
    /// Wall-clock seconds, as the slot counts them.
    fn now(&self) -> u64;
    /// False once the client has hung up.
    fn connected(&self) -> bool;
    /// The request has its dialog: log it and show it.
    fn shown(&self, payload: &Payload);
    /// The request ended without approval.
    fn closed(&self, id: &str);
    /// Requests are denied without a dialog until `until_unix` (`PAUSE_S`): tell the person once.
    fn paused(&self, until_unix: u64);
    /// The user approved the request; it is checked again before it runs.
    fn approved(&self, payload: &Payload);
    /// Runs the approved, re-checked action and waits for its result.
    fn run(&self, action: &Action) -> Reply;
    /// The disk space an update of app `id` needs, for its dialog; `None` when it cannot be measured.
    fn disk_bytes(&self, id: &str) -> Option<u64>;
    /// What a backup of `choice` adds in user files, for its dialog; `None` when it cannot be measured.
    fn backup_estimate(&self, choice: &BackupChoice) -> Option<u64>;
}

fn reply(outcome: Outcome, error: impl Into<String>) -> Reply {
    Reply::new(outcome, Some(error.into()))
}

/// Drops request `id` if the handler unwinds while it waits, so a panic in the host does not
/// leave the slot taken until the request expires (`Slot::abandon`: it counts toward nothing).
struct WithdrawOnUnwind<'a, H: Host>(&'a H, &'a str);

impl<H: Host> Drop for WithdrawOnUnwind<'_, H> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.slot().lock().unwrap_or_else(PoisonError::into_inner).abandon(self.1);
        }
    }
}

/// One parsed pipe request: validate it, ask the user, and run it only if they approved this exact
/// request and it is still the same request now. `requester` is the client program's path, for the
/// dialog; `answer_within` is how long the user has to answer. Also returns the confirmation id once
/// the request got one.
pub fn handle(host: &impl Host, req: &Request, requester: Option<&str>, answer_within: Duration) -> (Reply, Option<String>) {
    use Outcome::{Busy, Denied, Failed, Invalid};
    let action = match host.validate(req) {
        Ok(a) => a,
        Err(e) => return (reply(Invalid, e), None),
    };
    if let Some(why) = host.busy(&action) {
        return (reply(Busy, why), None);
    }
    let id = match new_id() {
        Ok(id) => id,
        Err(e) => return (reply(Failed, e), None),
    };
    let mut payload = Payload {
        id: id.clone(),
        requester: requester.and_then(|p| std::path::Path::new(p).file_name()).map(|f| f.to_string_lossy().into_owned()),
        op: action.op.as_str(),
        app: action.id.clone(),
        name: action.name.clone(),
        delete_data: action.delete_data,
        update: action.update.clone(),
        disk_bytes: None,
        backup: action.backup.clone(),
        expires_unix: 0,
    };
    // Sizes are measured only for a request the slot would open (a backup's walks its folders), before
    // the clock starts and with the slot's lock let go: the walk may take a while.
    let checked = lock(host.slot()).check(&payload, host.now());
    let opened = checked.and_then(|()| {
        payload.disk_bytes = action.update.as_ref().and_then(|_| host.disk_bytes(&action.id));
        payload.backup = action.backup.as_ref().map(|b| BackupChoice { estimate_bytes: host.backup_estimate(b), ..b.clone() });
        let now = host.now();
        payload.expires_unix = now + ANSWER_TIMEOUT_S;
        lock(host.slot()).open(payload.clone(), now)
    });
    let answer = match opened {
        Ok(rx) => rx,
        Err(e) if e == PAUSED => {
            let msg = format!(
                "{PAUSE_AFTER_DENIALS} requests ended without approval within {} minutes (declined, unanswered, or the client hung up), so Konak declines every request without asking for {} minutes; nothing was changed. Ask them before trying again",
                PAUSE_S / 60,
                PAUSE_S / 60
            );
            return (reply(Denied, msg), None);
        }
        Err(e) if e == DECLINED_RECENTLY => {
            let msg = format!("the person declined this same request in the Konak window less than {} minutes ago; nothing was changed. Ask them before trying again", COOLDOWN_S / 60);
            return (reply(Denied, msg), None);
        }
        Err(_) => return (reply(Busy, "another request is waiting for an answer in the Konak window"), None),
    };
    let guard = WithdrawOnUnwind(host, &id);
    host.shown(&payload);
    let approved = wait_for_answer(host, &id, &answer, Instant::now() + answer_within);
    drop(guard);
    if !approved {
        host.closed(&id);
        let notice = host.slot().lock().unwrap_or_else(PoisonError::into_inner).take_pause_notice();
        if let Some(until) = notice {
            host.paused(until);
        }
        return (reply(Denied, "the person did not approve this in the Konak window (or did not answer within 5 minutes); nothing was changed"), Some(id));
    }
    host.approved(&payload);
    // The apps may have changed while the dialog was open.
    match host.validate(req) {
        Ok(current) if current == action => {}
        // A backup's choice follows the settings and the installed apps: its own code (with texts).
        Ok(_) if action.op == Op::Backup => return (reply(Failed, "backup_changed: the request changed while it waited (the backup settings or the installed apps); nothing was done"), Some(id)),
        Ok(_) => return (reply(Failed, "the app changed while the request waited; nothing was done"), Some(id)),
        Err(e) => return (reply(Failed, format!("{e}; nothing was done")), Some(id)),
    }
    (host.run(&action), Some(id))
}

/// True only when the user approved request `id` in the window. A denial, no answer by `deadline`,
/// and the client hanging up all give false.
fn wait_for_answer(host: &impl Host, id: &str, answer: &Receiver<bool>, deadline: Instant) -> bool {
    loop {
        match answer.recv_timeout(Duration::from_millis(250)) {
            Ok(approve) => return approve,
            Err(RecvTimeoutError::Disconnected) => return false,
            Err(RecvTimeoutError::Timeout) if Instant::now() < deadline && host.connected() => {}
            Err(RecvTimeoutError::Timeout) => {
                // Give up, unless an answer took the request first: it was sent under this lock.
                // Only the timeout counts as a denial for the cooldown; a client that left counts
                // toward the pause.
                let mut slot = lock(host.slot());
                if slot.withdraw(id, host.now(), Instant::now() >= deadline) {
                    return false;
                }
                drop(slot);
                return answer.try_recv().unwrap_or(false);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(id: &str, expires_unix: u64) -> Payload {
        Payload { id: id.into(), requester: Some("konak.exe".into()), op: "remove", app: "jellyfin".into(), name: None, delete_data: true, update: None, disk_bytes: None, backup: None, expires_unix }
    }

    /// A thread that panicked while holding the slot leaves it poisoned; closing the window (a denial)
    /// and every other use still work instead of panicking the event loop (R10).
    #[test]
    fn a_poisoned_slot_is_still_usable() {
        let m = std::sync::Arc::new(Mutex::new(Slot::default()));
        let held = m.clone();
        let _ = std::thread::spawn(move || {
            let _g = held.lock().unwrap();
            panic!("poison it");
        })
        .join();
        assert!(m.is_poisoned());
        lock(&m).deny_current(100);
        assert!(lock(&m).current(100).is_none());
    }

    #[test]
    fn ids_are_random_hex() {
        let (a, b) = (new_id().unwrap(), new_id().unwrap());
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn only_the_current_id_is_answered_once() {
        let mut s = Slot::default();
        let rx = s.open(payload("a1", 100), 10).unwrap();
        assert_eq!(s.current(10).unwrap().id, "a1");
        // A second request while one is pending.
        assert_eq!(s.open(payload("b2", 100), 10).unwrap_err(), "busy");
        // Wrong id: error, nothing sent, still pending.
        assert_eq!(s.answer("b2", true, &[], 10).unwrap_err(), "no_such_request");
        assert_eq!(s.answer("", true, &[], 10).unwrap_err(), "no_such_request");
        assert!(rx.try_recv().is_err());
        assert!(s.current(10).is_some());
        // The right id: one answer, then the slot is free.
        s.answer("a1", false, &[], 10).unwrap();
        assert!(!rx.try_recv().unwrap());
        assert!(s.current(10).is_none());
        // Double answer.
        assert_eq!(s.answer("a1", true, &[], 10).unwrap_err(), "no_such_request");
        assert!(rx.try_recv().is_err());
    }

    /// An update is approved only with every breaking step ticked by the person, checked here as
    /// well as in the panel: an approval without them counts as a denial.
    #[test]
    fn an_update_is_approved_only_with_every_breaking_step_ticked() {
        use crate::updates::Step;
        let steps = vec![Step { from: Some(1), to: 2, breaking: true, security: false }, Step { from: Some(2), to: 3, breaking: false, security: true }, Step { from: Some(3), to: 4, breaking: true, security: false }];
        let update = |id: &str| Payload { op: "update", update: Some(UpdatePlan { from: Some(1), to: 4, steps: steps.clone(), accepted_breaking: vec![2, 4], downtime_s: 60 }), ..payload(id, 10_000) };
        let mut s = Slot::default();
        let rx = s.open(update("u1"), 10).unwrap();
        assert_eq!(s.answer("u1", true, &[2], 20).unwrap_err(), "breaking_not_ticked");
        assert!(!rx.try_recv().unwrap(), "refused as a denial");
        assert!(s.current(20).is_none());
        // Taken as a denial: the same request is in its cooldown.
        assert_eq!(s.open(update("u1b"), 21).unwrap_err(), DECLINED_RECENTLY);
        let rx = s.open(update("u2"), 300).unwrap();
        s.answer("u2", true, &[4, 2], 310).unwrap();
        assert!(rx.try_recv().unwrap());
        // A denial needs no ticks.
        let rx = s.open(update("u3"), 600).unwrap();
        s.answer("u3", false, &[], 610).unwrap();
        assert!(!rx.try_recv().unwrap());
    }

    #[test]
    fn approval_reaches_only_its_receiver() {
        let mut s = Slot::default();
        let rx = s.open(payload("a1", 100), 10).unwrap();
        s.answer("a1", true, &[], 50).unwrap();
        assert!(rx.try_recv().unwrap());
        assert!(!s.withdraw("a1", 50, true), "already answered");
    }

    #[test]
    fn expiry_and_withdraw() {
        let mut s = Slot::default();
        let rx = s.open(payload("a1", 100), 10).unwrap();
        assert!(s.current(101).is_none());
        assert_eq!(s.answer("a1", true, &[], 101).unwrap_err(), "expired");
        assert!(rx.try_recv().is_err());
        // The handler withdraws on timeout; a late answer then finds nothing.
        assert!(!s.withdraw("other", 101, true), "only its own id");
        // Deliberate (item 45.4): the wall clock stepped back to 50 shows the expired request again
        // until it is withdrawn; harmless, because the handler's own deadline is monotonic and
        // withdraws it.
        assert!(s.current(50).is_some());
        assert!(s.withdraw("a1", 101, true));
        assert!(!s.withdraw("a1", 101, true));
        assert_eq!(s.answer("a1", true, &[], 50).unwrap_err(), "no_such_request");
        assert!(rx.try_recv().is_err());
        // A timeout starts the cooldown; a client that left does not (it counts toward the pause).
        assert_eq!(s.open(payload("c3", 900), 102).unwrap_err(), DECLINED_RECENTLY);
        let mut s = Slot::default();
        let _rx = s.open(payload("a1", 100), 10).unwrap();
        assert!(s.withdraw("a1", 20, false));
        assert!(s.open(payload("b2", 400), 21).is_ok());
    }

    #[test]
    fn a_denied_request_is_refused_for_two_minutes() {
        let mut s = Slot::default();
        let _rx = s.open(payload("a1", 400), 100).unwrap();
        s.answer("a1", false, &[], 100).unwrap();
        // The same request: refused without a dialog, until the cooldown ends.
        assert_eq!(s.open(payload("b2", 500), 101).unwrap_err(), DECLINED_RECENTLY);
        assert_eq!(s.open(payload("b2", 500), 100 + COOLDOWN_S - 1).unwrap_err(), DECLINED_RECENTLY);
        assert!(s.current(150).is_none(), "no dialog opened");
        // A different request is unaffected: other op, app, name or delete_data.
        for other in [
            Payload { op: "stop", ..payload("c1", 500) },
            Payload { app: "immich".into(), ..payload("c2", 500) },
            Payload { delete_data: false, ..payload("c3", 500) },
            Payload { name: Some("x".into()), ..payload("c4", 500) },
        ] {
            let id = other.id.clone();
            let _rx = s.open(other, 150).unwrap();
            s.answer(&id, true, &[], 150).unwrap();
        }
        // An approval starts no cooldown.
        let _rx = s.open(payload("d1", 900), 100 + COOLDOWN_S).unwrap();
        s.answer("d1", true, &[], 230).unwrap();
        assert!(s.open(payload("d2", 900), 231).is_ok());
    }

    /// A client that sends a request and hangs up before the answer flashes the window each time; its
    /// hang-ups count toward the pause like denials (audit 11-26 01-F3), though they start no
    /// cooldown for the request itself.
    #[test]
    fn clients_that_hang_up_count_toward_the_pause() {
        let mut s = Slot::default();
        for (i, at) in [100, 200, 300].into_iter().enumerate() {
            let id = format!("a{i}");
            let _rx = s.open(payload(&id, at + 400), at).unwrap();
            assert!(s.withdraw(&id, at, false));
        }
        assert_eq!(s.take_pause_notice(), Some(300 + PAUSE_S));
        assert_eq!(s.open(payload("b1", 2000), 301).unwrap_err(), PAUSED);
        // Before the third: the same request is shown again (no cooldown).
        let mut s = Slot::default();
        let _rx = s.open(payload("c1", 500), 100).unwrap();
        assert!(s.withdraw("c1", 100, false));
        assert!(s.open(payload("c2", 500), 101).is_ok());
    }

    /// Three denials of any requests within 10 minutes (Deny, the timeout, hiding the window) pause
    /// every request for 10 minutes, whatever it asks; the window is told once. Denials further apart
    /// do not.
    #[test]
    fn three_denials_in_ten_minutes_pause_every_request() {
        let mut s = Slot::default();
        let deny = |s: &mut Slot, id: &str, app: &str, at: u64, how: u8| {
            let _rx = s.open(Payload { app: app.into(), ..payload(id, at + 400) }, at).unwrap();
            match how {
                0 => s.answer(id, false, &[], at).unwrap(),
                1 => assert!(s.withdraw(id, at, true)),
                _ => assert!(s.deny_current(at)),
            }
        };
        deny(&mut s, "a1", "jellyfin", 100, 0);
        deny(&mut s, "a2", "immich", 200, 1);
        assert_eq!(s.take_pause_notice(), None);
        deny(&mut s, "a3", "forgejo", 300, 2);
        assert_eq!(s.take_pause_notice(), Some(300 + PAUSE_S));
        assert_eq!(s.take_pause_notice(), None, "one notice");
        assert_eq!(s.open(Payload { app: "nextcloud".into(), ..payload("b1", 2000) }, 301).unwrap_err(), PAUSED);
        assert_eq!(s.open(Payload { app: "nextcloud".into(), ..payload("b2", 2000) }, 300 + PAUSE_S - 1).unwrap_err(), PAUSED);
        assert!(s.open(Payload { app: "nextcloud".into(), ..payload("b3", 2000) }, 300 + PAUSE_S).is_ok());
        // Spread over more than 10 minutes: no pause.
        let mut s = Slot::default();
        deny(&mut s, "c1", "jellyfin", 100, 0);
        deny(&mut s, "c2", "immich", 400, 0);
        deny(&mut s, "c3", "forgejo", 100 + PAUSE_S, 0);
        assert_eq!(s.take_pause_notice(), None);
        assert!(s.open(Payload { app: "nextcloud".into(), ..payload("c4", 2000) }, 100 + PAUSE_S + 1).is_ok());
    }

    /// Through `handle`: an agent that varies its request after each Deny gets three dialogs, then
    /// denials without one; the window shows the pause once.
    #[test]
    fn a_request_varied_after_each_deny_is_paused_after_three() {
        let renamed = |name: &str| Ok(Action { op: Op::Rename, name: Some(name.into()), delete_data: false, ..action() });
        let f = fake(Some(false));
        *f.validations.borrow_mut() = vec![renamed("a"), renamed("b"), renamed("c"), renamed("d")];
        let replies: Vec<Reply> = (0..4).map(|_| run(&f).0).collect();
        assert!(replies.iter().all(|r| r.outcome == Outcome::Denied), "{replies:?}");
        assert_eq!(f.shown.borrow().len(), 3, "no dialog for the fourth");
        assert!(replies[3].error.as_deref().is_some_and(|e| e.contains("without asking")), "{:?}", replies[3]);
        assert_eq!(*f.paused.borrow(), [NOW + PAUSE_S]);
    }

    #[test]
    fn hiding_the_window_denies_the_pending_request() {
        let mut s = Slot::default();
        assert!(!s.deny_current(10));
        let rx = s.open(payload("a1", 400), 10).unwrap();
        assert!(s.deny_current(20));
        assert!(!rx.recv().unwrap());
        assert!(s.current(20).is_none());
        assert_eq!(s.answer("a1", true, &[], 21).unwrap_err(), "no_such_request");
        assert_eq!(s.open(payload("b2", 500), 21).unwrap_err(), DECLINED_RECENTLY);
    }

    use crate::pipe::Op;
    use std::cell::{Cell, RefCell};

    /// A `Host` with scripted answers that records what `handle` did.
    struct Fake {
        slot: Mutex<Slot>,
        /// What `validate` returns, call by call; the last one repeats.
        validations: RefCell<Vec<Result<Action, String>>>,
        busy: bool,
        /// `busy` answers as the running Konak does (`crate::busy_reason`), from the real run guard.
        real_busy: bool,
        connected: Cell<bool>,
        /// The user's answer the moment the dialog is shown; `None`: no answer.
        answer: Option<bool>,
        /// An answer that arrives just as the client hangs up, before the wait withdraws the request.
        answer_on_hangup: Option<bool>,
        panic_on_shown: bool,
        shown: RefCell<Vec<Payload>>,
        closed: RefCell<Vec<String>>,
        paused: RefCell<Vec<u64>>,
        approved: Cell<u32>,
        runs: RefCell<Vec<Action>>,
        /// Apps whose disk need was measured for a dialog.
        sized: RefCell<Vec<String>>,
        /// Backup choices whose size was estimated for a dialog.
        estimated: RefCell<Vec<BackupChoice>>,
    }

    const NOW: u64 = 1000;

    fn action() -> Action {
        Action { op: Op::Remove, id: "jellyfin".into(), name: None, delete_data: true, update: None, backup: None, include: None }
    }

    fn request() -> Request {
        Request { op: Op::Remove, app: "movies".into(), name: None, delete_data: Some(true), to: None, accept_breaking: None, include: None }
    }

    fn fake(answer: Option<bool>) -> Fake {
        Fake {
            slot: Mutex::default(),
            validations: RefCell::new(vec![Ok(action())]),
            busy: false,
            real_busy: false,
            connected: Cell::new(true),
            answer,
            answer_on_hangup: None,
            panic_on_shown: false,
            shown: RefCell::default(),
            closed: RefCell::default(),
            paused: RefCell::default(),
            approved: Cell::new(0),
            runs: RefCell::default(),
            sized: RefCell::default(),
            estimated: RefCell::default(),
        }
    }

    impl Host for Fake {
        fn validate(&self, _: &Request) -> Result<Action, String> {
            let mut v = self.validations.borrow_mut();
            if v.len() > 1 { v.remove(0) } else { v[0].clone() }
        }
        fn busy(&self, a: &Action) -> Option<String> {
            if self.real_busy {
                return crate::busy_reason(a, &Mutex::default());
            }
            match (self.busy, a.op) {
                (false, _) => None,
                (true, Op::Backup) => Some("backup_running: a backup, restore or update is running".into()),
                (true, _) => Some(format!("{} has an operation in progress", a.id)),
            }
        }
        fn slot(&self) -> &Mutex<Slot> {
            &self.slot
        }
        fn now(&self) -> u64 {
            NOW
        }
        fn connected(&self) -> bool {
            if let (Some(approve), true) = (self.answer_on_hangup, self.connected.get()) {
                let id = self.shown.borrow()[0].id.clone();
                self.slot.lock().unwrap().answer(&id, approve, &[], NOW).unwrap();
                self.connected.set(false);
            }
            self.connected.get()
        }
        fn shown(&self, payload: &Payload) {
            self.shown.borrow_mut().push(payload.clone());
            assert!(!self.panic_on_shown, "host failed");
            if let Some(approve) = self.answer {
                // Ticks every breaking step, as the person must in the panel.
                let ticked: Vec<u32> = payload.update.iter().flat_map(|u| u.steps.iter().filter(|s| s.breaking).map(|s| s.to)).collect();
                self.slot.lock().unwrap().answer(&payload.id, approve, &ticked, NOW).unwrap();
            }
        }
        fn closed(&self, id: &str) {
            self.closed.borrow_mut().push(id.into());
        }
        fn paused(&self, until_unix: u64) {
            self.paused.borrow_mut().push(until_unix);
        }
        fn approved(&self, _: &Payload) {
            self.approved.set(self.approved.get() + 1);
        }
        fn run(&self, action: &Action) -> Reply {
            self.runs.borrow_mut().push(action.clone());
            Reply::new(Outcome::Done, None)
        }
        fn disk_bytes(&self, id: &str) -> Option<u64> {
            self.sized.borrow_mut().push(id.into());
            Some(6 << 30)
        }
        fn backup_estimate(&self, choice: &BackupChoice) -> Option<u64> {
            self.estimated.borrow_mut().push(choice.clone());
            Some(5 << 30)
        }
    }

    fn run(f: &Fake) -> (Reply, Option<String>) {
        handle(f, &request(), Some(r"C:\tools\claude.exe"), Duration::from_secs(60))
    }

    /// The same request as `run`'s again, as a new dialog would get it.
    fn reopen(f: &Fake) -> Result<Receiver<bool>, String> {
        let p = f.shown.borrow()[0].clone();
        f.slot.lock().unwrap().open(Payload { id: "again".into(), ..p }, NOW + 1)
    }

    #[test]
    fn a_denied_request_never_runs() {
        let f = fake(Some(false));
        let (r, id) = run(&f);
        assert_eq!(r.outcome, Outcome::Denied);
        assert!(f.runs.borrow().is_empty());
        assert_eq!(f.approved.get(), 0);
        assert_eq!(f.closed.borrow().as_slice(), [id.unwrap()]);
        assert_eq!(reopen(&f).unwrap_err(), DECLINED_RECENTLY);
    }

    #[test]
    fn a_timeout_never_runs_and_counts_as_a_denial() {
        let f = fake(None);
        let (r, id) = handle(&f, &request(), None, Duration::ZERO);
        assert_eq!(r.outcome, Outcome::Denied);
        assert!(f.runs.borrow().is_empty());
        assert_eq!(f.closed.borrow().as_slice(), [id.unwrap()]);
        assert!(f.slot.lock().unwrap().current(NOW).is_none(), "withdrawn");
        assert_eq!(reopen(&f).unwrap_err(), DECLINED_RECENTLY);
    }

    #[test]
    fn a_client_that_leaves_never_runs_and_starts_no_cooldown() {
        let f = fake(None);
        f.connected.set(false);
        let (r, _) = run(&f);
        assert_eq!(r.outcome, Outcome::Denied);
        assert!(f.runs.borrow().is_empty());
        assert!(f.slot.lock().unwrap().current(NOW).is_none(), "withdrawn");
        assert!(reopen(&f).is_ok());
    }

    #[test]
    fn an_approved_request_that_changed_meanwhile_never_runs() {
        let changed = Action { delete_data: false, ..action() };
        for second in [Ok(changed), Err("not_installed: jellyfin".to_string())] {
            let f = fake(Some(true));
            *f.validations.borrow_mut() = vec![Ok(action()), second];
            let (r, id) = run(&f);
            assert_eq!(r.outcome, Outcome::Failed);
            assert!(r.error.unwrap().contains("nothing was done"));
            assert!(id.is_some());
            assert!(f.runs.borrow().is_empty());
        }
    }

    #[test]
    fn an_approved_unchanged_request_runs_once_as_shown() {
        let f = fake(Some(true));
        let (r, id) = run(&f);
        assert_eq!(r, Reply::new(Outcome::Done, None));
        assert_eq!(f.runs.borrow().as_slice(), [action()]);
        assert_eq!(f.approved.get(), 1);
        assert!(f.closed.borrow().is_empty());
        let shown = &f.shown.borrow()[0];
        assert_eq!(Some(&shown.id), id.as_ref());
        assert_eq!((shown.op, shown.app.as_str(), shown.delete_data, shown.name.as_deref()), ("remove", "jellyfin", true, None));
        assert_eq!(shown.requester.as_deref(), Some("claude.exe"));
        assert_eq!(shown.expires_unix, NOW + ANSWER_TIMEOUT_S);
        // An approval starts no cooldown.
        assert!(reopen(&f).is_ok());
    }

    #[test]
    fn an_answer_that_beats_the_hang_up_still_counts() {
        let f = Fake { answer_on_hangup: Some(true), ..fake(None) };
        run(&f);
        assert_eq!(f.runs.borrow().as_slice(), [action()]);
        let f = Fake { answer_on_hangup: Some(false), ..fake(None) };
        assert_eq!(run(&f).0.outcome, Outcome::Denied);
        assert!(f.runs.borrow().is_empty());
    }

    #[test]
    fn refused_requests_get_no_dialog() {
        let untouched = |f: &Fake| f.shown.borrow().is_empty() && f.runs.borrow().is_empty();
        // Invalid.
        let f = fake(Some(true));
        *f.validations.borrow_mut() = vec![Err("unknown_app: x".into())];
        assert_eq!(run(&f), (Reply::new(Outcome::Invalid, Some("unknown_app: x".into())), None));
        assert!(untouched(&f));
        // The app is busy.
        let f = Fake { busy: true, ..fake(Some(true)) };
        assert_eq!(run(&f).0.outcome, Outcome::Busy);
        assert!(f.slot.lock().unwrap().current(NOW).is_none());
        assert!(untouched(&f));
        // Another request waits for an answer.
        let f = fake(Some(true));
        let _rx = f.slot.lock().unwrap().open(Payload { op: "stop", ..payload("x1", NOW + 100) }, NOW).unwrap();
        assert_eq!(run(&f).0.outcome, Outcome::Busy);
        assert!(untouched(&f));
        // The same request was just denied: no second dialog.
        let f = fake(Some(false));
        run(&f);
        let (r, id) = run(&f);
        assert_eq!(r.outcome, Outcome::Denied);
        assert!(r.error.unwrap().contains(&format!("less than {} minutes ago", COOLDOWN_S / 60)));
        assert!(id.is_none());
        assert_eq!(f.shown.borrow().len(), 1);
        assert!(f.runs.borrow().is_empty());
    }

    #[test]
    fn a_panicking_host_frees_the_slot() {
        let f = Fake { panic_on_shown: true, ..fake(None) };
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&f))).is_err());
        assert!(f.slot.lock().unwrap().current(NOW).is_none());
        assert!(f.runs.borrow().is_empty());
        assert!(reopen(&f).is_ok(), "no cooldown either");
    }

    /// A handler that panics is Konak's fault, not the client's: it counts toward no pause, so a
    /// pause can never start on a path that would not tell the window (audit 12-20 R-F6).
    #[test]
    fn a_panicking_host_counts_toward_no_pause() {
        let f = Fake { panic_on_shown: true, ..fake(None) };
        for (i, at) in [NOW - 20, NOW - 10].into_iter().enumerate() {
            let id = format!("h{i}");
            let _rx = f.slot.lock().unwrap().open(payload(&id, at + 400), at).unwrap();
            assert!(f.slot.lock().unwrap().withdraw(&id, at, false), "a client that hung up");
        }
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&f))).is_err());
        let mut s = f.slot.lock().unwrap();
        assert_eq!(s.take_pause_notice(), None, "no pause began");
        assert!(s.open(payload("next", NOW + 400), NOW + 1).is_ok());
    }

    #[test]
    fn a_stale_entry_does_not_block_forever() {
        let mut s = Slot::default();
        let old = s.open(payload("a1", 100), 10).unwrap();
        let _new = s.open(payload("b2", 500), 101).unwrap();
        // The dropped entry's sender is gone: its receiver reads as "no approval".
        assert!(old.recv().is_err());
        assert_eq!(s.current(101).unwrap().id, "b2");
    }

    fn update_action(to: u32) -> Action {
        use crate::updates::Step;
        let steps = vec![Step { from: Some(1), to: 2, breaking: false, security: true }, Step { from: Some(2), to, breaking: true, security: false }];
        Action { op: Op::Update, id: "jellyfin".into(), name: None, delete_data: false, update: Some(UpdatePlan { from: Some(1), to, steps, accepted_breaking: vec![to], downtime_s: 420 }), backup: None, include: None }
    }

    fn update_request(to: u32) -> Request {
        Request { op: Op::Update, app: "movies".into(), name: None, delete_data: None, to: Some(to), accept_breaking: Some(vec![to]), include: None }
    }

    #[test]
    fn pipe_update_needs_confirmation() {
        // Denied: nothing runs; the dialog showed from, to, every step, the downtime and the disk need.
        let f = fake(Some(false));
        *f.validations.borrow_mut() = vec![Ok(update_action(3))];
        let (r, _) = handle(&f, &update_request(3), None, Duration::from_secs(60));
        assert_eq!(r.outcome, Outcome::Denied);
        assert!(f.runs.borrow().is_empty());
        let shown = f.shown.borrow()[0].clone();
        assert_eq!((shown.op, shown.app.as_str()), ("update", "jellyfin"));
        assert_eq!(shown.update, update_action(3).update);
        assert_eq!(shown.disk_bytes, Some(6 << 30));
        assert_eq!(*f.sized.borrow(), ["jellyfin"]);
        let json = serde_json::to_value(&shown).unwrap();
        assert_eq!(json["update"]["steps"][1], serde_json::json!({"from": 2, "to": 3, "breaking": true, "security": false}));
        assert_eq!((json["update"]["from"].as_u64(), json["update"]["to"].as_u64(), json["update"]["downtime_s"].as_u64()), (Some(1), Some(3), Some(420)));
        // The cooldown holds for that target only.
        assert_eq!(reopen(&f).unwrap_err(), DECLINED_RECENTLY);
        let other = Payload { id: "t4".into(), update: update_action(4).update, ..shown };
        assert!(f.slot.lock().unwrap().open(other, NOW + 1).is_ok());
        // Approved and unchanged: runs once, as shown.
        let f = fake(Some(true));
        *f.validations.borrow_mut() = vec![Ok(update_action(3))];
        assert_eq!(handle(&f, &update_request(3), None, Duration::from_secs(60)).0, Reply::new(Outcome::Done, None));
        assert_eq!(f.runs.borrow().as_slice(), [update_action(3)]);
        // A plan that changed while the dialog was open never runs.
        let f = fake(Some(true));
        *f.validations.borrow_mut() = vec![Ok(update_action(3)), Ok(update_action(4))];
        assert_eq!(handle(&f, &update_request(3), None, Duration::from_secs(60)).0.outcome, Outcome::Failed);
        assert!(f.runs.borrow().is_empty());
        // Other ops are not measured.
        let f = fake(Some(false));
        run(&f);
        assert!(f.sized.borrow().is_empty());
        assert_eq!(f.shown.borrow()[0].disk_bytes, None);
        assert!(f.estimated.borrow().is_empty());
        assert_eq!(f.shown.borrow()[0].backup, None);
    }

    fn choice(apps: &[&str], libraries: &[&str]) -> BackupChoice {
        BackupChoice { apps: apps.iter().map(|s| s.to_string()).collect(), libraries: libraries.iter().map(|s| s.to_string()).collect(), content: vec![], estimate_bytes: None, from_settings: false }
    }

    fn backup_action(c: BackupChoice) -> Action {
        Action { op: Op::Backup, id: String::new(), name: None, delete_data: false, update: None, backup: Some(c), include: None }
    }

    fn backup_request() -> Request {
        Request { op: Op::Backup, app: String::new(), name: None, delete_data: None, to: None, accept_breaking: None, include: None }
    }

    #[test]
    fn pipe_backup_needs_confirmation() {
        // Denied: nothing runs; the dialog listed the resolved choice and its estimate.
        let f = fake(Some(false));
        *f.validations.borrow_mut() = vec![Ok(backup_action(choice(&["jellyfin"], &["photos"])))];
        let (r, _) = handle(&f, &backup_request(), None, Duration::from_secs(60));
        assert_eq!(r.outcome, Outcome::Denied);
        assert!(f.runs.borrow().is_empty());
        let shown = f.shown.borrow()[0].clone();
        assert_eq!((shown.op, shown.app.as_str()), ("backup", ""));
        assert_eq!(shown.backup, Some(BackupChoice { estimate_bytes: Some(5 << 30), ..choice(&["jellyfin"], &["photos"]) }));
        assert_eq!(*f.estimated.borrow(), [choice(&["jellyfin"], &["photos"])]);
        assert!(f.sized.borrow().is_empty(), "no update disk need for a backup");
        let json = serde_json::to_value(&shown).unwrap();
        assert_eq!(json["backup"], serde_json::json!({"apps": ["jellyfin"], "libraries": ["photos"], "content": [], "estimate_bytes": 5u64 << 30, "from_settings": false}));
        // The cooldown holds for that choice only.
        assert_eq!(reopen(&f).unwrap_err(), DECLINED_RECENTLY);
        let other = Payload { id: "b2".into(), backup: Some(choice(&["jellyfin"], &[])), ..shown.clone() };
        assert!(f.slot.lock().unwrap().open(other, NOW + 1).is_ok());
        // A different estimate alone is the same request.
        let mut s = Slot::default();
        let _rx = s.open(shown.clone(), NOW).unwrap();
        s.answer(&shown.id, false, &[], NOW).unwrap();
        let same = Payload { id: "b3".into(), backup: Some(BackupChoice { estimate_bytes: Some(1), ..choice(&["jellyfin"], &["photos"]) }), ..shown };
        assert_eq!(s.open(same, NOW + 1).unwrap_err(), DECLINED_RECENTLY);
        // Approved and unchanged (the estimate is not part of the check): runs once, as shown.
        let f = fake(Some(true));
        *f.validations.borrow_mut() = vec![Ok(backup_action(choice(&[], &[])))];
        assert_eq!(handle(&f, &backup_request(), None, Duration::from_secs(60)).0, Reply::new(Outcome::Done, None));
        assert_eq!(f.runs.borrow().as_slice(), [backup_action(choice(&[], &[]))]);
        // A choice that changed while the dialog was open never runs.
        let f = fake(Some(true));
        *f.validations.borrow_mut() = vec![Ok(backup_action(choice(&["jellyfin"], &[]))), Ok(backup_action(choice(&[], &[])))];
        let r = handle(&f, &backup_request(), None, Duration::from_secs(60)).0;
        assert_eq!(r.outcome, Outcome::Failed);
        assert!(r.error.as_deref().is_some_and(|e| e.starts_with("backup_changed: the request changed") && !e.contains("the app")), "{r:?}");
        assert!(f.runs.borrow().is_empty());
    }

    /// A backup while a backup, restore or update runs is refused with the host's reason, before any dialog.
    #[test]
    fn a_busy_backup_gets_no_dialog() {
        let f = Fake { busy: true, ..fake(Some(true)) };
        *f.validations.borrow_mut() = vec![Ok(backup_action(choice(&[], &[])))];
        let (r, id) = handle(&f, &backup_request(), None, Duration::from_secs(60));
        assert_eq!((r.outcome, id), (Outcome::Busy, None));
        assert_eq!(r.error.as_deref(), Some("backup_running: a backup, restore or update is running"));
        assert!(f.shown.borrow().is_empty() && f.runs.borrow().is_empty() && f.estimated.borrow().is_empty());
        assert!(f.slot.lock().unwrap().current(NOW).is_none());
    }

    /// The running Konak's own busy check: while the run guard is held (a backup, restore or update
    /// runs), a backup request is refused with the busy code, before any dialog or size walk.
    #[test]
    fn a_backup_while_the_run_guard_is_held_gets_no_dialog() {
        let f = Fake { real_busy: true, ..fake(Some(true)) };
        *f.validations.borrow_mut() = vec![Ok(backup_action(choice(&[], &["photos"])))];
        let guard = crate::backup::tests::test_guard();
        let (r, id) = handle(&f, &backup_request(), None, Duration::from_secs(60));
        drop(guard);
        assert_eq!((r.outcome, id), (Outcome::Busy, None));
        assert!(r.error.as_deref().is_some_and(|e| e.starts_with("backup_running: ")), "{r:?}");
        assert!(f.shown.borrow().is_empty() && f.runs.borrow().is_empty() && f.estimated.borrow().is_empty());
        assert!(f.slot.lock().unwrap().current(NOW).is_none());
    }

    /// A request the slot refuses (the pause, the cooldown, another pending one) is never measured:
    /// a backup's folder walk runs only right before its dialog.
    #[test]
    fn a_refused_backup_is_not_measured() {
        // The cooldown.
        let f = fake(Some(false));
        *f.validations.borrow_mut() = vec![Ok(backup_action(choice(&["jellyfin"], &["photos"])))];
        handle(&f, &backup_request(), None, Duration::from_secs(60));
        assert_eq!(f.estimated.borrow().len(), 1, "the first request's dialog");
        let (r, _) = handle(&f, &backup_request(), None, Duration::from_secs(60));
        assert_eq!(r.outcome, Outcome::Denied);
        assert_eq!(f.estimated.borrow().len(), 1, "not measured again");
        // The pause, after three denials.
        let f = fake(Some(false));
        let varied = |apps: &[&str]| Ok(backup_action(choice(apps, &["photos"])));
        *f.validations.borrow_mut() = vec![varied(&["a"]), varied(&["b"]), varied(&["c"]), varied(&["d"])];
        let replies: Vec<Reply> = (0..4).map(|_| handle(&f, &backup_request(), None, Duration::from_secs(60)).0).collect();
        assert!(replies[3].error.as_deref().is_some_and(|e| e.contains("without asking")), "{:?}", replies[3]);
        assert_eq!(f.estimated.borrow().len(), 3, "the paused fourth is not measured");
        // Another request waits for an answer.
        let f = fake(Some(true));
        *f.validations.borrow_mut() = vec![Ok(backup_action(choice(&[], &["photos"])))];
        let _rx = f.slot.lock().unwrap().open(Payload { op: "stop", ..payload("x1", NOW + 100) }, NOW).unwrap();
        assert_eq!(handle(&f, &backup_request(), None, Duration::from_secs(60)).0.outcome, Outcome::Busy);
        assert!(f.estimated.borrow().is_empty());
    }
}
