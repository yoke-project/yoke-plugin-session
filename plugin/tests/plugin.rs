//! The Plugin against a logind of its own, and a recorder for the Core.

use std::collections::BTreeMap;
use std::os::fd::OwnedFd;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use session::logind::{Act, Inhibitor, Logind, Session, SessionError, Signal, State};
use session::plugin::*;
use tokio::sync::broadcast;
use yoke_sdk::plugin::{Command, Event, Outcome, Question};

#[derive(Default)]
struct Core {
    said: Mutex<Vec<String>>,
}

impl Core {
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.said.lock().unwrap())
    }
}

impl Acts for Core {
    async fn answer(&self, _q: &Question, payload: Vec<u8>) -> Result<(), yoke_sdk::base::Error> {
        self.said.lock().unwrap().push(format!("answer {}", String::from_utf8_lossy(&payload)));
        Ok(())
    }
    async fn fail(&self, _q: &Question, code: &str, message: &str) -> Result<(), yoke_sdk::base::Error> {
        self.said.lock().unwrap().push(format!("fail {code}: {message}"));
        Ok(())
    }
    async fn ack(&self, _c: &Command, outcome: Outcome, line: &str) -> Result<(), yoke_sdk::base::Error> {
        self.said.lock().unwrap().push(format!("ack {outcome:?} {line}"));
        Ok(())
    }
    async fn report(&self, occurrence: &str, severity: u8, line: &str, detail: Value) -> Result<(), yoke_sdk::base::Error> {
        self.said.lock().unwrap().push(format!("report {occurrence} {severity} {line} {detail}"));
        Ok(())
    }
    async fn emit(&self, stream: &str, payload: Vec<u8>) -> Result<(), yoke_sdk::base::Error> {
        self.said.lock().unwrap().push(format!("emit {stream} {}", String::from_utf8_lossy(&payload)));
        Ok(())
    }
}

/// A logind that answers from a state the test sets, and records what it is asked to do.
struct Fake {
    state: Mutex<State>,
    acts: Mutex<Vec<String>>,
    inhibited: Mutex<Vec<String>>,
    signals: broadcast::Sender<Signal>,
}

impl Fake {
    fn new(can: &[(&str, &str)]) -> Arc<Fake> {
        let can: BTreeMap<String, String> = can.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        let session = Session { id: "2".into(), user: "me".into(), kind: "wayland".into(), class: "user".into(), desktop: "Hyprland".into(), seat: "seat0".into(), tty: "tty1".into(), active: true, since: 1000, ..Default::default() };
        let inhibitors = vec![Inhibitor { what: "sleep".into(), who: "NetworkManager".into(), why: "NetworkManager needs to turn off networks".into(), mode: "delay".into(), uid: 0, pid: 900 }];
        Arc::new(Fake {
            state: Mutex::new(State { session: Some(session), can, inhibitors }),
            acts: Mutex::default(),
            inhibited: Mutex::default(),
            signals: broadcast::channel(4).0,
        })
    }
}

#[async_trait::async_trait]
impl Logind for Fake {
    async fn read(&self) -> State {
        self.state.lock().unwrap().clone()
    }
    async fn act(&self, act: Act) -> Result<(), SessionError> {
        if act == Act::Hibernate {
            return Err(SessionError::PermissionDenied("logind refused: Interactive authentication required.".into()));
        }
        self.acts.lock().unwrap().push(format!("{act:?}"));
        Ok(())
    }
    async fn inhibit(&self, what: &str, why: &str, mode: &str) -> Result<OwnedFd, SessionError> {
        self.inhibited.lock().unwrap().push(format!("{what} {mode} {why}"));
        Ok(std::fs::File::open("/dev/null").unwrap().into())
    }
    fn subscribe(&self) -> broadcast::Receiver<Signal> {
        self.signals.subscribe()
    }
}

fn question(r#type: &str) -> Event {
    Event::Question(Question {
        id: "q-1".into(),
        r#type: r#type.into(),
        payload: b"{}".to_vec(),
        asker: "channel:shell".into(),
        deadline: std::time::UNIX_EPOCH,
        chain: "0".repeat(32),
    })
}

