//! Native tabs share one HP2P session.
//!
//! HP2P keeps one session per paired device: a second connection from the same device replaces
//! the first. So one native tab, the leader, holds the session (it holds the `rb.link` Web Lock)
//! and opens a stream on it for each other native tab of this browser, the followers. They talk
//! to it over a BroadcastChannel. When the leader goes away its lock is released and a follower
//! takes over the session. A follower that is on screen and hears nothing from the leader (a
//! phone froze it in the background) takes the lock from it.
//!
//! Without Web Locks every tab connects for itself, as before.
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use js_sys::{Function, Object, Promise, Reflect, Uint8Array};
use rb_proto::{ToClient, ToHost};
use tokio::sync::mpsc;
use wasm_bindgen::prelude::*;
use web_sys::{BroadcastChannel, MessageEvent};

use crate::transport::{LinkState, Transport};

const LOCK: &str = "rb.link";

/// What the leader is asked to do by the app.
pub struct Hooks {
    /// This tab now holds the lock: connect (with the saved pairing).
    pub lead: Box<dyn Fn()>,
    /// Another tab took the lock: stop the session, and follow.
    pub resign: Box<dyn Fn()>,
    pub on_msg: Rc<dyn Fn(ToClient)>,
    pub on_state: Rc<dyn Fn(LinkState)>,
}

pub struct Share {
    me: String,
    chan: BroadcastChannel,
    hooks: Hooks,
    leading: Cell<bool>,
    /// Leader: the session, and a writer for each follower's stream.
    session: RefCell<Option<Rc<hp2p::Session>>>,
    streams: RefCell<HashMap<String, (u32, mpsc::UnboundedSender<Vec<u8>>)>>,
    gen: Cell<u32>,
    /// Follower: its stream through the leader is open.
    open: Cell<bool>,
    /// Follower: when the leader last answered (ms).
    heard: Cell<f64>,
    /// Resolves the promise that holds the lock, to let it go.
    release: RefCell<Option<Function>>,
}

thread_local! {
    static SHARE: RefCell<Option<Rc<Share>>> = const { RefCell::new(None) };
}

fn now() -> f64 {
    js_sys::Date::now()
}

fn locks() -> Option<JsValue> {
    let nav = web_sys::window()?.navigator();
    let l = Reflect::get(&nav, &"locks".into()).ok()?;
    (!l.is_undefined() && !l.is_null()).then_some(l)
}

/// Whether native tabs can share a session here.
pub fn available() -> bool {
    locks().is_some() && Reflect::has(&js_sys::global(), &"BroadcastChannel".into()).unwrap_or(false)
}

pub fn get() -> Option<Rc<Share>> {
    SHARE.with(|s| s.borrow().clone())
}

/// Start sharing: lead if no other tab does, else follow until this tab may lead.
pub fn start(hooks: Hooks, claim: bool) -> Result<Rc<Share>, JsValue> {
    let chan = BroadcastChannel::new(LOCK)?;
    let me = format!("{:08x}{:08x}", (js_sys::Math::random() * 4e9) as u32, (now() as u64 & 0xffff_ffff) as u32);
    let s = Rc::new(Share {
        me,
        chan,
        hooks,
        leading: Cell::new(false),
        session: RefCell::new(None),
        streams: RefCell::new(HashMap::new()),
        gen: Cell::new(0),
        open: Cell::new(false),
        heard: Cell::new(now()),
        release: RefCell::new(None),
    });
    let me = s.clone();
    let cb = Closure::<dyn FnMut(MessageEvent)>::new(move |e: MessageEvent| me.clone().on_message(e.data()));
    s.chan.set_onmessage(Some(cb.as_ref().unchecked_ref()));
    cb.forget();
    SHARE.with(|g| *g.borrow_mut() = Some(s.clone()));
    s.clone().request(if claim { Mode::Claim } else { Mode::IfFree });
    wasm_bindgen_futures::spawn_local(s.clone().follow_loop());
    Ok(s)
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    /// Take it only if no tab holds it.
    IfFree,
    /// Wait for it.
    Wait,
    /// Take it from the tab that holds it.
    Steal,
    /// Steal, but the app is connecting already (pairing in this tab).
    Claim,
}

