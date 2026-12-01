use super::{Shared, StatusQuery, clock_ns, status, submit, tx, STOP_RUNTIME};
use axum::{
    Json,
    extract::{ConnectInfo, Query, State, ws::{Message, WebSocket, WebSocketUpgrade}},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use std::{
    fs::OpenOptions,
    io::{BufRead, BufReader, Write},
    net::SocketAddr,
    os::unix::fs::OpenOptionsExt,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}},
    time::{Duration, Instant},
};
use tokio::sync::watch;

#[derive(Clone)]
struct Pending {
    ticket: u64,
    event: Value,
}

#[derive(Default)]
struct Owner {
    connected: bool,
    serial: u64,
    ticket: Option<u64>,
    ack: Option<String>,
}

pub(super) struct Transport {
    pub(super) switched: AtomicBool,
    owner: Mutex<Owner>,
    route: watch::Sender<Option<Pending>>,
}

impl Transport {
    pub(super) fn new() -> Self {
        Self {
            switched: AtomicBool::new(false),
            owner: Mutex::new(Owner::default()),
            route: watch::channel(None).0,
        }
    }

    fn claim(&self) -> Option<u64> {
        let mut owner = self.owner.lock().unwrap();
        if owner.connected { return None; }
        owner.connected = true;
        owner.serial += 1;
        self.switched.store(true, Ordering::Release);
        Some(owner.serial)
    }

    fn close(&self) {
        let mut owner = self.owner.lock().unwrap();
        owner.connected = false;
        owner.ticket = None;
        owner.ack = None;
        self.route.send_replace(None);
    }

    pub(super) fn offer(&self, event: Value) -> Option<u64> {
        let mut owner = self.owner.lock().unwrap();
        if !owner.connected { return None; }
        owner.serial += 1;
        let ticket = owner.serial;
        owner.ticket = Some(ticket);
        owner.ack = None;
        self.route.send_replace(Some(Pending { ticket, event }));
        Some(ticket)
    }

    fn reply(&self, ticket: u64, ack: &str) {
        let mut owner = self.owner.lock().unwrap();
        if owner.ticket == Some(ticket) && ack.len() <= 256 && ack.is_ascii() {
            owner.ack = Some(ack.to_owned());
        }
    }

    pub(super) fn take_ack(&self, ticket: u64) -> Option<String> {
        let mut owner = self.owner.lock().unwrap();
        if owner.ticket != Some(ticket) { return None; }
        owner.ack.take()
    }
}

// Keep the stock watchdog independent of the control process. Its input is
// the same FIFO populated by the local MQTT subscriber on existing images.
struct Lease {
    host: String,
    seq: u64,
    active: bool,
    decisions: Arc<Mutex<Option<(Instant, Value)>>>,
    subscriber: Child,
}

impl Lease {
    fn new(serial: u64) -> std::io::Result<Self> {
        let mut subscriber = Command::new("mosquitto_sub")
            .args(["-h", "127.0.0.1", "-t", "state/goofy/lease"])
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
        let stdout = subscriber.stdout.take().unwrap();
        let decisions = Arc::new(Mutex::new(None));
        let reader = decisions.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(value) = serde_json::from_str(&line) {
                    *reader.lock().unwrap() = Some((Instant::now(), value));
                }
            }
            *reader.lock().unwrap() = None;
        });
        Ok(Self {
            host: format!("ws-{:x}-{serial:x}", std::process::id()),
            seq: 0,
            active: false,
            decisions,
            subscriber,
        })
    }

    fn heartbeat(&mut self, release: bool) -> std::io::Result<()> {
        let mut fifo = OpenOptions::new().write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW).open("/run/goofy/hb.fifo")?;
        if !std::os::unix::fs::FileTypeExt::is_fifo(&fifo.metadata()?.file_type()) {
            return Err(std::io::Error::other("lease input is not a FIFO"));
        }
        self.seq += 1;
        let line = format!("{{\"host\":\"{}\",\"seq\":{},\"release\":{release}}}\n",
                           self.host, self.seq);
        fifo.write_all(line.as_bytes())?;
        self.active = !release;
        Ok(())
    }

    fn state(&self) -> Option<Value> {
        self.decisions.lock().unwrap().as_ref()
            .filter(|(at, v)| at.elapsed() < Duration::from_secs(2)
                && v["alive"] == true && v["enforce"] == 1)
            .map(|(_, v)| v.clone())
    }

    fn update(&mut self, wanted: bool) -> Value {
        let state = self.state();
        let available = state.as_ref().is_some_and(|v|
            v["lease"] == 0 || v["host"] == self.host.as_str());
        let held = state.as_ref().is_some_and(|v| v["lease"] == 1
            && v["host"] == self.host.as_str() && v["released"] == 0);
        let sent = if wanted && available {
            self.heartbeat(false).is_ok()
        } else {
            if !wanted { self.release(); }
            false
        };
        json!({"op":"lease", "ready":held && sent && tx::lease_is_live(), "board":state})
    }

    fn release(&mut self) {
        if self.active && self.state().is_none_or(|v| v["host"] == self.host.as_str() || v["lease"] == 0) {
            let _ = self.heartbeat(true);
        }
        self.active = false;
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.release();
        let _ = self.subscriber.kill();
        let _ = self.subscriber.wait();
    }
}

