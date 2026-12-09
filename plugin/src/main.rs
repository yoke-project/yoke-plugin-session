//! session: the account's session and the host's power actions as a Yoke Plugin unit.
//!
//!   session [--locker <program> | --client-locker] [--lock-before-sleep]
//!
//! `--locker` names the program run at every lock (hyprlock, swaylock): the Plugin is then the one that
//! listens to logind's lock. `--lock-before-sleep` has the host wait, before it sleeps, for the locker to be
//! up, so that it wakes locked. `--client-locker` has a client of the Plugin, a shell, draw the lock: the
//! status asks for it, and the client says when it is up and when it was let go.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use session::logind::{Act, Logind, Signal, System};
use session::plugin::{declaration, handle, Options, SessionPlugin};
use tokio::sync::broadcast::error::RecvError;
use yoke_sdk::plugin::{start, Event};

/// logind says a property changed several times for one change; it is read again at most this often.
const SETTLE: Duration = Duration::from_millis(150);
/// How long the host waits, before it sleeps, for the locker to draw.
const LOCKER_UP: Duration = Duration::from_millis(1200);
/// How long the host waits, before it sleeps, for a client locker to say its lock is up.
const CLIENT_UP: Duration = Duration::from_millis(2500);

fn options() -> Options {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut o = Options::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--locker" => {
                if let Some(p) = it.next() {
                    o.locker = p.split_whitespace().map(str::to_string).collect();
                }
            }
            "--lock-before-sleep" => o.lock_before_sleep = true,
            "--client-locker" => o.client_locker = true,
            other => eprintln!("session: {other} is not an argument it takes"),
        }
    }
    o
}

/// Runs the locker; its end is sent on `ended`, with whether it unlocked.
fn run_locker(p: &Arc<SessionPlugin>, ended: tokio::sync::mpsc::UnboundedSender<bool>) -> bool {
    let program = &p.options.locker;
    let mut command = tokio::process::Command::new(&program[0]);
    command.args(&program[1..]).kill_on_drop(false);
    // A unit is given a clean environment; a locker reads its configuration under the account's home.
    if std::env::var_os("HOME").is_none() {
        if let Some(home) = home() {
            command.env("HOME", home);
        }
    }
    match command.spawn() {
        Ok(mut child) => {
            p.locker_pid.store(child.id().unwrap_or(1), Ordering::Relaxed);
            tokio::spawn(async move {
                let ok = child.wait().await.map(|s| s.success()).unwrap_or(false);
                let _ = ended.send(ok);
            });
            true
        }
        Err(e) => {
            eprintln!("session: the locker {} does not start: {e}", program[0]);
            false
        }
    }
}

/// The account's home, as the password database states it.
fn home() -> Option<std::path::PathBuf> {
    // SAFETY: getpwuid's record is read at once, before anything else can call it.
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if pw.is_null() || (*pw).pw_dir.is_null() {
            return None;
        }
        let dir = std::ffi::CStr::from_ptr((*pw).pw_dir).to_string_lossy().into_owned();
        Some(dir.into())
    }
}