fn command(r#type: &str, payload: Value) -> Event {
    Event::Command(Command { id: "c-1".into(), r#type: r#type.into(), payload: payload.to_string().into_bytes() })
}

const ALL: [(&str, &str); 7] = [
    ("poweroff", "yes"), ("reboot", "yes"), ("suspend", "yes"), ("hibernate", "challenge"),
    ("hybrid-sleep", "no"), ("suspend-then-hibernate", "na"), ("firmware-setup", "yes"),
];

#[tokio::test]
async fn the_status_states_the_session_what_it_may_do_and_what_holds_the_host() {
    let fake = Fake::new(&ALL);
    let p = SessionPlugin::new(fake.clone(), Options { locker: vec!["/usr/bin/hyprlock".into()], lock_before_sleep: true, ..Default::default() });
    let core = Core::default();
    handle(&core, &question(STATUS), &p).await.unwrap();
    let said = core.take();
    let v: Value = serde_json::from_str(said[0].strip_prefix("answer ").unwrap()).unwrap();
    assert_eq!(v["schema"], 1);
    assert_eq!(v["sequence"], 1);
    assert_eq!(v["session"]["id"], "2");
    assert_eq!(v["session"]["desktop"], "Hyprland");
    assert_eq!(v["locked"], false);
    assert_eq!(v["can"]["suspend"], "yes");
    assert_eq!(v["can"]["hybrid-sleep"], "no");
    assert_eq!(v["inhibitors"][0]["who"], "NetworkManager");
    assert_eq!(v["keep_awake"], false);
    assert_eq!(v["locker"], "hyprlock");
}

#[tokio::test]
async fn an_action_logind_refuses_is_refused_before_it_is_asked() {
    let fake = Fake::new(&ALL);
    let p = SessionPlugin::new(fake.clone(), Options::default());
    let core = Core::default();
    for c in [SUSPEND, HYBRID_SLEEP, SUSPEND_THEN_HIBERNATE, HIBERNATE, POWEROFF] {
        handle(&core, &command(c, json!({})), &p).await.unwrap();
    }
    assert_eq!(core.take(), [
        "ack Done the host suspends",
        "ack Failed permission_denied: logind does not let this account hybrid-sleep",
        "ack Failed unsupported: this host cannot suspend-then-hibernate",
        "ack Failed permission_denied: logind refused: Interactive authentication required.",
        "ack Done the host powers off",
    ]);
    assert_eq!(*fake.acts.lock().unwrap(), ["Suspend", "PowerOff"]);
}

#[tokio::test]
async fn a_reboot_to_the_firmware_sets_the_flag_first() {
    let fake = Fake::new(&ALL);
    let p = SessionPlugin::new(fake.clone(), Options::default());
    let core = Core::default();
    handle(&core, &command(REBOOT, json!({ "firmware": true })), &p).await.unwrap();
    handle(&core, &command(REBOOT, json!({ "now": true })), &p).await.unwrap();
    let said = core.take();
    assert_eq!(said[0], "ack Done the host reboots to its firmware's setup");
    assert!(said[1].starts_with("ack Failed invalid: the payload is not what session.reboot takes"), "{said:?}");
    assert_eq!(*fake.acts.lock().unwrap(), ["FirmwareSetup(true)", "Reboot"]);
}

#[tokio::test]
async fn kept_awake_the_host_holds_an_idle_inhibitor_and_says_so() {
    let fake = Fake::new(&ALL);
    let p = SessionPlugin::new(fake.clone(), Options::default());
    let core = Core::default();
    p.activated(&core, STATUS).await.unwrap();
    core.take();
    handle(&core, &command(KEEP_AWAKE, json!({ "on": true, "why": "a presentation" })), &p).await.unwrap();
    let said = core.take();
    assert!(said.iter().any(|s| s.starts_with("emit session.status") && s.contains("\"keep_awake\":true") && s.contains("a presentation")), "{said:?}");
    assert_eq!(said.last().unwrap(), "ack Done the host is kept awake");
    assert_eq!(*fake.inhibited.lock().unwrap(), ["idle block a presentation"]);
    handle(&core, &command(KEEP_AWAKE, json!({ "on": false })), &p).await.unwrap();
    let said = core.take();
    assert!(said.iter().any(|s| s.contains("\"keep_awake\":false")), "{said:?}");
}

#[tokio::test]
async fn a_lock_says_who_locks_and_the_lock_changing_is_reported() {
    let fake = Fake::new(&ALL);
    let p = SessionPlugin::new(fake.clone(), Options::default());
    let core = Core::default();
    p.refresh(&core).await.unwrap();
    handle(&core, &command(LOCK, json!({})), &p).await.unwrap();
    assert_eq!(core.take(), ["ack Done logind was asked to lock the session; this Plugin runs no locker of its own"]);
    fake.state.lock().unwrap().session.as_mut().unwrap().locked = true;
    p.refresh(&core).await.unwrap();
    let said = core.take();
    assert!(said.iter().any(|s| s.starts_with("report session.locked 10 the session is locked")), "{said:?}");
    fake.state.lock().unwrap().session.as_mut().unwrap().locked = false;
    p.refresh(&core).await.unwrap();
    assert!(core.take().iter().any(|s| s.starts_with("report session.unlocked")));
}

#[tokio::test]
async fn sleep_and_shutdown_are_reported_and_the_delay_taken_again_on_waking() {
    let fake = Fake::new(&ALL);
    let p = SessionPlugin::new(fake.clone(), Options { locker: vec!["hyprlock".into()], lock_before_sleep: true, ..Default::default() });
    let core = Core::default();
    p.hold_sleep().await;
    assert_eq!(fake.inhibited.lock().unwrap().len(), 1);
    p.on_signal(&core, &Signal::Sleep(true)).await.unwrap();
    p.release_sleep();
    p.on_signal(&core, &Signal::Sleep(false)).await.unwrap();
    p.on_signal(&core, &Signal::Shutdown(true)).await.unwrap();
    let said: Vec<String> = core.take().into_iter().filter(|s| s.starts_with("report")).collect();
    assert_eq!(said.len(), 3, "{said:?}");
    assert!(said[0].starts_with("report session.sleeping 10 the host is going to sleep"));
    assert!(said[1].starts_with("report session.woke 10 the host woke"));
    assert!(said[2].starts_with("report session.shutting-down 30"));
    assert_eq!(*fake.inhibited.lock().unwrap(), ["sleep delay the screen is locked before the host sleeps"; 2]);
}

#[test]
fn the_manifest_needs_the_display_for_the_locker() {
    let m = declaration().manifest();
    assert!(m.contains("needs:\n  - display"), "{m}");
    for c in ["command.session.suspend.accept", "event.session.locked.report", "stream.session.status.publish"] {
        assert!(m.contains(c), "{m}");
    }
}

#[tokio::test]
async fn a_client_locker_is_asked_through_the_status_and_says_when_it_is_up() {
    let fake = Fake::new(&ALL);
    let p = SessionPlugin::new(fake.clone(), Options { client_locker: true, lock_before_sleep: true, ..Default::default() });
    let core = Core::default();
    p.activated(&core, STATUS).await.unwrap();
    core.take();
    assert!(p.want_lock());
    p.refresh(&core).await.unwrap();
    let said = core.take();
    assert!(said.iter().any(|s| s.contains("\"lock_wanted\":true") && s.contains("\"locker\":\"client\"")), "{said:?}");
    let ok = handle(&core, &command(LOCKER_SET, json!({ "locked": true })), &p).await;
    assert!(ok.is_ok());
    let said = core.take();
    assert!(said.iter().any(|s| s.starts_with("report session.locked")), "{said:?}");
    assert!(said.iter().any(|s| s == "ack Done the client's lock is up"), "{said:?}");
    assert!(fake.acts.lock().unwrap().iter().any(|a| a == "LockedHint(true)"));
    // Locked already: logind's lock asks nothing more.
    assert!(!p.want_lock());
    handle(&core, &command(LOCKER_SET, json!({ "locked": false })), &p).await.unwrap();
    let said = core.take();
    assert!(said.iter().any(|s| s.starts_with("report session.unlocked")), "{said:?}");
    assert!(said.iter().any(|s| s.contains("\"lock_wanted\":false")), "{said:?}");
}

#[tokio::test]
async fn without_a_client_locker_the_client_cannot_say_it_locked() {
    let fake = Fake::new(&ALL);
    let p = SessionPlugin::new(fake.clone(), Options::default());
    let core = Core::default();
    handle(&core, &command(LOCKER_SET, json!({ "locked": true })), &p).await.unwrap();
    assert!(core.take()[0].starts_with("ack Failed unsupported"));
}
