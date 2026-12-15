//! How the client reaches the host: a WebSocket when the host serves this page on its local
//! port, or HP2P (pair with a code, then peer to peer from anywhere).
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use rb_proto::{ToClient, ToHost};
use tokio::sync::mpsc;
use wasm_bindgen::prelude::*;
use web_sys::{BinaryType, MessageEvent, WebSocket};

pub trait Transport {
    fn send(&self, msg: &ToHost);
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LinkState {
    Connecting,
    Open,
    Closed,
}

/// A WebSocket that reconnects on its own.
pub struct WsTransport {
    url: String,
    ws: RefCell<Option<WebSocket>>,
    on_msg: Box<dyn Fn(ToClient)>,
    on_state: Box<dyn Fn(LinkState)>,
    retry_ms: RefCell<i32>,
}

impl WsTransport {
    pub fn connect(url: String, on_msg: impl Fn(ToClient) + 'static, on_state: impl Fn(LinkState) + 'static) -> Rc<Self> {
        let t = Rc::new(WsTransport {
            url,
            ws: RefCell::new(None),
            on_msg: Box::new(on_msg),
            on_state: Box::new(on_state),
            retry_ms: RefCell::new(500),
        });
        t.clone().open();
        t
    }

    fn open(self: Rc<Self>) {
        (self.on_state)(LinkState::Connecting);
        let ws = match WebSocket::new(&self.url) {
            Ok(ws) => ws,
            Err(_) => return self.retry(),
        };
        ws.set_binary_type(BinaryType::Arraybuffer);

        let me = self.clone();
        let onopen = Closure::<dyn FnMut()>::new(move || {
            *me.retry_ms.borrow_mut() = 500;
            (me.on_state)(LinkState::Open);
        });
        ws.set_onopen(Some(onopen.as_ref().unchecked_ref()));
        onopen.forget();

        let me = self.clone();
        let onmessage = Closure::<dyn FnMut(MessageEvent)>::new(move |e: MessageEvent| {
            if let Ok(buf) = e.data().dyn_into::<js_sys::ArrayBuffer>() {
                let bytes = js_sys::Uint8Array::new(&buf).to_vec();
                match rb_proto::decode::<ToClient>(&bytes) {
                    Ok(m) => (me.on_msg)(m),
                    Err(err) => web_sys::console::warn_1(&format!("bad message from host: {err}").into()),
                }
            }
        });
        ws.set_onmessage(Some(onmessage.as_ref().unchecked_ref()));
        onmessage.forget();

        let me = self.clone();
        let onclose = Closure::<dyn FnMut()>::new(move || {
            (me.on_state)(LinkState::Closed);
            me.clone().retry();
        });
        ws.set_onclose(Some(onclose.as_ref().unchecked_ref()));
        onclose.forget();

        *self.ws.borrow_mut() = Some(ws);
    }