#[tokio::main]
async fn main() {
    if std::env::args().nth(1).as_deref() == Some("--manifest") {
        print!("{}", declaration().manifest());
        return;
    }
    let options = options();
    let unit = match start(&declaration()).await {
        Ok(unit) => Arc::new(unit),
        Err(err) => {
            eprintln!("session: {err}");
            std::process::exit(1);
        }
    };
    let logind = Arc::new(System::connect().await);
    let mut signals = logind.subscribe();
    let p = SessionPlugin::new(logind.clone() as Arc<dyn Logind>, options);
    let state = logind.read().await;
    let locker = p.options.locker.first().cloned();
    let (grade, line) = match (&state.session, &locker) {
        (None, _) => (50, "logind names no graphical session of this account".to_string()),
        (Some(s), _) if p.options.client_locker => (0, format!("session {} of {}, locked by a client", s.id, s.user)),
        (Some(s), Some(l)) => (0, format!("session {} of {}, locked by {l}", s.id, s.user)),
        (Some(s), None) => (0, format!("session {} of {}, no locker of its own", s.id, s.user)),
    };
    if let Err(err) = unit.health(grade, &line).await {
        eprintln!("session: {err}");
    }
    if let Err(err) = p.refresh(unit.as_ref()).await {
        eprintln!("session: {err}");
    }
    p.hold_sleep().await;
    let (ended_tx, mut ended) = tokio::sync::mpsc::unbounded_channel::<bool>();

    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("session listens for SIGTERM");
    loop {
        tokio::select! {
            event = unit.next() => match event {
                None | Some(Event::Ended(_)) => return,
                Some(Event::Activated(a)) => {
                    if let Err(err) = p.activated(unit.as_ref(), &a.stream).await {
                        eprintln!("session: {err}");
                    }
                }
                Some(Event::Stopped { stream }) => p.stopped(&stream),
                Some(event) => {
                    let (unit, p) = (unit.clone(), p.clone());
                    tokio::spawn(async move {
                        if let Err(err) = handle(unit.as_ref(), &event, &p).await {
                            eprintln!("session: {err}");
                        }
                    });
                }
            },
            signal = signals.recv() => match signal {
                Ok(Signal::Lock) if p.options.client_locker => {
                    p.want_lock();
                    let _ = p.refresh(unit.as_ref()).await;
                }
                Ok(Signal::Unlock) if p.options.client_locker => {
                    p.unwant_lock();
                    let _ = p.refresh(unit.as_ref()).await;
                }
                Ok(Signal::Sleep(true)) if p.options.client_locker => {
                    if p.options.lock_before_sleep && !p.client_locked() {
                        let up = p.client_up.notified();
                        tokio::pin!(up);
                        up.as_mut().enable();
                        p.want_lock();
                        let _ = p.refresh(unit.as_ref()).await;
                        let _ = tokio::time::timeout(CLIENT_UP, up).await;
                    }
                    let _ = p.on_signal(unit.as_ref(), &Signal::Sleep(true)).await;
                    p.release_sleep();
                }
                Ok(Signal::Lock) => {
                    if p.locker_wanted() && run_locker(&p, ended_tx.clone()) {
                        let _ = logind.act(Act::LockedHint(true)).await;
                    }
                    let _ = p.refresh(unit.as_ref()).await;
                }
                Ok(Signal::Unlock) => {
                    let pid = p.locker_pid.load(Ordering::Relaxed);
                    if pid > 1 {
                        // hyprlock and swaylock unlock on SIGUSR1.
                        unsafe { libc::kill(pid as libc::pid_t, libc::SIGUSR1) };
                    }
                    let _ = p.refresh(unit.as_ref()).await;
                }
                Ok(Signal::Sleep(true)) => {
                    if p.options.lock_before_sleep && p.locker_wanted() && run_locker(&p, ended_tx.clone()) {
                        let _ = logind.act(Act::LockedHint(true)).await;
                        tokio::time::sleep(LOCKER_UP).await;
                    }
                    let _ = p.on_signal(unit.as_ref(), &Signal::Sleep(true)).await;
                    p.release_sleep();
                }
                Ok(s @ (Signal::Sleep(false) | Signal::Shutdown(_))) => {
                    let _ = p.on_signal(unit.as_ref(), &s).await;
                }
                Ok(Signal::Changed) | Err(RecvError::Lagged(_)) => {
                    tokio::time::sleep(SETTLE).await;
                    while matches!(signals.try_recv(), Ok(Signal::Changed)) {}
                    let _ = p.refresh(unit.as_ref()).await;
                }
                Err(RecvError::Closed) => {
                    let _ = unit.health(50, "logind went away").await;
                    std::future::pending::<()>().await;
                }
            },
            Some(unlocked) = ended.recv() => {
                p.locker_pid.store(0, Ordering::Relaxed);
                // Ended either way, the locker no longer holds the session: the hint says what the Plugin
                // knows, and a locker that failed is said in the unit's condition.
                let _ = logind.act(Act::LockedHint(false)).await;
                if unlocked {
                    let _ = unit.health(0, "the session was unlocked").await;
                } else {
                    eprintln!("session: the locker ended without unlocking");
                    let _ = unit.health(30, "the locker ended without unlocking: see the unit's log").await;
                }
                let _ = p.refresh(unit.as_ref()).await;
            }
            _ = term.recv() => {
                let _ = unit.close().await;
                while let Some(event) = unit.next().await {
                    if matches!(event, Event::Ended(_)) {
                        break;
                    }
                }
                return;
            }
        }
    }
}
