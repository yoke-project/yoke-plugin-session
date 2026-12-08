//! Bridges the window and the session Plugin, through the interface contract alone.
//!
//! - **Reading.** `session.status` is a stream of changes with a sequence: the panel subscribes first, then
//!   asks it, and drops every frame at or below the sequence it was answered with.
//! - **Acting.** Each button is the command of its name; its acknowledgement is the message at the top.
//! - **The occurrences** — locked, unlocked, sleeping, woke — are shown as they come.

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{json, Value};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel, Weak};
use tokio::runtime::Handle;
use tokio::time::sleep;
use yoke_sdk::interface::subscribed::Carries;
use yoke_sdk::interface::{Attachment, Filter, Options};

use crate::MainWindow;

const STATUS: &str = "session.status";
const AGAIN: Duration = Duration::from_secs(2);

pub struct Shared {
    unit: String,
    attachment: OnceLock<Arc<Attachment>>,
    started: Mutex<Vec<String>>,
}

#[derive(Clone)]
struct Ctx {
    at: Arc<Attachment>,
    unit: String,
    ui: Weak<MainWindow>,
    shared: Arc<Shared>,
}

fn say(ui: &Weak<MainWindow>, msg: impl Into<String>) {
    let m = msg.into();
    // Also on stderr, so that a run nobody looks at — the watch's — can read what the panel showed.
    eprintln!("session-ui: {m}");
    let _ = ui.upgrade_in_event_loop(move |u| u.set_message(m.into()));
}

pub fn start(rt: Handle, address: String, unit: String, ui: &MainWindow) -> Arc<Shared> {
    let shared = Arc::new(Shared { unit: unit.clone(), attachment: OnceLock::new(), started: Mutex::new(Vec::new()) });
    let weak = ui.as_weak();
    let ready: Arc<OnceLock<Ctx>> = Arc::new(OnceLock::new());
    {
        let (ready, rt, weak) = (ready.clone(), rt.clone(), weak.clone());
        ui.on_act(move |command, payload| match ready.get().cloned() {
            Some(c) => {
                rt.spawn(async move {
                    let payload = if payload.is_empty() { json!({}).to_string() } else { payload.to_string() };
                    match c.at.command(&c.unit, &command, payload.as_bytes()).await {
                        Ok(ack) => say(&c.ui, ack.line),
                        Err(e) => say(&c.ui, format!("{command}: {e}")),
                    }
                });
            }
            None => say(&weak, "Not attached to the application yet"),
        });
    }
    let shared2 = shared.clone();
    rt.spawn(async move {
        let at = match Attachment::attach(&address, Options::new()).await {
            Ok(at) => Arc::new(at),
            Err(e) => {
                say(&weak, format!("Cannot attach to {address}: {e}"));
                return;
            }
        };
        let _ = shared2.attachment.set(at.clone());
        let c = Ctx { at, unit, ui: weak, shared: shared2 };
        let _ = ready.set(c.clone());
        say(&c.ui, "Attached");
        tokio::spawn(events(c.clone()));
        follow(c).await;
    });
    shared
}

/// Once the window has closed: the streams this panel started are stopped.
pub async fn finish(shared: Arc<Shared>) {
    let Some(at) = shared.attachment.get() else { return };
    let started = std::mem::take(&mut *shared.started.lock().unwrap());
    for stream in started {
        let _ = tokio::time::timeout(Duration::from_secs(2), at.stop_stream(&shared.unit, &stream)).await;
    }
}

async fn follow(c: Ctx) {
    loop {
        match c.at.subscribe_stream(&c.unit, STATUS).await {
            Ok(mut delivery) => {
                if !delivery.flowing {
                    match c.at.start_stream(&c.unit, STATUS).await {
                        Ok(_) => c.shared.started.lock().unwrap().push(STATUS.to_string()),
                        Err(e) => say(&c.ui, format!("{STATUS} cannot be started: {e}")),
                    }
                }
                let mut seen = 0u64;
                let asked = c.at.ask(&c.unit, STATUS, b"").await.map_err(|e| e.to_string());
                match asked.and_then(|a| serde_json::from_slice::<Value>(&a).map_err(|e| e.to_string())) {
                    Ok(v) => {
                        seen = v["sequence"].as_u64().unwrap_or(0);
                        show(&c, &v);
                    }
                    Err(e) => say(&c.ui, format!("{STATUS} cannot be asked: {e}")),
                }
                while let Ok(Some(frame)) = delivery.next().await {
                    let Ok(v) = serde_json::from_slice::<Value>(&frame.payload) else { continue };
                    let sequence = v["sequence"].as_u64().unwrap_or(0);
                    if sequence > seen {
                        seen = sequence;
                        show(&c, &v);
                    }
                }
            }
            Err(e) => say(&c.ui, format!("{STATUS} cannot be subscribed to: {e}")),
        }
        sleep(AGAIN).await;
    }
}

fn show(c: &Ctx, v: &Value) {
    let s = |v: &Value| v.as_str().unwrap_or("").to_string();
    let session = match v["session"].as_object() {
        Some(o) => format!(
            "Session {} of {} · {} on {} · {}",
            s(&o["id"]), s(&o["user"]), s(&o["type"]), s(&o["seat"]),
            if o["active"].as_bool().unwrap_or(false) { "active" } else { "not active" }
        ),
        None => "logind names no graphical session of this account".into(),
    };
    let can: Vec<SharedString> = v["can"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, a)| SharedString::from(format!("{k}: {}", a.as_str().unwrap_or("?"))))
        .collect();
    let inhibitors: Vec<SharedString> = v["inhibitors"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|i| SharedString::from(format!("{} · {} ({}) · {}", s(&i["who"]), s(&i["what"]), s(&i["mode"]), s(&i["why"]))))
        .collect();
    let locked = v["locked"].as_bool().unwrap_or(false);
    let awake = v["keep_awake"].as_bool().unwrap_or(false);
    let locker = v["locker"].as_str().map(|l| format!("locked by {l}")).unwrap_or_else(|| "no locker of its own".into());
    let _ = c.ui.upgrade_in_event_loop(move |u| {
        u.set_session(session.into());
        u.set_locked(locked);
        u.set_keep_awake(awake);
        u.set_locker(locker.into());
        u.set_can(ModelRc::new(VecModel::from(can)));
        u.set_inhibitors(ModelRc::new(VecModel::from(inhibitors)));
        if u.get_message() == "Attached" {
            u.set_message("Ready".into());
        }
    });
}

async fn events(c: Ctx) {
    let filter = Filter { subject_kind: "unit".into(), subject_identity: c.unit.clone(), ..Default::default() };
    let Ok(mut sub) = c.at.subscribe(filter).await else { return };
    while let Ok(Some(sub)) = sub.next().await {
        if let Some(Carries::Event(e)) = sub.carries {
            if e.occurrence.starts_with("session.") {
                say(&c.ui, if e.line.is_empty() { e.occurrence.clone() } else { e.line.clone() });
            }
        }
    }
}