    fn retry(self: Rc<Self>) {
        let ms = *self.retry_ms.borrow();
        *self.retry_ms.borrow_mut() = (ms * 2).min(8000);
        let me = self.clone();
        let f = Closure::once_into_js(move || me.open());
        let _ = web_sys::window().unwrap().set_timeout_with_callback_and_timeout_and_arguments_0(f.unchecked_ref(), ms);
    }
}

impl Transport for WsTransport {
    fn send(&self, msg: &ToHost) {
        if let Some(ws) = self.ws.borrow().as_ref() {
            if ws.ready_state() == WebSocket::OPEN {
                let _ = ws.send_with_u8_array(&rb_proto::encode(msg));
            }
        }
    }
}

impl Transport for Hp2pTransport {
    fn send(&self, msg: &ToHost) {
        if let Some(tx) = self.out.borrow().as_ref() {
            let _ = tx.send(rb_proto::frame(msg));
        }
    }
}

/// How to start an HP2P link.
pub enum Start {
    /// Pair with the code the host shows (`42-maple-otter`).
    Code(String),
    /// Reconnect with a pairing saved earlier (the JSON from [`Info::Paired`]).
    Saved(String),
    /// Pair with a host enrolled with a security key. `keep`: save the pairing (else the
    /// host forgets it a while after this visit).
    Key { key: hp2p::KeyIdentity, dev: String, keep: bool },
    /// Connect to a host in this browser's device group (its id in the group).
    Group(String),
}

/// What the HP2P link reports besides messages.
pub enum Info {
    /// Paired: keep this JSON (it holds this device's key for the pair) to reconnect later.
    Paired(String),
    /// Pairing with the code failed. The link has stopped; ask for a new code.
    PairFailed(String),
    /// The route carrying the session now.
    Route(Route),
    /// A line for the connection log.
    Log(String),
    /// This browser's device group changed.
    Group,
}

/// The path a session is on.
#[derive(Clone, Debug, PartialEq)]
pub struct Route {
    /// HP2P's name for it: relay-websocket, relay-polling, webrtc, iroh-direct-udp, none.
    pub name: String,
    /// Short label: "relay", "direct", "LAN", "TURN".
    pub short: &'static str,
    /// A sentence for the panel.
    pub long: String,
    pub rtt_ms: Option<f64>,
}

impl Route {
    fn of(s: &hp2p::Session) -> Route {
        let (name, rtt) = s.current_route();
        let rtt_ms = rtt.map(|d| d.as_secs_f64() * 1000.0);
        let (short, long) = match name.as_str() {
            "relay-websocket" => ("relay", "through the relay (a WebSocket to the connection manager)".to_string()),
            "relay-polling" => ("relay", "through the relay (HTTPS polling: this network blocks WebSockets)".to_string()),
            "iroh-direct-udp" => ("direct", "direct over UDP".to_string()),
            "webrtc" => {
                // "local host, remote srflx candidate": which kinds of address carry it.
                let detail = s.report().routes.iter().find(|r| r.route == "webrtc").and_then(|r| r.reason.clone()).unwrap_or_default();
                if detail.contains("relay") {
                    ("TURN", "over WebRTC through a TURN relay (no direct path worked)".to_string())
                } else if detail.starts_with("local host, remote host") {
                    ("LAN", "over WebRTC, direct on the same network".to_string())
                } else {
                    ("direct", "over WebRTC, direct (through the routers' public addresses)".to_string())
                }
            }
            _ => ("…", "connecting".to_string()),
        };
        Route { name, short, long, rtt_ms }
    }
}

thread_local! {
    /// The session in use now, for the connection views ([`snapshot`]).
    static CURRENT: RefCell<Option<Rc<hp2p::Session>>> = const { RefCell::new(None) };
    /// The Worker this page pairs on.
    static WORKER: RefCell<String> = const { RefCell::new(String::new()) };
}

/// Everything the connection views draw, as JSON, in the shape `conn-view.js` takes
/// (HP2P's `worker/public`). Addresses included: it stays on this device.
pub fn snapshot() -> String {
    let worker = WORKER.with(|w| w.borrow().clone());
    let Some(s) = CURRENT.with(|c| c.borrow().clone()) else {
        return serde_json::json!({ "state": "idle", "worker": worker }).to_string();
    };
    let (route, rtt) = s.current_route();
    let report = s.report();
    let webrtc = matches!(report.selected.as_str(), "webrtc" | "webrtc-direct" | "webrtc-turn");
    let rec = s.pair_record();
    serde_json::json!({
        "state": s.state().as_str(),
        "route": route,
        "rtt_ms": rtt.map(|d| d.as_secs_f64() * 1000.0),
        "report": report,
        "path": if webrtc { s.path_detail() } else { None },
        "timeline": s.timeline(),
        "net": { "this": s.network(), "peer": s.peer_network() },
        "candidates": s.candidates(),
        "pairs": s.pairs_detail(),
        "devices": { "this": null, "peer": rec.peer_device },
        "worker": worker,
    })
    .to_string()
}

/// Keep this device's network (found by the page's NAT check) and tell the host.
pub async fn share_network(info: hp2p::netinfo::NetInfo) {
    let s = CURRENT.with(|c| c.borrow().clone());
    if let Some(s) = s {
        s.share_network(info).await;
    }
}

fn current() -> Option<Rc<hp2p::Session>> {
    CURRENT.with(|c| c.borrow().clone())
}

/// The STUN and TURN servers for the session, with fresh TURN credentials, as JSON
/// `{iceServers, turn}`: the page checks each TURN transport with them.
pub async fn ice_servers() -> anyhow::Result<String> {
    let s = current().ok_or_else(|| anyhow::anyhow!("not connected"))?;
    let (servers, turn) = s.ice_servers().await?;
    Ok(serde_json::json!({ "iceServers": servers, "turn": turn }).to_string())
}

/// Try the direct route again now.
pub async fn retry_direct() {
    if let Some(s) = current() {
        s.retry_direct().await;
    }
}

/// A link to the host over HP2P. Pairs or reconnects, then keeps reconnecting until stopped.
pub struct Hp2pTransport {
    worker: String,
    out: RefCell<Option<mpsc::UnboundedSender<Vec<u8>>>>,
    session: RefCell<Option<Rc<hp2p::Session>>>,
    stopped: Cell<bool>,
    on_msg: Box<dyn Fn(ToClient)>,
    on_state: Box<dyn Fn(LinkState)>,
    on_info: Box<dyn Fn(Info)>,
}

impl Hp2pTransport {
    pub fn start(
        worker: String,
        how: Start,
        on_msg: impl Fn(ToClient) + 'static,
        on_state: impl Fn(LinkState) + 'static,
        on_info: impl Fn(Info) + 'static,
    ) -> Rc<Self> {
        WORKER.with(|w| *w.borrow_mut() = worker.clone());
        let t = Rc::new(Hp2pTransport {
            worker,
            out: RefCell::new(None),
            session: RefCell::new(None),
            stopped: Cell::new(false),
            on_msg: Box::new(on_msg),
            on_state: Box::new(on_state),
            on_info: Box::new(on_info),
        });
        wasm_bindgen_futures::spawn_local(t.clone().run(how));
        t
    }

