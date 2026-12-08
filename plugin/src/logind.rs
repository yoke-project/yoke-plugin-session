//! systemd-logind over the system bus: the account's graphical session, what the host lets it do, who
//! holds the host back from sleeping or idling, and the signals that say any of it changed.
//!
//! The Plugin runs under the Core, in no session of its own; the session it speaks of is the one logind
//! names as the account's display (`/org/freedesktop/login1/user/self`, its `Display`). polkit lets a
//! process of an account with an active local session do what the session may: the answers of `Can*` are
//! asked as this process, and are what it may do.

use std::collections::BTreeMap;
use std::os::fd::OwnedFd;

use async_trait::async_trait;
use futures_util::StreamExt;
use tokio::sync::broadcast;
use zvariant::{OwnedObjectPath, OwnedValue};

const LOGIND: &str = "org.freedesktop.login1";
const MANAGER_PATH: &str = "/org/freedesktop/login1";
const MANAGER: &str = "org.freedesktop.login1.Manager";
const SESSION: &str = "org.freedesktop.login1.Session";

#[derive(Debug, Clone, PartialEq)]
pub enum SessionError {
    /// logind is not on the bus, or there is no graphical session.
    Unavailable(String),
    /// logind or polkit said no.
    PermissionDenied(String),
    /// Something holds the host back: an inhibitor in block mode.
    Inhibited(String),
    Bus(String),
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SessionError::Unavailable(m) | SessionError::PermissionDenied(m) | SessionError::Inhibited(m) | SessionError::Bus(m) => {
                write!(f, "{m}")
            }
        }
    }
}

impl From<zbus::Error> for SessionError {
    fn from(e: zbus::Error) -> Self {
        let s = e.to_string();
        if s.contains("AccessDenied") || s.contains("NotAuthorized") || s.contains("InteractiveAuthorizationRequired") {
            SessionError::PermissionDenied(format!("logind refused: {s}"))
        } else if s.contains("inhibit") || s.contains("Inhibit") {
            SessionError::Inhibited(s)
        } else {
            SessionError::Bus(s)
        }
    }
}

impl From<zbus::fdo::Error> for SessionError {
    fn from(e: zbus::fdo::Error) -> Self {
        SessionError::from(zbus::Error::from(e))
    }
}

/// The account's graphical session.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Session {
    pub id: String,
    pub user: String,
    /// `wayland`, `x11`, `tty`.
    pub kind: String,
    pub class: String,
    pub desktop: String,
    pub seat: String,
    pub tty: String,
    pub remote: bool,
    pub active: bool,
    pub locked: bool,
    pub idle: bool,
    /// Milliseconds since the epoch; zero while not idle.
    pub idle_since: u64,
    /// When the session began, milliseconds since the epoch.
    pub since: u64,
}

/// One thing holding the host back.
#[derive(Debug, Clone, PartialEq)]
pub struct Inhibitor {
    /// `sleep`, `idle`, `shutdown`, `handle-lid-switch`…, colon-separated.
    pub what: String,
    pub who: String,
    pub why: String,
    /// `block` or `delay`.
    pub mode: String,
    pub uid: u32,
    pub pid: u32,
}

/// Everything read at once.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct State {
    pub session: Option<Session>,
    /// By action — `poweroff`, `reboot`, `suspend`, `hibernate`, `hybrid-sleep`, `suspend-then-hibernate`,
    /// `firmware-setup` — logind's answer: `yes`, `no`, `challenge` or `na`.
    pub can: BTreeMap<String, String>,
    pub inhibitors: Vec<Inhibitor>,
}

pub const ACTIONS: [(&str, &str); 7] = [
    ("poweroff", "CanPowerOff"),
    ("reboot", "CanReboot"),
    ("suspend", "CanSuspend"),
    ("hibernate", "CanHibernate"),
    ("hybrid-sleep", "CanHybridSleep"),
    ("suspend-then-hibernate", "CanSuspendThenHibernate"),
    ("firmware-setup", "CanRebootToFirmwareSetup"),
];

