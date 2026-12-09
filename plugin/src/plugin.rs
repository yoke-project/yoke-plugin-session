//! The session Plugin: the account's session and the host's power actions, as a question, a stream,
//! commands and occurrences.
//!
//! - **`session.status` is a question and a stream of the same record**, with a sequence: the session
//!   (whether it is active, locked, idle), what logind lets it do, what holds the host back, and whether
//!   this Plugin keeps it awake. A client that subscribes and then asks holds the present, and drops what
//!   the stream brings at or below the sequence it was answered with.
//! - **Commands** lock and unlock the session, end it, suspend, hibernate, reboot (to the firmware's setup
//!   on demand) and power off the host, and keep it awake. An action logind answers `no` or `na` for is
//!   refused before it is asked.
//! - **The locker.** logind locks a session by telling whoever listens; where nobody does, a lock is a
//!   signal nobody hears. Given `--locker <program>`, this Plugin is the one that listens: at every lock it
//!   runs the program (hyprlock, swaylock), and the session is locked while the program runs; logind's
//!   `Unlock` is passed on to it as SIGUSR1, as those lockers take it. With `--lock-before-sleep` the host
//!   waits, before it sleeps, for the locker to be up, so that it wakes locked. With `--client-locker` the
//!   locker is a client of the Plugin, a shell that draws the lock itself: the status says `lock_wanted`
//!   from logind's `Lock` until the session is unlocked, and the client says with `session.locker.set`
//!   when its lock is up and when a person unlocked it.
//! - **Occurrences** say what a person or a log wants to know happened: `session.locked`,
//!   `session.unlocked`, `session.sleeping`, `session.woke`, `session.shutting-down`, each with its facts
//!   as JSON in its detail.

use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use yoke_sdk::plugin::{Capability, Command, Declaration, Event, Object, Outcome, Question, Severity, Stream, Unit};

use crate::logind::{Act, Logind, SessionError, Signal, State};

pub const PLUGIN: &str = "com.yoke.session";
pub const SCHEMA: u32 = 1;

pub const STATUS: &str = "session.status";
pub const QUERIES: [&str; 1] = [STATUS];

pub const LOCK: &str = "session.lock";
pub const UNLOCK: &str = "session.unlock";
pub const LOGOUT: &str = "session.logout";
pub const SUSPEND: &str = "session.suspend";
pub const HIBERNATE: &str = "session.hibernate";
pub const HYBRID_SLEEP: &str = "session.hybrid-sleep";
pub const SUSPEND_THEN_HIBERNATE: &str = "session.suspend-then-hibernate";
pub const REBOOT: &str = "session.reboot";
pub const POWEROFF: &str = "session.poweroff";
pub const KEEP_AWAKE: &str = "session.keep-awake.set";
pub const LOCKER_SET: &str = "session.locker.set";
pub const COMMANDS: [&str; 11] = [LOCK, UNLOCK, LOGOUT, SUSPEND, HIBERNATE, HYBRID_SLEEP, SUSPEND_THEN_HIBERNATE, REBOOT, POWEROFF, KEEP_AWAKE, LOCKER_SET];

pub const STREAMS: [&str; 1] = [STATUS];

pub const LOCKED: &str = "session.locked";
pub const UNLOCKED: &str = "session.unlocked";
pub const SLEEPING: &str = "session.sleeping";
pub const WOKE: &str = "session.woke";
pub const SHUTTING_DOWN: &str = "session.shutting-down";
pub const OCCURRENCES: [&str; 5] = [LOCKED, UNLOCKED, SLEEPING, WOKE, SHUTTING_DOWN];

pub fn declaration() -> Declaration {
    let answer = |q: &&str| Capability { name: format!("query.{q}.answer"), governs: Object::Query(q.to_string()) };
    let accept = |c: &&str| Capability { name: format!("command.{c}.accept"), governs: Object::Command(c.to_string()) };
    let publish = |s: &&str| Capability { name: format!("stream.{s}.publish"), governs: Object::Stream(s.to_string()) };
    let report = |o: &&str| Capability { name: format!("event.{o}.report"), governs: Object::Occurrence(o.to_string()) };
    Declaration {
        id: PLUGIN.into(),
        // The locker it runs draws on the session's display.
        needs: vec!["display".into()],
        queries: QUERIES.iter().map(|q| q.to_string()).collect(),
        commands: COMMANDS.iter().map(|c| c.to_string()).collect(),
        streams: vec![Stream { id: STATUS.into(), tolerates_loss: false, tolerates_reorder: false, max_frame: 0 }],
        occurrences: OCCURRENCES.iter().map(|o| o.to_string()).collect(),
        capabilities: QUERIES
            .iter()
            .map(answer)
            .chain(COMMANDS.iter().map(accept))
            .chain(STREAMS.iter().map(publish))
            .chain(OCCURRENCES.iter().map(report))
            .collect(),
        ..Default::default()
    }
}