    /// Close the session and stop reconnecting.
    pub fn stop(&self) {
        self.stopped.set(true);
        self.out.borrow_mut().take();
        if let Some(s) = self.session.borrow_mut().take() {
            s.conn.close(0u32.into(), b"bye");
        }
    }

    /// Close the session now (the page is going away), so the host frees it at once.
    pub fn close_now(&self) {
        if let Some(s) = self.session.borrow().as_ref() {
            s.conn.close(0u32.into(), b"bye");
        }
    }

    fn log(&self, s: impl Into<String>) {
        (self.on_info)(Info::Log(s.into()));
    }

    fn report(&self, code: &str, fallback: &'static str, e: &anyhow::Error) {
        let stage = hp2p::errors::stage_of(e, fallback);
        hp2p::errors::spawn_report(&self.worker, hp2p::errors::ErrorReport::new(code, "rb-client", stage, e));
    }

    async fn run(self: Rc<Self>, how: Start) {
        let how_group = if let Start::Group(d) = &how { Some(d.clone()) } else { None };
        let (mut code, mut record, mut key) = match how {
            Start::Code(c) => (Some(c), None, None),
            Start::Saved(r) => (None, serde_json::from_str::<hp2p::PairRecord>(&r).ok(), None),
            Start::Key { key, dev, keep } => (None, None, Some((key, dev, keep))),
            Start::Group(_) => (None, None, None),
        };
        // Through the group: the host must stay a member, and the first connection knocks
        // on its lobby (later ones reconnect with the record, as for a visit).
        let (mut group_dev, group_peer) = match &how_group {
            Some(d) => (Some(d.clone()), true),
            None => (None, false),
        };
        let mut backoff = Duration::from_millis(500);
        let mut failures = 0u32;
        loop {
            if self.stopped.get() {
                return;
            }
            (self.on_state)(LinkState::Connecting);
            let opts = hp2p::Options::new(self.worker.clone());
            let res = if let Some(dev) = group_dev.take() {
                self.log("connecting through the device group");
                match crate::group::connect(&self.worker, &dev).await {
                    Ok(s) => {
                        record = Some(s.pair_record());
                        Ok(s)
                    }
                    Err(e) => {
                        self.report("group.connect", "pairing", &e);
                        (self.on_state)(LinkState::Closed);
                        (self.on_info)(Info::PairFailed(format!("{e:#}")));
                        return;
                    }
                }
            } else if let Some((k, dev, keep)) = key.take() {
                self.log("connecting with the security key");
                match hp2p::key::connect(opts, &k, &dev, !keep).await {
                    Ok(s) => {
                        let rec = s.pair_record();
                        if keep {
                            (self.on_info)(Info::Paired(serde_json::to_string(&rec).unwrap_or_default()));
                        }
                        record = Some(rec);
                        Ok(s)
                    }
                    Err(e) => {
                        self.report("key.connect", "pairing", &e);
                        (self.on_state)(LinkState::Closed);
                        (self.on_info)(Info::PairFailed(format!("{e:#}")));
                        return;
                    }
                }
            } else if let Some(c) = code.take() {
                self.log(format!("pairing with code {c}"));
                match hp2p::join(opts, &c).await {
                    Ok(s) => {
                        let rec = s.pair_record();
                        (self.on_info)(Info::Paired(serde_json::to_string(&rec).unwrap_or_default()));
                        record = Some(rec);
                        Ok(s)
                    }
                    Err(e) => {
                        self.report("pair.join", "pairing", &e);
                        (self.on_state)(LinkState::Closed);
                        (self.on_info)(Info::PairFailed(format!("{e:#}")));
                        return;
                    }
                }
            } else if let Some(rec) = &record {
                // An empty Worker means the one the pair was made on.
                hp2p::reconnect(hp2p::Options::new(String::new()), rec).await
            } else {
                (self.on_info)(Info::PairFailed("the saved pairing couldn't be read".into()));
                return;
            };
            match res {
                Ok(s) => {
                    backoff = Duration::from_millis(500);
                    failures = 0;
                    if let Err(e) = self.clone().session(s, group_peer).await {
                        self.log(format!("session ended: {e:#}"));
                    }
                    (self.on_state)(LinkState::Closed);
                }
                Err(e) => {
                    failures += 1;
                    if failures == 3 {
                        self.report("session.reconnect", "relay", &e);
                    }
                    self.log(format!("couldn't reach the host: {e:#}"));
                    (self.on_state)(LinkState::Closed);
                    hp2p::platform::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(8));
                }
            }
        }
    }