impl Share {
    fn request(self: Rc<Self>, mode: Mode) {
        let Some(locks) = locks() else { return };
        let opts = Object::new();
        match mode {
            Mode::IfFree => {
                let _ = Reflect::set(&opts, &"ifAvailable".into(), &true.into());
            }
            Mode::Steal | Mode::Claim => {
                let _ = Reflect::set(&opts, &"steal".into(), &true.into());
            }
            Mode::Wait => {}
        }
        let me = self.clone();
        let granted = Closure::once_into_js(move |lock: JsValue| -> JsValue {
            if lock.is_null() {
                // Another tab leads: follow it, and queue to lead after it.
                me.clone().request(Mode::Wait);
                return JsValue::UNDEFINED;
            }
            let hold = Promise::new(&mut |resolve, _| {
                *me.release.borrow_mut() = Some(resolve);
            });
            me.leading.set(true);
            me.open.set(false);
            if mode != Mode::Claim {
                (me.hooks.lead)();
            }
            hold.into()
        });
        let Ok(request) = Reflect::get(&locks, &"request".into()).and_then(|f| f.dyn_into::<Function>()) else { return };
        let Ok(p) = request.call3(&locks, &LOCK.into(), &opts, &granted) else { return };
        let me = self.clone();
        let lost = Closure::once_into_js(move |_e: JsValue| {
            // Another tab stole the lock: let the session go and follow it.
            if me.leading.replace(false) {
                (me.hooks.resign)();
                me.session_down();
                me.clone().request(Mode::Wait);
            }
        });
        if let Ok(catch) = Reflect::get(&p, &"catch".into()).and_then(|f| f.dyn_into::<Function>()) {
            let _ = catch.call1(&p, &lost);
        }
    }

    /// This tab pairs or connects in a new way (a code, a key, the group): it leads from now on.
    pub fn claim(self: &Rc<Self>) {
        if !self.leading.get() {
            self.clone().request(Mode::Claim);
        }
    }

    pub fn leading(&self) -> bool {
        self.leading.get()
    }

    fn post(&self, t: &str, to: Option<&str>, b: Option<&[u8]>) {
        let o = Object::new();
        let _ = Reflect::set(&o, &"t".into(), &t.into());
        let _ = Reflect::set(&o, &"from".into(), &self.me.as_str().into());
        if let Some(to) = to {
            let _ = Reflect::set(&o, &"to".into(), &to.into());
        }
        if let Some(b) = b {
            let _ = Reflect::set(&o, &"b".into(), &Uint8Array::from(b));
        }
        let _ = self.chan.post_message(&o);
    }

    fn on_message(self: Rc<Self>, d: JsValue) {
        let get = |k: &str| Reflect::get(&d, &k.into()).ok().and_then(|v| v.as_string());
        let (Some(t), Some(from)) = (get("t"), get("from")) else { return };
        let to = get("to");
        if to.as_deref().is_some_and(|to| to != self.me) {
            return;
        }
        let bytes = || Reflect::get(&d, &"b".into()).ok().and_then(|b| b.dyn_into::<Uint8Array>().ok()).map(|b| b.to_vec());
        if self.leading.get() {
            match t.as_str() {
                "open" => self.clone().open_for(from),
                "up" => {
                    if let (Some((_, tx)), Some(b)) = (self.streams.borrow().get(&from), bytes()) {
                        let _ = tx.send(b);
                    }
                }
                "bye" => {
                    self.streams.borrow_mut().remove(&from);
                }
                "ping" => self.post("pong", Some(&from), None),
                _ => {}
            }
            return;
        }
        // A follower.
        self.heard.set(now());
        match t.as_str() {
            "opened" => {
                self.open.set(true);
                (self.hooks.on_state)(LinkState::Open);
            }
            "down" => {
                if let Some(b) = bytes() {
                    match rb_proto::decode::<ToClient>(&b) {
                        Ok(m) => (self.hooks.on_msg)(m),
                        Err(e) => web_sys::console::warn_1(&format!("bad message from host: {e}").into()),
                    }
                }
            }
            "gone" => {
                if self.open.replace(false) {
                    (self.hooks.on_state)(LinkState::Closed);
                }
            }
            "leader" => {
                if !self.open.get() {
                    self.post("open", None, None);
                }
            }
            _ => {}
        }
    }

