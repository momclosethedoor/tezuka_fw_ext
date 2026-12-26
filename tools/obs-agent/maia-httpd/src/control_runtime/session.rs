use super::{Shared, StatusQuery, clock_ns, status, submit, tx, STOP_RUNTIME};
use axum::{Json, extract::{Query, State}};
use bytes::BytesMut;
use serde_json::{Value, json};
use std::{
    fs::OpenOptions,
    io::{BufRead, BufReader, Write},
    os::unix::fs::OpenOptionsExt,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::watch,
};

const MAX_REQUEST: usize = 1024 * 1024;
const MAX_RESPONSE: usize = 4 * 1024 * 1024;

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
    ack: Option<(String, u64)>,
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

    fn reply(&self, ticket: u64, ack: &str, received_ns: u64) {
        let mut owner = self.owner.lock().unwrap();
        if owner.ticket == Some(ticket) && ack.len() <= 256 && ack.is_ascii() {
            owner.ack = Some((ack.to_owned(), received_ns));
        }
    }

    pub(super) fn take_ack(&self, ticket: u64) -> Option<(String, u64)> {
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

pub(super) async fn serve(listener: TcpListener, shared: Arc<Shared>) -> std::io::Result<()> {
    let mut shutdown = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            _ = shutdown.tick() => {
                if STOP_RUNTIME.load(Ordering::Acquire) { return Ok(()); }
            }
            result = listener.accept() => {
                let (mut socket, peer) = result?;
                if peer.ip() != shared.controller_ip || socket.set_nodelay(true).is_err() {
                    continue;
                }
                let Some(serial) = shared.transport.claim() else { continue };
                let shared = shared.clone();
                tokio::spawn(async move {
                    run(&mut socket, &shared, serial).await;
                    shared.transport.close();
                });
            }
        }
    }
}

async fn send(socket: &mut TcpStream, value: Value) -> bool {
    let mut frame = vec![0; 4];
    if serde_json::to_writer(&mut frame, &value).is_err() || frame.len() - 4 > MAX_RESPONSE {
        return false;
    }
    let length = (frame.len() - 4) as u32;
    frame[..4].copy_from_slice(&length.to_le_bytes());
    tokio::time::timeout(Duration::from_secs(1), socket.write_all(&frame))
        .await.is_ok_and(|r| r.is_ok())
}

// read_buf can be cancelled by route readiness without discarding bytes
// already received from the TCP stream.
async fn receive(socket: &mut TcpStream, buffer: &mut BytesMut) -> Option<(u64, Value)> {
    loop {
        if buffer.len() >= 4 {
            let length = u32::from_le_bytes(buffer[..4].try_into().unwrap()) as usize;
            if !(1..=MAX_REQUEST).contains(&length) { return None; }
            if buffer.len() >= length + 4 {
                let received_ns = clock_ns();
                let frame = buffer.split_to(length + 4);
                return serde_json::from_slice(&frame[4..]).ok().map(|value| (received_ns, value));
            }
        }
        if socket.read_buf(buffer).await.ok()? == 0 { return None; }
    }
}