/// What the Plugin asks logind to do.
#[derive(Debug, Clone, PartialEq)]
pub enum Act {
    Lock,
    Unlock,
    Terminate,
    PowerOff,
    Reboot,
    Suspend,
    Hibernate,
    HybridSleep,
    SuspendThenHibernate,
    /// The next boot goes to the firmware's setup.
    FirmwareSetup(bool),
    LockedHint(bool),
}

/// What logind said, without what: the caller reads again, or acts.
#[derive(Debug, Clone, PartialEq)]
pub enum Signal {
    Changed,
    Lock,
    Unlock,
    Sleep(bool),
    Shutdown(bool),
}

#[async_trait]
pub trait Logind: Send + Sync + 'static {
    async fn read(&self) -> State;
    async fn act(&self, act: Act) -> Result<(), SessionError>;
    /// Takes an inhibitor: held while the descriptor is.
    async fn inhibit(&self, what: &str, why: &str, mode: &str) -> Result<OwnedFd, SessionError>;
    fn subscribe(&self) -> broadcast::Receiver<Signal>;
}

fn get<T: TryFrom<OwnedValue>>(m: &std::collections::HashMap<String, OwnedValue>, key: &str) -> Option<T> {
    m.get(key).and_then(|v| v.try_clone().ok()).and_then(|v| T::try_from(v).ok())
}

fn ms(usec: u64) -> u64 {
    usec / 1000
}

pub struct System {
    conn: Option<zbus::Connection>,
    signals: broadcast::Sender<Signal>,
}

impl System {
    pub async fn connect() -> System {
        let (signals, _) = broadcast::channel(32);
        let conn = zbus::Connection::system().await.ok();
        if let Some(c) = &conn {
            let (c, tx) = (c.clone(), signals.clone());
            tokio::spawn(async move {
                let _ = listen(c, tx).await;
            });
        }
        System { conn, signals }
    }

    async fn session_path(&self) -> Result<String, SessionError> {
        let conn = self.conn.as_ref().ok_or_else(|| SessionError::Unavailable("no system bus".into()))?;
        let user = zbus::Proxy::new(conn, LOGIND, "/org/freedesktop/login1/user/self", "org.freedesktop.login1.User").await?;
        let (_, path): (String, OwnedObjectPath) =
            user.get_property("Display").await.map_err(|e| SessionError::Unavailable(format!("logind knows no session of this account: {e}")))?;
        if path.as_str() == "/" {
            return Err(SessionError::Unavailable("the account has no graphical session".into()));
        }
        Ok(path.to_string())
    }

    async fn session(&self) -> Result<Session, SessionError> {
        let conn = self.conn.as_ref().ok_or_else(|| SessionError::Unavailable("no system bus".into()))?;
        let path = self.session_path().await?;
        let props = zbus::fdo::PropertiesProxy::builder(conn).destination(LOGIND)?.path(path.as_str())?.build().await?;
        let m = props.get_all(zbus::names::InterfaceName::try_from(SESSION).map_err(|e| SessionError::Bus(e.to_string()))?).await?;
        let seat: Option<(String, OwnedObjectPath)> = get(&m, "Seat");
        Ok(Session {
            id: get(&m, "Id").unwrap_or_default(),
            user: get(&m, "Name").unwrap_or_default(),
            kind: get(&m, "Type").unwrap_or_default(),
            class: get(&m, "Class").unwrap_or_default(),
            desktop: get(&m, "Desktop").unwrap_or_default(),
            seat: seat.map(|s| s.0).unwrap_or_default(),
            tty: get(&m, "TTY").unwrap_or_default(),
            remote: get(&m, "Remote").unwrap_or(false),
            active: get(&m, "Active").unwrap_or(false),
            locked: get(&m, "LockedHint").unwrap_or(false),
            idle: get(&m, "IdleHint").unwrap_or(false),
            idle_since: ms(get(&m, "IdleSinceHint").unwrap_or(0)),
            since: ms(get(&m, "Timestamp").unwrap_or(0)),
        })
    }