#[derive(Debug)]
pub enum Error {
    Invalid(String),
    Unsupported(String),
    Session(SessionError),
}

impl From<SessionError> for Error {
    fn from(e: SessionError) -> Self {
        Error::Session(e)
    }
}

pub fn code(e: &Error) -> &'static str {
    match e {
        Error::Invalid(_) => "invalid",
        Error::Unsupported(_) => "unsupported",
        Error::Session(SessionError::Unavailable(_)) => "unavailable",
        Error::Session(SessionError::PermissionDenied(_)) => "permission_denied",
        Error::Session(SessionError::Inhibited(_)) => "inhibited",
        Error::Session(SessionError::Bus(_)) => "backend",
    }
}

pub fn message(e: &Error) -> String {
    match e {
        Error::Invalid(m) | Error::Unsupported(m) => m.clone(),
        Error::Session(e) => e.to_string(),
    }
}

fn input<T: DeserializeOwned>(what: &str, payload: &[u8]) -> Result<T, Error> {
    let payload = if payload.iter().all(u8::is_ascii_whitespace) { b"{}".as_slice() } else { payload };
    serde_json::from_slice(payload).map_err(|e| {
        let kind = match e.classify() {
            serde_json::error::Category::Data => "a field is missing, unknown or of the wrong type",
            _ => "it is not JSON",
        };
        Error::Invalid(format!("the payload is not what {what} takes: {kind}, at line {} column {}", e.line(), e.column()))
    })
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NoInput {}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RebootInput {
    /// The next boot goes to the firmware's setup.
    pub firmware: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockerInput {
    /// The client's lock is up (true), or a person unlocked it (false).
    pub locked: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeepAwakeInput {
    pub on: bool,
    /// What a person reading the inhibitors sees: why the host stays awake.
    #[serde(default)]
    pub why: Option<String>,
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

/// How the Plugin is run: the locker, and whether the host waits for it before it sleeps.
#[derive(Debug, Clone, Default)]
pub struct Options {
    pub locker: Vec<String>,
    pub lock_before_sleep: bool,
    /// A client of the Plugin draws the lock, asked through the status.
    pub client_locker: bool,
}

pub trait Acts {
    fn answer(&self, q: &Question, payload: Vec<u8>) -> impl std::future::Future<Output = Result<(), yoke_sdk::base::Error>>;
    fn fail(&self, q: &Question, code: &str, message: &str) -> impl std::future::Future<Output = Result<(), yoke_sdk::base::Error>>;
    fn ack(&self, c: &Command, outcome: Outcome, line: &str) -> impl std::future::Future<Output = Result<(), yoke_sdk::base::Error>>;
    fn report(&self, occurrence: &str, severity: u8, line: &str, detail: Value) -> impl std::future::Future<Output = Result<(), yoke_sdk::base::Error>>;
    fn emit(&self, stream: &str, payload: Vec<u8>) -> impl std::future::Future<Output = Result<(), yoke_sdk::base::Error>>;
}

impl Acts for Unit {
    async fn answer(&self, q: &Question, payload: Vec<u8>) -> Result<(), yoke_sdk::base::Error> {
        Unit::answer(self, q, payload).await
    }
    async fn fail(&self, q: &Question, code: &str, message: &str) -> Result<(), yoke_sdk::base::Error> {
        Unit::fail(self, &q.id, code, message).await
    }
    async fn ack(&self, c: &Command, outcome: Outcome, line: &str) -> Result<(), yoke_sdk::base::Error> {
        Unit::ack(self, c, outcome, line).await
    }
    async fn report(&self, occurrence: &str, severity: u8, line: &str, detail: Value) -> Result<(), yoke_sdk::base::Error> {
        Unit::report(self, occurrence, Some(Severity::of(severity)), line, detail.to_string().into_bytes()).await
    }
    async fn emit(&self, stream: &str, payload: Vec<u8>) -> Result<(), yoke_sdk::base::Error> {
        Unit::emit(self, stream, payload).await
    }
}

struct Status {
    sequence: u64,
    body: Value,
    at: u64,
}

impl Status {
    fn record(&self) -> Value {
        let mut v = json!({ "schema": SCHEMA, "sequence": self.sequence, "at": self.at });
        if let (Some(v), Some(body)) = (v.as_object_mut(), self.body.as_object()) {
            v.extend(body.clone());
        }
        v
    }
}

pub struct SessionPlugin {
    pub logind: Arc<dyn Logind>,
    pub options: Options,
    status: Mutex<Status>,
    flows: AtomicBool,
    /// The inhibitor held while the host is kept awake, and why.
    keep_awake: Mutex<Option<(OwnedFd, String)>>,
    /// The delay held so that the locker is up before the host sleeps.
    sleep_delay: Mutex<Option<OwnedFd>>,
    /// The locker's process while it runs; zero while none does.
    pub locker_pid: AtomicU32,
    preparing: Mutex<Option<&'static str>>,
    /// With a client locker: logind asked for a lock, and nobody unlocked since.
    lock_wanted: AtomicBool,
    /// With a client locker: the client said its lock is up.
    client_locked: AtomicBool,
    /// Told when the client's lock comes up, for a sleep waiting on it.
    pub client_up: tokio::sync::Notify,
}

fn body(state: &State, keep_awake: Option<&str>, locker_running: bool, locker: Option<&str>, preparing: Option<&str>, lock_wanted: bool) -> Value {
    let session = state.session.as_ref().map(|s| {
        json!({
            "id": s.id, "user": s.user, "type": s.kind, "class": s.class, "desktop": s.desktop, "seat": s.seat,
            "tty": s.tty, "remote": s.remote, "active": s.active, "locked_hint": s.locked, "idle": s.idle,
            "idle_since": (s.idle_since > 0).then_some(s.idle_since), "since": s.since,
        })
    });
    let locked = locker_running || state.session.as_ref().is_some_and(|s| s.locked);
    json!({
        "session": session,
        "locked": locked,
        "can": state.can,
        "inhibitors": state.inhibitors.iter().map(|i| json!({
            "what": i.what, "who": i.who, "why": i.why, "mode": i.mode, "uid": i.uid, "pid": i.pid,
        })).collect::<Vec<_>>(),
        "keep_awake": keep_awake.is_some(),
        "keep_awake_why": keep_awake,
        "locker": locker,
        "preparing": preparing,
        "lock_wanted": lock_wanted,
    })
}

impl SessionPlugin {
    pub fn new(logind: Arc<dyn Logind>, options: Options) -> Arc<SessionPlugin> {
        Arc::new(SessionPlugin {
            logind,
            options,
            status: Mutex::new(Status { sequence: 0, body: Value::Null, at: now_ms() }),
            flows: AtomicBool::new(false),
            keep_awake: Mutex::new(None),
            sleep_delay: Mutex::new(None),
            locker_pid: AtomicU32::new(0),
            preparing: Mutex::new(None),
            lock_wanted: AtomicBool::new(false),
            client_locked: AtomicBool::new(false),
            client_up: tokio::sync::Notify::new(),
        })
    }

    fn locker_name(&self) -> Option<String> {
        if self.options.client_locker {
            return Some("client".into());
        }
        self.options.locker.first().map(|p| p.rsplit('/').next().unwrap_or(p).to_string())
    }

    pub fn locker_wanted(&self) -> bool {
        !self.options.locker.is_empty() && self.locker_pid.load(Ordering::Relaxed) == 0
    }

    /// Takes the delay before sleep, where the locker is to be up before the host sleeps.
    pub async fn hold_sleep(&self) {
        if (self.options.locker.is_empty() && !self.options.client_locker) || !self.options.lock_before_sleep {
            return;
        }
        if self.sleep_delay.lock().unwrap().is_some() {
            return;
        }
        if let Ok(fd) = self.logind.inhibit("sleep", "the screen is locked before the host sleeps", "delay").await {
            *self.sleep_delay.lock().unwrap() = Some(fd);
        }
    }

    /// With a client locker, logind's `Lock` (or a sleep coming): the client is asked for its lock. False
    /// when it holds one already.
    pub fn want_lock(&self) -> bool {
        self.options.client_locker && !self.lock_wanted.swap(true, Ordering::Relaxed) && !self.client_locked.load(Ordering::Relaxed)
    }

    /// With a client locker, logind's `Unlock`: the client is told to let go of its lock.
    pub fn unwant_lock(&self) {
        self.lock_wanted.store(false, Ordering::Relaxed);
    }

    pub fn client_locked(&self) -> bool {
        self.client_locked.load(Ordering::Relaxed)
    }

    /// Lets the host sleep.
    pub fn release_sleep(&self) {
        self.sleep_delay.lock().unwrap().take();
    }

    /// Reads everything again and says what changed: the status counted, emitted where it flows, and the
    /// occurrences the session's lock changing makes. The first reading counts as sequence 1 and reports
    /// nothing.
    pub async fn refresh(&self, u: &impl Acts) -> Result<(), yoke_sdk::base::Error> {
        let state = self.logind.read().await;
        let why = self.keep_awake.lock().unwrap().as_ref().map(|(_, w)| w.clone());
        let preparing = *self.preparing.lock().unwrap();
        let running = self.locker_pid.load(Ordering::Relaxed) != 0 || self.client_locked.load(Ordering::Relaxed);
        let next = body(&state, why.as_deref(), running, self.locker_name().as_deref(), preparing, self.lock_wanted.load(Ordering::Relaxed));
        let changed = {
            let mut s = self.status.lock().unwrap();
            if s.body == next {
                None
            } else {
                let before = std::mem::replace(&mut s.body, next.clone());
                s.sequence += 1;
                s.at = now_ms();
                Some((before, s.record()))
            }
        };
        let Some((before, record)) = changed else { return Ok(()) };
        let mut first = Ok(());
        if self.flows.load(Ordering::Relaxed) {
            first = u.emit(STATUS, record.to_string().into_bytes()).await;
        }
        if !before.is_null() && before["locked"] != next["locked"] {
            let locked = next["locked"].as_bool().unwrap_or(false);
            let (occurrence, line) = if locked { (LOCKED, "the session is locked") } else { (UNLOCKED, "the session is unlocked") };
            let detail = json!({ "schema": SCHEMA, "locked": locked, "session": next["session"]["id"], "locker": next["locker"] });
            first = first.and(u.report(occurrence, 10, line, detail).await);
        }
        first
    }

    /// What logind said: the record read again, and the host's sleep and shutdown told.
    pub async fn on_signal(&self, u: &impl Acts, signal: &Signal) -> Result<(), yoke_sdk::base::Error> {
        let mut first = Ok(());
        match signal {
            Signal::Sleep(true) => {
                *self.preparing.lock().unwrap() = Some("sleep");
                first = u.report(SLEEPING, 10, "the host is going to sleep", json!({ "schema": SCHEMA })).await;
            }
            Signal::Sleep(false) => {
                *self.preparing.lock().unwrap() = None;
                first = u.report(WOKE, 10, "the host woke", json!({ "schema": SCHEMA })).await;
                self.hold_sleep().await;
            }
            Signal::Shutdown(on) => {
                *self.preparing.lock().unwrap() = on.then_some("shutdown");
                if *on {
                    first = u.report(SHUTTING_DOWN, 30, "the host is shutting down", json!({ "schema": SCHEMA })).await;
                }
            }
            _ => {}
        }
        first.and(self.refresh(u).await)
    }

    pub async fn activated(&self, u: &impl Acts, stream: &str) -> Result<(), yoke_sdk::base::Error> {
        if stream != STATUS {
            return Ok(());
        }
        self.flows.store(true, Ordering::Relaxed);
        if self.status.lock().unwrap().body.is_null() {
            self.refresh(u).await?;
        }
        let record = self.status.lock().unwrap().record();
        u.emit(STATUS, record.to_string().into_bytes()).await
    }

    pub fn stopped(&self, stream: &str) {
        if stream == STATUS {
            self.flows.store(false, Ordering::Relaxed);
        }
    }

    pub async fn answer(&self, u: &impl Acts, query: &str, payload: &[u8]) -> Result<Vec<u8>, Error> {
        match query {
            STATUS => {
                let _: NoInput = input(query, payload)?;
                if self.status.lock().unwrap().body.is_null() {
                    let _ = self.refresh(u).await;
                }
                Ok(self.status.lock().unwrap().record().to_string().into_bytes())
            }
            other => Err(Error::Invalid(format!("{other} is not a question of {PLUGIN}"))),
        }
    }

    /// An action logind answered `no` or `na` for is refused before it is asked.
    async fn allowed(&self, action: &str) -> Result<(), Error> {
        let state = self.logind.read().await;
        match state.can.get(action).map(String::as_str) {
            Some("yes") | Some("challenge") => Ok(()),
            Some("no") => Err(Error::Session(SessionError::PermissionDenied(format!("logind does not let this account {action}")))),
            _ => Err(Error::Unsupported(format!("this host cannot {action}"))),
        }
    }

    pub async fn act(&self, u: &impl Acts, command: &str, payload: &[u8]) -> Result<String, Error> {
        let power = |action: &'static str, act: Act, line: &'static str| async move {
            let _: NoInput = input(command, payload)?;
            self.allowed(action).await?;
            self.logind.act(act).await?;
            Ok::<String, Error>(line.to_string())
        };
        match command {
            LOCK => {
                let _: NoInput = input(command, payload)?;
                self.logind.act(Act::Lock).await?;
                Ok(match self.locker_name() {
                    Some(l) => format!("the session is locked by {l}"),
                    None => "logind was asked to lock the session; this Plugin runs no locker of its own".into(),
                })
            }
            UNLOCK => {
                let _: NoInput = input(command, payload)?;
                self.logind.act(Act::Unlock).await?;
                Ok("logind was asked to unlock the session".into())
            }
            LOGOUT => {
                let _: NoInput = input(command, payload)?;
                self.logind.act(Act::Terminate).await?;
                Ok("the session ends".into())
            }
            SUSPEND => power("suspend", Act::Suspend, "the host suspends").await,
            HIBERNATE => power("hibernate", Act::Hibernate, "the host hibernates").await,
            HYBRID_SLEEP => power("hybrid-sleep", Act::HybridSleep, "the host goes to hybrid sleep").await,
            SUSPEND_THEN_HIBERNATE => power("suspend-then-hibernate", Act::SuspendThenHibernate, "the host suspends, then hibernates").await,
            POWEROFF => power("poweroff", Act::PowerOff, "the host powers off").await,
            REBOOT => {
                let i: RebootInput = input(command, payload)?;
                self.allowed("reboot").await?;
                if i.firmware {
                    self.allowed("firmware-setup").await?;
                    self.logind.act(Act::FirmwareSetup(true)).await?;
                }
                self.logind.act(Act::Reboot).await?;
                Ok(if i.firmware { "the host reboots to its firmware's setup".into() } else { "the host reboots".into() })
            }
            LOCKER_SET => {
                let i: LockerInput = input(command, payload)?;
                if !self.options.client_locker {
                    return Err(Error::Unsupported("this Plugin locks with a program of its own, not with a client: it runs without --client-locker".into()));
                }
                self.client_locked.store(i.locked, Ordering::Relaxed);
                self.lock_wanted.store(i.locked, Ordering::Relaxed);
                self.logind.act(Act::LockedHint(i.locked)).await?;
                if i.locked {
                    self.client_up.notify_waiters();
                }
                let _ = self.refresh(u).await;
                Ok(if i.locked { "the client's lock is up".into() } else { "the client's lock was let go".into() })
            }
            KEEP_AWAKE => {
                let i: KeepAwakeInput = input(command, payload)?;
                let line = if i.on {
                    let why = i.why.filter(|w| !w.trim().is_empty()).unwrap_or_else(|| "asked to stay awake".into());
                    let fd = self.logind.inhibit("idle", &why, "block").await?;
                    *self.keep_awake.lock().unwrap() = Some((fd, why));
                    "the host is kept awake".to_string()
                } else {
                    self.keep_awake.lock().unwrap().take();
                    "the host may idle again".to_string()
                };
                let _ = self.refresh(u).await;
                Ok(line)
            }
            other => Err(Error::Invalid(format!("{other} is not a command of {PLUGIN}"))),
        }
    }
}

pub async fn handle(u: &impl Acts, event: &Event, p: &SessionPlugin) -> Result<(), yoke_sdk::base::Error> {
    match event {
        Event::Question(q) if QUERIES.contains(&q.r#type.as_str()) => match p.answer(u, &q.r#type, &q.payload).await {
            Ok(answer) => u.answer(q, answer).await,
            Err(e) => u.fail(q, code(&e), &message(&e)).await,
        },
        Event::Command(c) if COMMANDS.contains(&c.r#type.as_str()) => match p.act(u, &c.r#type, &c.payload).await {
            Ok(line) => u.ack(c, Outcome::Done, &line).await,
            Err(e) => u.ack(c, Outcome::Failed, &format!("{}: {}", code(&e), message(&e))).await,
        },
        _ => Ok(()),
    }
}