    /// Follower: ask the leader for a stream until it opens one; take over from a leader that
    /// stopped answering while this tab is on screen.
    async fn follow_loop(self: Rc<Self>) {
        let mut asked = false;
        loop {
            hp2p::platform::sleep(Duration::from_secs(2)).await;
            if self.leading.get() {
                asked = false;
                continue;
            }
            if !self.open.get() {
                if !asked {
                    (self.hooks.on_state)(LinkState::Connecting);
                    asked = true;
                }
                self.post("open", None, None);
            } else {
                asked = false;
                self.post("ping", None, None);
            }
            let visible = web_sys::window().and_then(|w| w.document()).map(|d| d.visibility_state() == web_sys::VisibilityState::Visible).unwrap_or(false);
            if visible && now() - self.heard.get() > 8000.0 {
                web_sys::console::info_1(&"the tab holding the connection stopped answering; taking it over".into());
                self.heard.set(now());
                if self.open.replace(false) {
                    (self.hooks.on_state)(LinkState::Closed);
                }
                self.clone().request(Mode::Steal);
            }
        }
    }

    /// Leader: the session is up.
    pub fn session_up(&self, s: Rc<hp2p::Session>) {
        *self.session.borrow_mut() = Some(s);
        self.post("leader", None, None);
    }

    /// Leader: the session ended; every follower's stream with it.
    pub fn session_down(&self) {
        self.session.borrow_mut().take();
        let gone: Vec<String> = self.streams.borrow_mut().drain().map(|(k, _)| k).collect();
        for f in gone {
            self.post("gone", Some(&f), None);
        }
    }

    /// Leader: open a stream on the session for a follower, and carry it.
    fn open_for(self: Rc<Self>, from: String) {
        let Some(s) = self.session.borrow().clone() else { return };
        // It may ask again before it hears back: the newer stream replaces the older.
        let gen = self.gen.get().wrapping_add(1);
        self.gen.set(gen);
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        self.streams.borrow_mut().insert(from.clone(), (gen, tx));
        wasm_bindgen_futures::spawn_local(async move {
            let Ok((mut send, mut recv)) = s.open().await else {
                self.post("gone", Some(&from), None);
                return;
            };
            self.post("opened", Some(&from), None);
            let write = async move {
                while let Some(b) = rx.recv().await {
                    if send.write_all(&b).await.is_err() {
                        break;
                    }
                }
                let _ = send.finish();
            };
            let me = self.clone();
            let to = from.clone();
            let read = async move {
                let mut len = [0u8; 4];
                loop {
                    if recv.read_exact(&mut len).await.is_err() {
                        break;
                    }
                    let mut buf = vec![0u8; u32::from_le_bytes(len) as usize];
                    if recv.read_exact(&mut buf).await.is_err() {
                        break;
                    }
                    me.post("down", Some(&to), Some(&buf));
                }
            };
            futures::future::select(Box::pin(write), Box::pin(read)).await;
            let current = self.streams.borrow().get(&from).map(|(g, _)| *g) == Some(gen);
            if current {
                self.streams.borrow_mut().remove(&from);
                self.post("gone", Some(&from), None);
            }
        });
    }

    /// The page is going away.
    pub fn leave(&self) {
        if !self.leading.get() {
            self.post("bye", None, None);
        }
        if let Some(r) = self.release.borrow_mut().take() {
            let _ = r.call0(&JsValue::NULL);
        }
    }
}

/// A follower's link: messages go through the leader tab.
pub struct Follower(pub Rc<Share>);

impl Transport for Follower {
    fn send(&self, msg: &ToHost) {
        if self.0.open.get() && !self.0.leading.get() {
            self.0.post("up", None, Some(&rb_proto::frame(msg)));
        }
    }
}