    async fn manager(&self) -> Result<zbus::Proxy<'static>, SessionError> {
        let conn = self.conn.as_ref().ok_or_else(|| SessionError::Unavailable("no system bus".into()))?;
        Ok(zbus::Proxy::new(conn, LOGIND, MANAGER_PATH, MANAGER).await?)
    }
}

/// Every signal logind sends under its path, sorted into what the Plugin acts on and "something changed".
async fn listen(conn: zbus::Connection, tx: broadcast::Sender<Signal>) -> zbus::Result<()> {
    let rule = zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal).sender(LOGIND)?.path_namespace(MANAGER_PATH)?.build();
    let mut stream = zbus::MessageStream::for_match_rule(rule, &conn, None).await?;
    while let Some(Ok(msg)) = stream.next().await {
        let header = msg.header();
        let member = header.member().map(|m| m.to_string()).unwrap_or_default();
        let signal = match member.as_str() {
            "Lock" => Signal::Lock,
            "Unlock" => Signal::Unlock,
            "PrepareForSleep" => Signal::Sleep(msg.body().deserialize::<bool>().unwrap_or(false)),
            "PrepareForShutdown" => Signal::Shutdown(msg.body().deserialize::<bool>().unwrap_or(false)),
            _ => Signal::Changed,
        };
        let _ = tx.send(signal);
    }
    Ok(())
}

#[async_trait]
impl Logind for System {
    async fn read(&self) -> State {
        let mut state = State { session: self.session().await.ok(), ..Default::default() };
        let manager = self.manager().await.ok();
        for (action, method) in ACTIONS {
            let answer = match &manager {
                Some(m) => m.call::<_, _, String>(method, &()).await.unwrap_or_else(|_| "na".into()),
                None => "na".into(),
            };
            state.can.insert(action.into(), answer);
        }
        if let Some(m) = &manager {
            if let Ok(list) = m.call::<_, _, Vec<(String, String, String, String, u32, u32)>>("ListInhibitors", &()).await {
                state.inhibitors = list
                    .into_iter()
                    .map(|(what, who, why, mode, uid, pid)| Inhibitor { what, who, why, mode, uid, pid })
                    .collect();
            }
        }
        state
    }

    async fn act(&self, act: Act) -> Result<(), SessionError> {
        let m = self.manager().await?;
        let id = || async { self.session().await.map(|s| s.id) };
        match act {
            Act::Lock => m.call::<_, _, ()>("LockSession", &(id().await?)).await?,
            Act::Unlock => m.call::<_, _, ()>("UnlockSession", &(id().await?)).await?,
            Act::Terminate => m.call::<_, _, ()>("TerminateSession", &(id().await?)).await?,
            Act::PowerOff => m.call::<_, _, ()>("PowerOff", &(false)).await?,
            Act::Reboot => m.call::<_, _, ()>("Reboot", &(false)).await?,
            Act::Suspend => m.call::<_, _, ()>("Suspend", &(false)).await?,
            Act::Hibernate => m.call::<_, _, ()>("Hibernate", &(false)).await?,
            Act::HybridSleep => m.call::<_, _, ()>("HybridSleep", &(false)).await?,
            Act::SuspendThenHibernate => m.call::<_, _, ()>("SuspendThenHibernate", &(false)).await?,
            Act::FirmwareSetup(on) => m.call::<_, _, ()>("SetRebootToFirmwareSetup", &(on)).await?,
            Act::LockedHint(on) => {
                let conn = self.conn.as_ref().ok_or_else(|| SessionError::Unavailable("no system bus".into()))?;
                let path = self.session_path().await?;
                let s = zbus::Proxy::new(conn, LOGIND, path, SESSION).await?;
                s.call::<_, _, ()>("SetLockedHint", &(on)).await?
            }
        }
        Ok(())
    }

    async fn inhibit(&self, what: &str, why: &str, mode: &str) -> Result<OwnedFd, SessionError> {
        let m = self.manager().await?;
        let fd: zvariant::OwnedFd = m.call("Inhibit", &(what, "com.yoke.session", why, mode)).await?;
        Ok(fd.into())
    }

    fn subscribe(&self) -> broadcast::Receiver<Signal> {
        self.signals.subscribe()
    }
}