    async fn session(self: Rc<Self>, s: hp2p::Session, group_peer: bool) -> anyhow::Result<()> {
        let s = Rc::new(s);
        // Device groups: say hello about this browser's group (a visit through a security
        // key keeps nothing, so it says nothing).
        if s.pair_record().key_device.as_deref() != Some(hp2p::key::VISITOR) {
            let (me, hs) = (self.clone(), s.clone());
            wasm_bindgen_futures::spawn_local(async move {
                match crate::group::hello(&hs, &me.worker, group_peer).await {
                    Ok(Some(line)) => {
                        me.log(line);
                        (me.on_info)(Info::Group);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        me.log(format!("device group: {e:#}"));
                        (me.on_info)(Info::Group);
                    }
                }
            });
        }
        *self.session.borrow_mut() = Some(s.clone());
        CURRENT.with(|c| *c.borrow_mut() = Some(s.clone()));
        let me = self.clone();
        let ev = s.clone();
        wasm_bindgen_futures::spawn_local(async move {
            while let Some(e) = ev.next_event().await {
                me.log(e);
            }
        });
        let (mut send, mut recv) = s.open().await?;
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        *self.out.borrow_mut() = Some(tx);
        (self.on_info)(Info::Route(Route::of(&s)));
        (self.on_state)(LinkState::Open);
        // The other native tabs of this browser reach the host through this session.
        let share = crate::tabs::get().filter(|sh| sh.leading());
        if let Some(sh) = &share {
            sh.session_up(s.clone());
        }

        let write = async move {
            while let Some(b) = rx.recv().await {
                if send.write_all(&b).await.is_err() {
                    break;
                }
            }
        };
        let me = self.clone();
        let read = async move {
            let mut len = [0u8; 4];
            loop {
                if recv.read_exact(&mut len).await.is_err() {
                    break;
                }
                let n = u32::from_le_bytes(len) as usize;
                let mut buf = vec![0u8; n];
                if recv.read_exact(&mut buf).await.is_err() {
                    break;
                }
                match rb_proto::decode::<ToClient>(&buf) {
                    Ok(m) => (me.on_msg)(m),
                    Err(err) => web_sys::console::warn_1(&format!("bad message from host: {err}").into()),
                }
            }
        };
        let me = self.clone();
        let rs = s.clone();
        let route = async move {
            let mut last = None;
            loop {
                hp2p::platform::sleep(Duration::from_secs(1)).await;
                let r = Route::of(&rs);
                if last.as_ref() != Some(&r) {
                    (me.on_info)(Info::Route(r.clone()));
                    last = Some(r);
                }
            }
        };
        let cs = s.clone();
        let closed = async move {
            let _ = cs.conn.closed().await;
        };
        let all: Vec<std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>> =
            vec![Box::pin(write), Box::pin(read), Box::pin(route), Box::pin(closed)];
        futures::future::select_all(all).await;
        if let Some(sh) = share {
            sh.session_down();
        }
        self.out.borrow_mut().take();
        self.session.borrow_mut().take();
        s.conn.close(0u32.into(), b"bye");
        s.endpoint.close().await;
        Ok(())
    }
}