pub(super) async fn upgrade(
    State(shared): State<Arc<Shared>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    ws: WebSocketUpgrade,
) -> Response {
    if peer.ip() != shared.controller_ip {
        return StatusCode::FORBIDDEN.into_response();
    }
    ws.max_message_size(1024 * 1024).max_frame_size(1024 * 1024)
        .on_upgrade(move |mut ws| async move {
            let Some(serial) = shared.transport.claim() else { return };
            run(&mut ws, &shared, serial).await;
            shared.transport.close();
        })
}

async fn send(ws: &mut WebSocket, value: Value) -> bool {
    tokio::time::timeout(Duration::from_secs(1), ws.send(Message::Text(value.to_string().into())))
        .await.is_ok_and(|r| r.is_ok())
}

async fn run(ws: &mut WebSocket, shared: &Arc<Shared>, serial: u64) {
    let mut routes = shared.transport.route.subscribe();
    routes.mark_changed();
    let mut lease = None;
    let mut shutdown = tokio::time::interval(Duration::from_secs(1));
    loop {
        let outgoing = tokio::select! {
            _ = shutdown.tick() => {
                if STOP_RUNTIME.load(Ordering::Acquire) { break; }
                continue;
            }
            changed = routes.changed() => {
                if changed.is_err() { break; }
                let event = routes.borrow_and_update().clone();
                let Some(event) = event else { continue };
                if !send(ws, json!({"op":"route", "ticket":event.ticket, "event":event.event})).await { break; }
                let mut inbox = shared.inbox.lock().unwrap();
                let pending = &mut inbox.route_pending;
                if pending["detected_arm_ns"] == event.event["detected_arm_ns"]
                    && pending["attempt"] == event.event["attempt"] {
                    pending["sent_arm_ns"] = json!(clock_ns().to_string());
                }
                continue;
            }
            message = ws.recv() => {
                let request = match message {
                    Some(Ok(Message::Text(text))) => serde_json::from_str::<Value>(text.as_str()),
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => continue,
                };
                let Ok(request) = request else { break };
                match request["op"].as_str() {
                    Some("ack") => {
                        if let (Some(ticket), Some(line)) = (request["ticket"].as_u64(), request["line"].as_str()) {
                            shared.transport.reply(ticket, line);
                        }
                        continue;
                    }
                    Some("lease") => {
                        let Some(wanted) = request["wanted"].as_bool() else { break };
                        if wanted && lease.is_none() { lease = Lease::new(serial).ok(); }
                        lease.as_mut().map_or_else(|| json!({"op":"lease","ready":false}),
                            |lease| lease.update(wanted))
                    }
                    Some("status") => {
                        let Some(id) = request["id"].as_u64() else { break };
                        let map_ref = request["map_ref"].as_str().map(str::to_owned);
                        let Json(body) = status(State(shared.clone()), Query(StatusQuery { map_ref })).await;
                        json!({"op":"response", "id":id, "status":200, "body":body})
                    }
                    Some("command") => {
                        let Some(id) = request["id"].as_u64() else { break };
                        let mut request = request;
                        let (code, Json(body)) = submit(State(shared.clone()), Json(request["body"].take())).await;
                        json!({"op":"response", "id":id, "status":code.as_u16(), "body":body})
                    }
                    _ => break,
                }
            }
        };
        if !send(ws, outgoing).await { break; }
    }
}