async fn run(socket: &mut TcpStream, shared: &Arc<Shared>, serial: u64) {
    let mut routes = shared.transport.route.subscribe();
    let mut field_done=shared.field_done.subscribe();
    let mut events=field_done.clone();
    let mut push_id:Option<Value>=None;
    let mut waiting:Option<(u64,Option<String>,tokio::time::Instant)>=None;
    routes.mark_changed();
    let mut lease = None;
    let mut input = BytesMut::with_capacity(4096);
    let mut shutdown = tokio::time::interval(Duration::from_secs(1));
    loop {
        let deadline=waiting.as_ref().map(|(_,_,until)|*until);
        let outgoing = tokio::select! {
            // A request opting into FIELD events gets one terminal delta on
            // this connection, after the accepted response. No status clone.
            changed = events.changed(), if push_id.is_some() && deadline.is_none() => {
                if changed.is_err() { break; }
                let id=push_id.take().unwrap();
                let q=shared.inbox.lock().unwrap();
                let a=&q.actual;
                let applied=q.applied_id==id;
                if !applied && q.failed_id!=id {
                    push_id=Some(id);
                    continue;
                }
                json!({"op":"field","id":id,"applied":applied,
                    "boot":a["boot"],"generation":a["generation"],"run":a["dma_run"],
                    "map_version":a["map_version"],"watch":a["field_watch"],
                    "targets":a["scan"]["field_targets"],"error":q.error,
                    "command_timing":q.command_timing,"clock_ns":q.receipt_ns.to_string()})
            }
            // Only defer the matching status reply. Route acknowledgements,
            // leases and preemptive STOP remain live on the same connection.
            _ = async {
                if let Some(until)=deadline {
                    let _=tokio::time::timeout_at(until,field_done.changed()).await;
                }
            }, if deadline.is_some() => {
                let Some((id,map_ref,_))=waiting.take() else {continue};
                let Json(body)=status(State(shared.clone()),Query(StatusQuery{map_ref})).await;
                json!({"op":"response","id":id,"status":200,"body":body})
            }
            _ = shutdown.tick() => {
                if STOP_RUNTIME.load(Ordering::Acquire) { break; }
                continue;
            }
            changed = routes.changed() => {
                if changed.is_err() { break; }
                let event = routes.borrow_and_update().clone();
                let Some(event) = event else { continue };
                if !send(socket, json!({"op":"route", "ticket":event.ticket, "event":event.event})).await { break; }
                let mut inbox = shared.inbox.lock().unwrap();
                let pending = &mut inbox.route_pending;
                if pending["detected_arm_ns"] == event.event["detected_arm_ns"]
                    && pending["attempt"] == event.event["attempt"] {
                    pending["sent_arm_ns"] = json!(clock_ns().to_string());
                }
                continue;
            }
            message = receive(socket, &mut input) => {
                let Some((received_ns, request)) = message else { break };
                match request["op"].as_str() {
                    Some("ack") => {
                        if let (Some(ticket), Some(line)) = (request["ticket"].as_u64(), request["line"].as_str()) {
                            shared.transport.reply(ticket, line, received_ns);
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
                        waiting=None;
                        if let Some(after)=request["after_field"].as_str() {
                            // Subscribe before checking the request under the
                            // same lock used to commit the physical page.
                            field_done.borrow_and_update();
                            let pending={
                                let q=shared.inbox.lock().unwrap();
                                shared.field_pending.load(Ordering::Acquire)
                                    && q.next_map_request.as_ref().is_some_and(|(cmd,_)|cmd["id"]==after)
                            };
                            if pending {
                                waiting=Some((id,map_ref,tokio::time::Instant::now()+Duration::from_millis(500)));
                                continue;
                            }
                        }
                        let Json(body) = status(State(shared.clone()), Query(StatusQuery { map_ref })).await;
                        json!({"op":"response", "id":id, "status":200, "body":body})
                    }
                    Some("command") => {
                        let Some(id) = request["id"].as_u64() else { break };
                        waiting=None;
                        let push=request["field_events"]==true;
                        if push && push_id.is_none() { events.borrow_and_update(); }
                        let mut request = request;
                        let (code, Json(mut body)) = submit(State(shared.clone()), Json(request["body"].take())).await;
                        if body["field_next"]==true {
                            body["arm_submit_us"]=json!((clock_ns().saturating_sub(received_ns))/1000);
                            if push {
                                push_id=Some(body["accepted_id"].clone());
                                body["field_events"]=json!(true);
                            } else {
                                body["field_receipt"]=json!(true);
                            }
                        }
                        json!({"op":"response", "id":id, "status":code.as_u16(), "body":body})
                    }
                    _ => break,
                }
            }
        };
        if !send(socket, outgoing).await { break; }
    }
}
