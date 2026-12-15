//! remote-browser web client. All of it is Rust; the page only loads it and calls [`start`].
mod group;
mod key;
mod mirror;
mod start;
mod tabs;
mod transport;

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use mirror::MirrorView;
use rb_proto::{Button, Key, Mouse, MouseKind, NavAction, ToClient, ToHost};
use transport::{Hp2pTransport, Info, LinkState, Start, Transport, WsTransport};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    AddEventListenerOptions, Blob, BlobPropertyBag, CanvasRenderingContext2d, ClipboardEvent, Document, EventTarget,
    HtmlCanvasElement, HtmlElement, HtmlIFrameElement, HtmlInputElement, ImageBitmap, InputEvent, KeyboardEvent, MouseEvent,
    PointerEvent, WheelEvent, Window,
};
#[cfg(web_sys_unstable_apis)]
use web_sys::{CodecState, EncodedVideoChunk, EncodedVideoChunkInit, EncodedVideoChunkType, VideoDecoder, VideoDecoderConfig, VideoDecoderInit, VideoFrame};

struct App {
    win: Window,
    doc: Document,
    canvas: HtmlCanvasElement,
    ctx: CanvasRenderingContext2d,
    /// A hidden text field that holds keyboard focus, so phones show their keyboard.
    keys: HtmlInputElement,
    url: HtmlInputElement,
    status: HtmlElement,
    handle: HtmlElement,
    panel: HtmlElement,
    link: RefCell<Option<Rc<dyn Transport>>>,
    /// The HP2P link, when this page reaches the host peer to peer (not over its local port).
    hp2p: RefCell<Option<Rc<Hp2pTransport>>>,
    /// HP2P connection manager for new pairings.
    worker: String,
    /// Recent lines for the connection log in the panel.
    log: RefCell<std::collections::VecDeque<String>>,
    /// Page size (CSS px) of the last frame, for mapping pointer positions.
    frame_size: Cell<Option<(f64, f64)>>,
    /// Whether Command acts as Ctrl on the host. Defaults to on for Macs; a setting in the panel.
    cmd_is_ctrl: Cell<bool>,
    resize_timer: Cell<Option<i32>>,
    touch: Cell<Option<Touch>>,
    drag: Cell<Option<Drag>>,
    /// The page rebuilt from the host's DOM, shown in place of the pixels where it can be.
    mirror: RefCell<Option<Rc<MirrorView>>>,
    /// The "Mirror the page" setting.
    mirror_on: Cell<bool>,
    /// Whether the mirror is on screen (the canvas is hidden).
    showing_mirror: Cell<bool>,
    /// While the mirror is shown, the last frame is not acked, so the host stops sending frames.
    held_ack: Cell<Option<u32>>,
    video: Video,
    /// The remote tab this native tab shows (also in sessionStorage, so a reload keeps it).
    tab: RefCell<Option<String>>,
    /// The address to open when this native tab has no remote tab yet: `#/https://…`, or the
    /// last one the host said, so a host that restarted opens it again.
    want_url: RefCell<Option<String>>,
    /// The host knows about native tabs (it sent [`ToClient::Tab`]).
    tabbed: Cell<bool>,
    /// The profile this native tab's remote tab is in (also in sessionStorage). `None`: the
    /// host's default, or a host that predates profiles.
    profile: RefCell<Option<String>>,
    /// The host's profiles, browsers and open tabs, once it has said ([`ToClient::Browsers`]).
    browsers: RefCell<Option<rb_proto::Browsers>>,
    /// The host's default profile.
    default_profile: RefCell<String>,
    /// Connected with no tab to show: waiting to hear whether the host has a start page to offer.
    deciding: Cell<bool>,
    /// A profile made on the start page, to open once the host lists it.
    pending_new: RefCell<Option<String>>,
}

/// What the mirror needs from the app. Weak, so the two don't keep each other alive.
struct MirrorSink(Weak<App>);

impl mirror::Sink for MirrorSink {
    fn send(&self, m: ToHost) {
        if let Some(a) = self.0.upgrade() {
            a.send(m);
        }
    }
    fn mods(&self, e: &MouseEvent) -> u8 {
        self.0.upgrade().map(|a| a.mods(e.alt_key(), e.ctrl_key(), e.meta_key(), e.shift_key())).unwrap_or(0)
    }
    fn focus_keys(&self) {
        if let Some(a) = self.0.upgrade() {
            if a.panel_open() {
                a.set_panel(false);
            }
            let _ = a.keys.focus();
        }
    }
    fn changed(&self) {
        if let Some(a) = self.0.upgrade() {
            a.update_surface();
        }
    }
}

/// The H.264 decoder for video from the host, made on the first key picture.
#[derive(Default)]
#[cfg_attr(not(web_sys_unstable_apis), allow(dead_code))]
struct Video {
    #[cfg(web_sys_unstable_apis)]
    decoder: RefCell<Option<(VideoDecoder, String)>>,
    /// Set after a decode error or a dropped picture, until the next key picture.
    lost: Cell<bool>,
    /// A key picture was asked for and has not come yet.
    asked: Cell<bool>,
    ts: Cell<f64>,
}

#[derive(Clone, Copy)]
struct Drag {
    start_x: f64,
    start_y: f64,
    /// Pointer offset inside the button.
    off_x: f64,
    off_y: f64,
    moved: bool,
}

#[derive(Clone, Copy)]
struct Touch {
    x: f64,
    y: f64,
    last_x: f64,
    last_y: f64,
    scrolling: bool,
}

fn el<T: JsCast>(doc: &Document, id: &str) -> Result<T, JsValue> {
    doc.get_element_by_id(id).ok_or_else(|| JsValue::from_str(&format!("#{id} missing")))?.dyn_into::<T>().map_err(|_| JsValue::from_str(&format!("#{id} has the wrong type")))
}

pub(crate) fn listen<E: JsCast + 'static>(target: &EventTarget, name: &str, passive: bool, f: impl FnMut(E) + 'static) {
    let mut f = f;
    let cb = Closure::<dyn FnMut(web_sys::Event)>::new(move |e: web_sys::Event| f(e.unchecked_into::<E>()));
    let opts = AddEventListenerOptions::new();
    opts.set_passive(passive);
    let _ = target.add_event_listener_with_callback_and_add_event_listener_options(name, cb.as_ref().unchecked_ref(), &opts);
    cb.forget();
}

/// The connection views' snapshot as JSON (see `transport::snapshot`), for the page's
/// Connection details.
#[wasm_bindgen]
pub fn connection_snapshot() -> String {
    transport::snapshot()
}

/// This device's network, as JSON from the page's NAT check (`netcheck.js`): kept for the
/// views and sent to the host.
#[wasm_bindgen]
pub async fn connection_share_network(json: String) -> Result<(), JsValue> {
    let info: hp2p::netinfo::NetInfo = serde_json::from_str(&json).map_err(|e| JsValue::from_str(&format!("bad network info: {e}")))?;
    transport::share_network(info).await;
    Ok(())
}

/// The session's STUN and TURN servers as JSON `{iceServers, turn}`, for the TURN check.
#[wasm_bindgen]
pub async fn connection_ice_servers() -> Result<String, JsValue> {
    transport::ice_servers().await.map_err(|e| JsValue::from_str(&format!("{e:#}")))
}

/// Ask the session to try a direct route again now.
#[wasm_bindgen]
pub async fn connection_retry_direct() {
    transport::retry_direct().await;
}

/// Start the client. Expects #screen (canvas), #mirror (sandboxed iframe), #keys and #url (inputs), #status, #how,
/// #handle, #panel, #cmd-ctrl and #mirror-on (checkboxes) and #back, #forward, #reload, #kbd, #reset-handle buttons.
// Exported as `boot`: HP2P's browser API, linked into the same module, already has a `start`.
#[wasm_bindgen(js_name = boot)]
pub fn start() -> Result<(), JsValue> {
    console_error_panic_hook::set_once();
    let win = web_sys::window().ok_or("no window")?;
    let doc = win.document().ok_or("no document")?;
    let canvas: HtmlCanvasElement = el(&doc, "screen")?;
    let ctx = canvas.get_context("2d")?.ok_or("no 2d context")?.dyn_into::<CanvasRenderingContext2d>()?;
    let is_mac = win.navigator().platform().map(|p| p.starts_with("Mac") || p.starts_with("iP")).unwrap_or(false);
    let app = Rc::new(App {
        keys: el(&doc, "keys")?,
        url: el(&doc, "url")?,
        status: el(&doc, "status")?,
        handle: el(&doc, "handle")?,
        panel: el(&doc, "panel")?,
        win: win.clone(),
        doc: doc.clone(),
        canvas,
        ctx,
        link: RefCell::new(None),
        hp2p: RefCell::new(None),
        worker: worker_url(&win),
        log: RefCell::new(Default::default()),
        frame_size: Cell::new(None),
        cmd_is_ctrl: Cell::new(is_mac),
        resize_timer: Cell::new(None),
        touch: Cell::new(None),
        drag: Cell::new(None),
        mirror: RefCell::new(None),
        mirror_on: Cell::new(false),
        showing_mirror: Cell::new(false),
        held_ack: Cell::new(None),
        video: Video::default(),
        tab: RefCell::new(None),
        want_url: RefCell::new(None),
        tabbed: Cell::new(false),
        profile: RefCell::new(None),
        browsers: RefCell::new(None),
        default_profile: RefCell::new(String::new()),
        deciding: Cell::new(false),
        pending_new: RefCell::new(None),
    });
    let frame: HtmlIFrameElement = el(&doc, "mirror")?;
    *app.mirror.borrow_mut() = Some(MirrorView::new(win.clone(), frame, Rc::new(MirrorSink(Rc::downgrade(&app)))));

    let loc = win.location();
    let hash = Hash::parse(&loc.hash()?);
    // The local address's token: kept, so native tabs opened from this one (and a reload, once
    // the address shows the page instead) connect too. It never leaves this origin.
    let token = match &hash.token {
        Some(t) => {
            if let Some(st) = app.storage() {
                let _ = st.set_item(TOKEN_KEY, t);
            }
            t.clone()
        }
        None if hash.pair.is_none() => app.storage().and_then(|st| st.get_item(TOKEN_KEY).ok().flatten()).filter(|_| served_by_host(&loc)).unwrap_or_default(),
        None => String::new(),
    };
    let session = win.session_storage().ok().flatten();
    if let Some(t) = &hash.tab {
        // A native tab opened for a tab the page opened (#tab=ID).
        if let Some(ss) = &session {
            let _ = ss.set_item(TAB_KEY, t);
        }
    }
    *app.tab.borrow_mut() = hash.tab.clone().or_else(|| session.as_ref().and_then(|ss| ss.get_item(TAB_KEY).ok().flatten()));
    *app.want_url.borrow_mut() = hash.url.clone();
    // The profile: the address's (#p=NAME), else the one this native tab showed before a reload.
    if let (Some(p), Some(ss)) = (&hash.profile, &session) {
        let _ = ss.set_item(PROFILE_KEY, p);
    }
    *app.profile.borrow_mut() = hash.profile.clone().or_else(|| session.as_ref().and_then(|ss| ss.get_item(PROFILE_KEY).ok().flatten()));
    // The address shows the page from here on; the token and tab go.
    if hash.token.is_some() || hash.tab.is_some() {
        if let Ok(h) = win.history() {
            let to = match &hash.url {
                Some(u) => format!("{}{}#/{u}", loc.pathname()?, loc.search()?),
                None => format!("{}{}", loc.pathname()?, loc.search()?),
            };
            let _ = h.replace_state_with_url(&JsValue::NULL, "", Some(&to));
        }
    }
    let scheme = if loc.protocol()? == "https:" { "wss" } else { "ws" };
    let ws_url = format!("{scheme}://{}/ws?t={}", loc.host()?, js_sys::encode_uri_component(&token));

    app.clone().wire_input();
    app.clone().wire_toolbar()?;
    app.clone().wire_handle()?;
    app.clone().wire_start()?;

    app.clone().wire_pairing()?;
    if !token.is_empty() {
        // Served by the host on its local port: talk to it over a WebSocket.
        app.show_pairing(PairView::Local);
        let a = app.clone();
        let b = app.clone();
        let link: Rc<dyn Transport> = WsTransport::connect(ws_url, move |m| a.clone().on_message(m), move |s| b.on_link(s));
        *app.link.borrow_mut() = Some(link);
    } else if let Some(code) = pair_code_in(&loc) {
        // An invite link (#pair=CODE): pair now, and drop the code from the address so a
        // reload doesn't try it again.
        if let Ok(h) = win.history() {
            let _ = h.replace_state_with_url(&JsValue::NULL, "", Some(&format!("{}{}", loc.pathname()?, loc.search()?)));
        }
        app.clone().start_hp2p(Start::Code(code));
    } else if let Some(rec) = app.storage().and_then(|s| s.get_item(PAIR_KEY).ok().flatten()) {
        if tabs::available() {
            // Native tabs share the one session HP2P allows this device: lead it, or follow
            // the tab that does.
            app.clone().share(false);
        } else {
            app.clone().start_hp2p(Start::Saved(rec));
        }
    } else {
        // Not paired yet: show how to pair.
        app.set_status("Not paired with a host");
        app.handle.set_attribute("data-link", "none")?;
        app.show_pairing(PairView::Unpaired);
        app.set_panel(true);
    }
    // An invite link opened in a tab that already shows this page changes only the hash, and
    // the page does not load again: pair from here too. An address typed after #/ opens there.
    let a = app.clone();
    listen::<web_sys::Event>(&win, "hashchange", true, move |_| {
        let loc = a.win.location();
        if history_index(&a.win).is_some() {
            return; // our own entry, reached with back or forward: popstate has it
        }
        let hash = Hash::parse(&loc.hash().unwrap_or_default());
        if let Some(code) = hash.pair {
            if let (Ok(h), Ok(path), Ok(search)) = (a.win.history(), loc.pathname(), loc.search()) {
                let _ = h.replace_state_with_url(&JsValue::NULL, "", Some(&format!("{path}{search}")));
            }
            a.set_panel(true);
            a.clone().start_hp2p(Start::Code(code));
        } else if let Some(url) = hash.url {
            a.url.set_value(&url);
            a.send(ToHost::Navigate { url });
        }
    });
    // The native back and forward buttons move through the remote tab's history.
    let a = app.clone();
    listen::<web_sys::PopStateEvent>(&win, "popstate", true, move |_| {
        if let Some(index) = history_index(&a.win) {
            a.send(ToHost::History { index });
        }
    });
    if let Some(t) = doc.get_element_by_id("newtab") {
        let t2 = t.clone();
        listen::<MouseEvent>(t.as_ref(), "click", false, move |_| {
            let _ = t2.class_list().add_1("hide");
        });
    }
    // The native tab on screen gets the pictures; one in the background costs nothing.
    let a = app.clone();
    listen::<web_sys::Event>(&doc, "visibilitychange", true, move |_| {
        a.send(ToHost::Visible { on: a.visible() });
    });
    let a = app.clone();
    listen::<web_sys::Event>(&win, "resize", true, move |_| a.clone().schedule_resize());
    app.fit_canvas();
    let _ = app.keys.focus();
    Ok(())
}

/// Where the pairing is kept in localStorage. It holds this device's key for the pair.
const PAIR_KEY: &str = "rb.pair";
/// The local address's token, in localStorage.
const TOKEN_KEY: &str = "rb.token";
/// The remote tab a native tab shows, in sessionStorage.
const TAB_KEY: &str = "rb.tab";
/// The profile that tab is in, in sessionStorage.
const PROFILE_KEY: &str = "rb.profile";

/// What the address's hash says. `#/https://example.com` is the page to show; otherwise
/// `#key=value&…` with `t` (the local token), `pair` (an invite code), `tab` (a remote tab) and
/// `p` (the profile it is in): `#p=Work&/https://…` opens the page in the profile Work.
#[derive(Default, Debug, PartialEq)]
struct Hash {
    url: Option<String>,
    token: Option<String>,
    pair: Option<String>,
    tab: Option<String>,
    profile: Option<String>,
}

impl Hash {
    fn parse(hash: &str) -> Hash {
        let h = hash.strip_prefix('#').unwrap_or(hash);
        let mut out = Hash::default();
        // Parameters first, then the page: `#tab=ID&/https://…` also works.
        let (params, url) = match h.find('/') {
            Some(i) if h[..i].is_empty() || h[..i].ends_with('&') => (&h[..i], Some(&h[i + 1..])),
            _ => (h, None),
        };
        out.url = url.map(|u| u.trim().to_string()).filter(|u| !u.is_empty());
        for kv in params.split('&') {
            let Some((k, v)) = kv.split_once('=') else { continue };
            let v = js_sys::decode_uri_component(v).ok().and_then(|v| v.as_string()).unwrap_or_else(|| v.to_string());
            let v = v.trim().to_string();
            if v.is_empty() {
                continue;
            }
            match k {
                "t" => out.token = Some(v),
                "pair" => out.pair = Some(v),
                "tab" => out.tab = Some(v),
                "p" => out.profile = Some(v),
                _ => {}
            }
        }
        out
    }
}

/// The page came from the host's own port, not the public site.
fn served_by_host(loc: &web_sys::Location) -> bool {
    let host = loc.hostname().unwrap_or_default();
    host == "127.0.0.1" || host == "localhost" || host == "[::1]" || loc.protocol().map(|p| p == "http:").unwrap_or(false)
}

/// Our place in the remote tab's history, kept on the native history entry.
fn history_index(win: &Window) -> Option<u32> {
    let st = win.history().ok()?.state().ok()?;
    js_sys::Reflect::get(&st, &"rb".into()).ok()?.as_f64().map(|f| f as u32)
}
/// Default HP2P connection manager, unless the page is opened with `?worker=URL`.
const DEFAULT_WORKER: &str = "https://hp2p.csbaird.com";

fn worker_url(win: &Window) -> String {
    let search = win.location().search().unwrap_or_default();
    web_sys::UrlSearchParams::new_with_str(&search)
        .ok()
        .and_then(|p| p.get("worker"))
        .filter(|w| w.starts_with("https://") || w.starts_with("http://"))
        .unwrap_or_else(|| DEFAULT_WORKER.to_string())
}

/// The code in an invite link: `#pair=42-maple-otter`.
fn pair_code_in(loc: &web_sys::Location) -> Option<String> {
    Hash::parse(&loc.hash().ok()?).pair
}

#[derive(Clone, Copy, PartialEq)]
enum PairView {
    /// Served by the host on its local port.
    Local,
    /// No pairing yet: show the code field.
    Unpaired,
    /// Paired (or pairing) over HP2P.
    Paired,
}

impl App {
    fn send(&self, m: ToHost) {
        if let Some(l) = self.link.borrow().as_ref() {
            l.send(&m);
        }
    }

    fn set_status(&self, s: &str) {
        self.status.set_text_content(Some(s));
    }

    fn view(&self) -> (u32, u32, f32) {
        let w = self.canvas.client_width().max(1) as u32;
        let h = self.canvas.client_height().max(1) as u32;
        (w, h, self.win.device_pixel_ratio() as f32)
    }

    fn fit_canvas(&self) {
        let (w, h, s) = self.view();
        self.canvas.set_width((w as f32 * s).round() as u32);
        self.canvas.set_height((h as f32 * s).round() as u32);
    }

    fn schedule_resize(self: Rc<Self>) {
        if let Some(t) = self.resize_timer.take() {
            self.win.clear_timeout_with_handle(t);
        }
        let me = self.clone();
        let f = Closure::once_into_js(move || {
            me.resize_timer.set(None);
            me.fit_canvas();
            let (width, height, scale) = me.view();
            me.send(ToHost::Resize { width, height, scale });
            me.update_surface();
        });
        let id = self.win.set_timeout_with_callback_and_timeout_and_arguments_0(f.unchecked_ref(), 150).ok();
        self.resize_timer.set(id);
    }

    fn start_hp2p(self: Rc<Self>, how: Start) {
        if !matches!(how, Start::Saved(_)) && tabs::available() {
            // Pairing or connecting in a new way here: this tab holds the session from now on.
            match tabs::get() {
                Some(sh) => sh.claim(),
                None => self.clone().share(true),
            }
        }
        if let Some(old) = self.hp2p.borrow_mut().take() {
            old.stop();
        }
        self.show_pairing(PairView::Paired);
        let (a, b, c) = (self.clone(), self.clone(), self.clone());
        let link = Hp2pTransport::start(self.worker.clone(), how, move |m| a.clone().on_message(m), move |s| b.on_link(s), move |i| c.on_info(i));
        *self.link.borrow_mut() = Some(link.clone());
        *self.hp2p.borrow_mut() = Some(link);
    }

    /// Share the session with this browser's other native tabs ([`tabs`]). `claim`: this tab
    /// is connecting already and leads.
    fn share(self: Rc<Self>, claim: bool) {
        let (a, b, c, d) = (self.clone(), self.clone(), self.clone(), self.clone());
        let hooks = tabs::Hooks {
            lead: Box::new(move || {
                if let Some(rec) = a.storage().and_then(|s| s.get_item(PAIR_KEY).ok().flatten()) {
                    a.add_log("this tab holds the connection".into());
                    a.clone().start_hp2p(Start::Saved(rec));
                }
            }),
            resign: Box::new(move || {
                b.add_log("another tab holds the connection now".into());
                if let Some(l) = b.hp2p.borrow_mut().take() {
                    l.stop();
                }
                if let Some(sh) = tabs::get() {
                    *b.link.borrow_mut() = Some(Rc::new(tabs::Follower(sh)));
                }
                b.on_link(LinkState::Closed);
            }),
            on_msg: Rc::new(move |m| c.clone().on_message(m)),
            on_state: Rc::new(move |s| d.on_link(s)),
        };
        match tabs::start(hooks, claim) {
            Ok(sh) => {
                if !claim {
                    self.show_pairing(PairView::Paired);
                    *self.link.borrow_mut() = Some(Rc::new(tabs::Follower(sh)));
                }
            }
            Err(e) => web_sys::console::warn_2(&"native tabs can't share the connection".into(), &e),
        }
    }

    fn visible(&self) -> bool {
        self.doc.visibility_state() == web_sys::VisibilityState::Visible
    }

    /// Put the remote tab's address in the native address bar, as a new history entry when the
    /// tab went forward, so the native back button works.
    fn set_address(&self, url: &str, index: u32) {
        let (Ok(h), loc) = (self.win.history(), self.win.location()) else { return };
        let base = format!("{}{}", loc.pathname().unwrap_or_default(), loc.search().unwrap_or_default());
        // The profile, where it is not the default one, so a bookmark opens there too.
        let p = self.profile.borrow().clone().filter(|p| !p.eq_ignore_ascii_case(&self.default_profile.borrow())).map(|p| format!("p={}&", js_sys::encode_uri_component(&p))).unwrap_or_default();
        let to = if url.is_empty() || url == "about:blank" { base } else { format!("{base}#{p}/{url}") };
        let state = js_sys::Object::new();
        let _ = js_sys::Reflect::set(&state, &"rb".into(), &(index as f64).into());
        let push = history_index(&self.win).is_some_and(|cur| index > cur);
        let _ = if push { h.push_state_with_url(&state, "", Some(&to)) } else { h.replace_state_with_url(&state, "", Some(&to)) };
    }

    /// The page opened a tab: open a native tab that shows it.
    fn open_native_tab(&self, id: &str, url: &str) {
        let loc = self.win.location();
        let p = self.profile.borrow().clone().map(|p| format!("&p={}", js_sys::encode_uri_component(&p))).unwrap_or_default();
        let href = format!("{}{}{}#tab={}{p}", loc.origin().unwrap_or_default(), loc.pathname().unwrap_or_default(), loc.search().unwrap_or_default(), js_sys::encode_uri_component(id));
        match self.win.open_with_url_and_target(&href, "_blank") {
            Ok(Some(w)) => {
                let _ = w.set_opener(&JsValue::NULL);
            }
            _ => {
                // The browser blocked it (it came a moment after the click): offer a link.
                if let Some(a) = self.doc.get_element_by_id("newtab") {
                    let _ = a.set_attribute("href", &href);
                    a.set_text_content(Some(&format!("The page opened a new tab{}. Open it", if url.is_empty() { String::new() } else { format!(" ({url})") })));
                    let _ = a.class_list().remove_1("hide");
                }
            }
        }
    }

    fn on_info(&self, i: Info) {
        match i {
            Info::Paired(rec) => {
                if let Some(s) = self.storage() {
                    let _ = s.set_item(PAIR_KEY, &rec);
                }
                self.add_log("paired; this device reconnects with no code from now on".into());
            }
            Info::PairFailed(why) => {
                self.add_log(format!("pairing failed: {why}"));
                // A code is good for one device and about ten minutes, and a QR code printed
                // earlier can be an old one: say where the current one is.
                let why = if why.contains("expired") {
                    "that code has expired or was already used. Run `rb-host pair` on the host for the current one".to_string()
                } else {
                    why
                };
                self.hp2p.borrow_mut().take();
                self.link.borrow_mut().take();
                self.set_status(&format!("Pairing failed: {why}"));
                let _ = self.handle.set_attribute("data-link", "none");
                self.show_pairing(PairView::Unpaired);
                self.set_panel(true);
            }
            Info::Route(r) => {
                let rtt = r.rtt_ms.map(|ms| format!(", {ms:.0} ms round trip")).unwrap_or_default();
                if let Some(e) = self.doc.get_element_by_id("route") {
                    e.set_text_content(Some(&if r.name == "none" { String::new() } else { format!("Connected {}{rtt}.", r.long) }));
                }
                if let Some(e) = self.doc.get_element_by_id("route-badge") {
                    e.set_text_content(Some(if r.name == "none" { "" } else { r.short }));
                }
                let _ = self.handle.set_attribute("data-route", r.short);
                self.add_log(format!("route: {} ({}){rtt}", r.short, r.name));
            }
            Info::Log(l) => self.add_log(l),
            Info::Group => self.render_group(),
        }
    }

    fn add_log(&self, line: String) {
        let t = js_sys::Date::new_0();
        let stamp = format!("{:02}:{:02}:{:02}", t.get_hours(), t.get_minutes(), t.get_seconds());
        let mut log = self.log.borrow_mut();
        // Lines can be long reports; keep the panel readable.
        for l in line.lines() {
            log.push_back(format!("{stamp} {l}"));
        }
        while log.len() > 60 {
            log.pop_front();
        }
        if let Some(e) = self.doc.get_element_by_id("log") {
            e.set_text_content(Some(&log.iter().cloned().collect::<Vec<_>>().join("\n")));
        }
    }

    fn show_pairing(&self, v: PairView) {
        let show = |id: &str, on: bool| {
            if let Some(e) = self.doc.get_element_by_id(id) {
                let _ = e.class_list().toggle_with_force("hide", !on);
            }
        };
        show("pair", v == PairView::Unpaired);
        show("unpair", v == PairView::Paired);
        show("how", v == PairView::Unpaired);
        show("conn-log", v != PairView::Local);
    }

    /// The code field and the button that forgets the host.
    fn wire_pairing(self: Rc<Self>) -> Result<(), JsValue> {
        let code: HtmlInputElement = el(&self.doc, "code")?;
        let go: HtmlElement = el(&self.doc, "pair-go")?;
        let a = self.clone();
        let c = code.clone();
        let submit = Rc::new(move || {
            let v = c.value().trim().to_string();
            if v.is_empty() {
                let _ = c.focus();
                return;
            }
            c.set_value("");
            a.clone().start_hp2p(Start::Code(v));
        });
        let f = submit.clone();
        listen::<MouseEvent>(go.as_ref(), "click", false, move |_| f());
        let f = submit.clone();
        listen::<KeyboardEvent>(code.as_ref(), "keydown", false, move |e| {
            if e.key() == "Enter" {
                e.prevent_default();
                f();
            }
        });
        let key_go: HtmlElement = el(&self.doc, "key-go")?;
        let a = self.clone();
        listen::<MouseEvent>(key_go.as_ref(), "click", false, move |_| {
            wasm_bindgen_futures::spawn_local(a.clone().use_key());
        });
        let a = self.clone();
        listen::<MouseEvent>(el::<HtmlElement>(&self.doc, "group-signin")?.as_ref(), "click", false, move |_| {
            wasm_bindgen_futures::spawn_local(a.clone().group_signin());
        });
        let a = self.clone();
        listen::<MouseEvent>(el::<HtmlElement>(&self.doc, "group-go")?.as_ref(), "click", false, move |_| {
            wasm_bindgen_futures::spawn_local(a.clone().group_hosts());
        });
        let a = self.clone();
        listen::<MouseEvent>(el::<HtmlElement>(&self.doc, "group-leave")?.as_ref(), "click", false, move |_| {
            group::leave();
            a.add_log("left the device group".into());
            a.render_group();
        });
        self.render_group();
        // Pick up the group's news (a revocation, this browser's cert) from the Worker.
        let a = self.clone();
        wasm_bindgen_futures::spawn_local(async move {
            if group::membership().is_some() {
                if let Err(e) = group::sync(&a.worker).await {
                    a.add_log(format!("device group: {e:#}"));
                }
                a.render_group();
            }
        });
        let unpair: HtmlElement = el(&self.doc, "unpair")?;
        let a = self.clone();
        listen::<MouseEvent>(unpair.as_ref(), "click", false, move |_| {
            if let Some(l) = a.hp2p.borrow_mut().take() {
                l.stop();
            }
            a.link.borrow_mut().take();
            if let Some(s) = a.storage() {
                let _ = s.remove_item(PAIR_KEY);
            }
            a.set_status("Not paired with a host");
            let _ = a.handle.set_attribute("data-link", "none");
            let _ = a.handle.remove_attribute("data-route");
            if let Some(e) = a.doc.get_element_by_id("route") {
                e.set_text_content(None);
            }
            if let Some(e) = a.doc.get_element_by_id("route-badge") {
                e.set_text_content(None);
            }
            a.show_pairing(PairView::Unpaired);
        });
        // Close the session when the page goes away, so the host can take the next one at once.
        let a = self.clone();
        listen::<web_sys::Event>(&self.win, "pagehide", true, move |_| {
            if let Some(l) = a.hp2p.borrow().as_ref() {
                l.close_now();
            }
            if let Some(sh) = tabs::get() {
                sh.leave();
            }
        });
        Ok(())
    }

    /// The Device group part of the panel: hidden when this browser is in no group.
    fn render_group(&self) {
        let show = |id: &str, on: bool| {
            if let Some(e) = self.doc.get_element_by_id(id) {
                let _ = e.class_list().toggle_with_force("hide", !on);
            }
        };
        let (note, pending, member) = match group::standing() {
            group::Standing::None => {
                show("group", false);
                return;
            }
            group::Standing::Pending => (
                "This browser joined your device group and waits to be signed in: touch a security key that is a root of the group (`hp2p group add-key` adds one).".to_string(),
                true,
                false,
            ),
            group::Standing::Member { members } => (format!("In your device group ({members} devices): the group's hosts connect with no code."), false, true),
        };
        show("group", true);
        if let Some(e) = self.doc.get_element_by_id("group-note") {
            e.set_text_content(Some(&note));
        }
        show("group-signin", pending);
        show("group-go", member);
        show("group-leave", true);
    }

    fn group_note(&self, text: &str) {
        if let Some(e) = self.doc.get_element_by_id("group-note") {
            e.set_text_content(Some(text));
        }
    }

    /// Touch a security key that is a root of the group to sign this browser in.
    async fn group_signin(self: Rc<Self>) {
        self.group_note("Enter the key's PIN if asked, then touch it.");
        let prf = match key::touch_prf(&self.worker).await {
            Ok(p) => p,
            Err(e) => return self.group_note(&format!("Security key: {e:#}")),
        };
        match group::admit_self(&self.worker, &prf).await {
            Ok(()) => {
                self.add_log("signed in to the device group".into());
                self.render_group();
            }
            Err(e) => self.group_note(&format!("Signing in: {e:#}")),
        }
    }

    /// List the group's hosts, and connect to one.
    async fn group_hosts(self: Rc<Self>) {
        let list_el = self.doc.get_element_by_id("group-list");
        if let Some(l) = &list_el {
            l.set_text_content(None);
        }
        let hosts = match group::hosts(&self.worker).await {
            Ok(h) => h,
            Err(e) => return self.group_note(&format!("Device group: {e:#}")),
        };
        let online: Vec<_> = hosts.iter().filter(|h| h.online).cloned().collect();
        match online.as_slice() {
            [] if hosts.is_empty() => self.group_note("No host is in the group yet: pair one with a device in the group (`hp2p pair` with the host's code)."),
            [] => self.group_note("The group's hosts are offline right now."),
            [one] => {
                self.add_log(format!("device group: connecting to {}", one.name.clone().unwrap_or_default()));
                self.clone().start_hp2p(Start::Group(one.id.clone()));
            }
            many => {
                self.group_note("Which host?");
                let Some(list) = list_el else { return };
                for h in many {
                    let Ok(b) = self.doc.create_element("button") else { continue };
                    let _ = b.set_attribute("class", "plain");
                    b.set_text_content(Some(h.name.as_deref().unwrap_or("a host")));
                    let (a, dev) = (self.clone(), h.id.clone());
                    listen::<MouseEvent>(b.as_ref(), "click", false, move |_| {
                        if let Some(l) = a.doc.get_element_by_id("group-list") {
                            l.set_text_content(None);
                        }
                        a.clone().start_hp2p(Start::Group(dev.clone()));
                    });
                    let _ = list.append_child(&b);
                }
            }
        }
    }

    fn key_note(&self, text: &str) {
        if let Some(e) = self.doc.get_element_by_id("key-note") {
            e.set_text_content(Some(text));
            let _ = e.class_list().toggle_with_force("hide", text.is_empty());
        }
    }

    /// Touch the security key, find the hosts enrolled with it, and connect to one.
    async fn use_key(self: Rc<Self>) {
        self.key_note("Enter the key's PIN if asked, then touch it.");
        let list_el = self.doc.get_element_by_id("key-list");
        if let Some(l) = &list_el {
            l.set_text_content(None);
        }
        let id = match key::touch(&self.worker).await {
            Ok(id) => id,
            Err(e) => return self.key_note(&format!("Security key: {e:#}")),
        };
        let hosts = match key::hosts(&id).await {
            Ok(h) => h,
            Err(e) => return self.key_note(&format!("Security key: {e:#}")),
        };
        let keep = self.doc.get_element_by_id("key-keep").and_then(|e| e.dyn_into::<HtmlInputElement>().ok()).map(|e| e.checked()).unwrap_or(false);
        let online: Vec<_> = hosts.iter().filter(|h| h.online).cloned().collect();
        match online.as_slice() {
            [] if hosts.is_empty() => self.key_note("No host is enrolled with this key yet: run `rb-host key enroll` on it."),
            [] => self.key_note("The hosts enrolled with this key are offline right now."),
            [one] => {
                self.key_note("");
                self.add_log(format!("security key: connecting to {}", one.name.clone().unwrap_or_default()));
                self.clone().start_hp2p(Start::Key { key: id, dev: one.id.clone(), keep });
            }
            many => {
                self.key_note("Which host?");
                let Some(list) = list_el else { return };
                for h in many {
                    let Ok(b) = self.doc.create_element("button") else { continue };
                    let _ = b.set_attribute("class", "plain");
                    b.set_text_content(Some(h.name.as_deref().unwrap_or("a host")));
                    let (a, id, dev) = (self.clone(), id.clone(), h.id.clone());
                    listen::<MouseEvent>(b.as_ref(), "click", false, move |_| {
                        a.key_note("");
                        if let Some(l) = a.doc.get_element_by_id("key-list") {
                            l.set_text_content(None);
                        }
                        a.clone().start_hp2p(Start::Key { key: id.clone(), dev: dev.clone(), keep });
                    });
                    let _ = list.append_child(&b);
                }
            }
        }
    }

    fn on_link(self: &Rc<Self>, s: LinkState) {
        let _ = self.handle.set_attribute("data-link", match s {
            LinkState::Connecting => "connecting",
            LinkState::Open => "open",
            LinkState::Closed => "closed",
        });
        match s {
            LinkState::Connecting => self.set_status("Connecting to your host…"),
            LinkState::Closed => self.set_status("Lost the host, retrying…"),
            LinkState::Open => {
                self.set_status("Connected to your host");
                let has_tab = self.tab.borrow().is_some() || self.want_url.borrow().is_some() || self.profile.borrow().is_some();
                if has_tab {
                    self.bind_tab();
                } else {
                    // A new native tab. A host that knows profiles says so straight after its
                    // hello ([`ToClient::Browsers`]), and this tab shows the start page; an older
                    // host shows the tab used last, as before.
                    self.deciding.set(true);
                    let me = Rc::downgrade(self);
                    let f = Closure::once_into_js(move || {
                        if let Some(a) = me.upgrade() {
                            if a.deciding.replace(false) {
                                a.bind_tab();
                            }
                        }
                    });
                    let _ = self.win.set_timeout_with_callback_and_timeout_and_arguments_0(f.unchecked_ref(), 1500);
                }
            }
        }
    }

    /// Tell the host which remote tab this native tab shows, and how big it is.
    fn bind_tab(&self) {
        let (width, height, scale) = self.view();
        // A fresh connection, or another tab, starts at a key picture.
        self.video.lost.set(true);
        self.video.asked.set(true);
        let (id, url, visible) = (self.tab.borrow().clone(), self.want_url.borrow().clone(), self.visible());
        match self.profile.borrow().clone() {
            // A host that predates profiles never named one.
            Some(p) => self.send(ToHost::Open { profile: Some(p), id, url, visible }),
            // Which remote tab this native tab shows. A host that predates native tabs skips it.
            None => self.send(ToHost::Tab { id, url, visible }),
        }
        self.send(ToHost::Hello { version: rb_proto::VERSION, width, height, scale, video: self.can_video() });
        // The host starts every viewer on pixels; ask again for the mirror.
        self.held_ack.set(None);
        if let Some(m) = self.mirror.borrow().as_ref() {
            m.reset();
        }
        self.update_surface();
        if self.mirror_on.get() {
            self.send(ToHost::Mirror { on: true });
        }
    }

    /// Keep this native tab's remote tab and profile across a reload.
    fn remember(&self) {
        let Some(ss) = self.win.session_storage().ok().flatten() else { return };
        for (k, v) in [(TAB_KEY, self.tab.borrow().clone()), (PROFILE_KEY, self.profile.borrow().clone())] {
            let _ = match v {
                Some(v) => ss.set_item(k, &v),
                None => ss.remove_item(k),
            };
        }
    }

    fn on_message(self: Rc<Self>, m: ToClient) {
        match m {
            ToClient::Hello { .. } => {}
            ToClient::Frame { seq, width, height, jpeg } => {
                self.frame_size.set(Some((width as f64, height as f64)));
                wasm_bindgen_futures::spawn_local(async move {
                    if let Err(e) = self.draw(&jpeg).await {
                        web_sys::console::warn_2(&"could not draw frame".into(), &e);
                    }
                    // Acking after drawing keeps at most one frame in flight, so a slow link
                    // gets fewer, fresher frames instead of a queue. While the mirror is shown
                    // the ack waits, so no frames are sent that nobody sees.
                    if self.showing_mirror.get() {
                        self.held_ack.set(Some(seq));
                    } else {
                        self.send(ToHost::FrameAck { seq });
                    }
                });
            }
            ToClient::Video { key, codec, width, height, data } => {
                self.frame_size.set(Some((width as f64, height as f64)));
                self.video_picture(key, codec, &data);
            }
            ToClient::Page { .. } if self.tabbed.get() => {}
            ToClient::Page { url, title, .. } => {
                if self.doc.active_element().map(|e| e != *self.url.unchecked_ref::<web_sys::Element>()).unwrap_or(true) {
                    self.url.set_value(&url);
                }
                self.doc.set_title(if title.is_empty() { "remote-browser" } else { &title });
            }
            ToClient::Mirror(m) => {
                let view = self.mirror.borrow().clone();
                if let Some(v) = view {
                    v.handle(m);
                }
            }
            ToClient::Error { message } => {
                self.set_status(&message);
                self.start_note(&message);
                web_sys::console::warn_1(&message.into());
            }
            ToClient::Browsers(b) => {
                *self.default_profile.borrow_mut() = b.default.clone();
                let made = self.pending_new.borrow().clone().filter(|n| b.profiles.iter().any(|p| p.name.eq_ignore_ascii_case(n)));
                *self.browsers.borrow_mut() = Some(b);
                if self.deciding.replace(false) {
                    self.show_start(true);
                }
                self.render_start();
                if let Some(name) = made {
                    self.pending_new.borrow_mut().take();
                    self.open_in(Some(name), None, None);
                }
            }
            ToClient::Bound { profile, default } => {
                *self.default_profile.borrow_mut() = default;
                match profile {
                    Some(p) => {
                        *self.profile.borrow_mut() = Some(p);
                        self.show_start(false);
                    }
                    None => {
                        // Its browser was quit or would not start: the start page, to pick again.
                        self.profile.borrow_mut().take();
                        self.tab.borrow_mut().take();
                        self.show_start(true);
                    }
                }
                self.remember();
                self.render_start();
            }
            ToClient::Status { message } => {
                self.set_status(&message);
                self.start_note(&message);
            }
            ToClient::Tab { id, url, title, index } => {
                self.tabbed.set(true);
                *self.tab.borrow_mut() = Some(id);
                self.remember();
                *self.want_url.borrow_mut() = Some(url.clone()).filter(|u| !u.is_empty() && u != "about:blank");
                if self.doc.active_element().map(|e| e != *self.url.unchecked_ref::<web_sys::Element>()).unwrap_or(true) {
                    self.url.set_value(&url);
                }
                self.doc.set_title(if title.is_empty() { if url.is_empty() || url == "about:blank" { "remote-browser" } else { &url } } else { &title });
                self.set_address(&url, index);
            }
            ToClient::Opened { id, url } => self.open_native_tab(&id, &url),
            ToClient::Closed => {
                self.tab.borrow_mut().take();
                self.want_url.borrow_mut().take();
                if let Some(ss) = self.win.session_storage().ok().flatten() {
                    let _ = ss.remove_item(TAB_KEY);
                }
                // A native tab the page opened can close; any other shows another remote tab.
                let _ = self.win.close();
                self.set_status("The page closed its tab");
                let profile = self.profile.borrow().clone();
                self.send(match profile {
                    Some(p) => ToHost::Open { profile: Some(p), id: None, url: None, visible: self.visible() },
                    None => ToHost::Tab { id: None, url: None, visible: self.visible() },
                });
            }
            ToClient::Idle => self.set_status("Showing in another tab. Click here to show it here."),
        }
    }

    /// Show the mirror when it is on and usable, the pixels otherwise.
    fn update_surface(&self) {
        let (w, h, _) = self.view();
        let usable = self.mirror_on.get() && self.mirror.borrow().as_ref().map(|m| m.usable(w as f32, h as f32)).unwrap_or(false);
        if usable == self.showing_mirror.get() {
            return;
        }
        self.showing_mirror.set(usable);
        if let Some(f) = self.doc.get_element_by_id("mirror") {
            let _ = f.class_list().toggle_with_force("on", usable);
        }
        if !usable {
            // Back to pixels: let frames flow again, and ask for a fresh one now.
            if let Some(seq) = self.held_ack.take() {
                self.send(ToHost::FrameAck { seq });
            }
            self.send(ToHost::Refresh);
        }
    }

    async fn draw(&self, jpeg: &[u8]) -> Result<(), JsValue> {
        let arr = js_sys::Array::of1(&js_sys::Uint8Array::from(jpeg));
        let opts = BlobPropertyBag::new();
        opts.set_type("image/jpeg");
        let blob = Blob::new_with_u8_array_sequence_and_options(&arr, &opts)?;
        let bmp: ImageBitmap = JsFuture::from(self.win.create_image_bitmap_with_blob(&blob)?).await?.dyn_into()?;
        self.ctx.draw_image_with_image_bitmap_and_dw_and_dh(&bmp, 0.0, 0.0, self.canvas.width() as f64, self.canvas.height() as f64)?;
        bmp.close();
        Ok(())
    }

    /// Whether this browser can decode the host's video. WebCodecs needs a secure page
    /// (https, or localhost); elsewhere the host sends JPEG frames.
    fn can_video(&self) -> bool {
        cfg!(web_sys_unstable_apis)
            && self.win.is_secure_context()
            && js_sys::Reflect::has(&self.win, &"VideoDecoder".into()).unwrap_or(false)
    }

    #[cfg(not(web_sys_unstable_apis))]
    fn video_picture(self: &Rc<Self>, _key: bool, _codec: Option<String>, _data: &[u8]) {}

    #[cfg(web_sys_unstable_apis)]
    fn video_picture(self: &Rc<Self>, key: bool, codec: Option<String>, data: &[u8]) {
        let v = &self.video;
        if key {
            let codec = codec.unwrap_or_else(|| "avc1.42c01f".into());
            let fresh = match &*v.decoder.borrow() {
                Some((d, c)) => *c != codec || d.state() == CodecState::Closed,
                None => true,
            };
            if fresh {
                match self.make_decoder(&codec) {
                    Ok(d) => *v.decoder.borrow_mut() = Some((d, codec)),
                    Err(e) => {
                        web_sys::console::warn_2(&"could not start the video decoder".into(), &e);
                        return;
                    }
                }
            }
            v.lost.set(false);
            v.asked.set(false);
        } else if v.lost.get() {
            // Pictures after a gap do not decode on their own: wait for a key picture.
            if !v.asked.replace(true) {
                self.send(ToHost::NeedKeyframe);
            }
            return;
        }
        let ok = (|| -> Result<(), JsValue> {
            let b = v.decoder.borrow();
            let (d, _) = b.as_ref().ok_or("no decoder")?;
            if d.state() != CodecState::Configured {
                return Err("decoder closed".into());
            }
            let ts = v.ts.get() + 1.0;
            v.ts.set(ts);
            let kind = if key { EncodedVideoChunkType::Key } else { EncodedVideoChunkType::Delta };
            let init = EncodedVideoChunkInit::new(&js_sys::Uint8Array::from(data), ts as i32, kind);
            d.decode(&EncodedVideoChunk::new(&init)?)
        })();
        if let Err(e) = ok {
            web_sys::console::warn_2(&"could not decode video".into(), &e);
            self.video_lost();
        }
    }

    #[cfg(web_sys_unstable_apis)]
    fn video_lost(&self) {
        self.video.lost.set(true);
        if !self.video.asked.replace(true) {
            self.send(ToHost::NeedKeyframe);
        }
    }

    #[cfg(web_sys_unstable_apis)]
    fn make_decoder(self: &Rc<Self>, codec: &str) -> Result<VideoDecoder, JsValue> {
        if let Some((old, _)) = self.video.decoder.borrow_mut().take() {
            if old.state() != CodecState::Closed {
                let _ = old.close();
            }
        }
        let a = self.clone();
        let output = Closure::<dyn FnMut(VideoFrame)>::new(move |f: VideoFrame| {
            let (w, h) = (a.canvas.width() as f64, a.canvas.height() as f64);
            if let Err(e) = a.ctx.draw_image_with_video_frame_and_dw_and_dh(&f, 0.0, 0.0, w, h) {
                web_sys::console::warn_2(&"could not draw video".into(), &e);
            }
            f.close();
        });
        let b = self.clone();
        let error = Closure::<dyn FnMut(JsValue)>::new(move |e: JsValue| {
            web_sys::console::warn_2(&"video decoder error".into(), &e);
            b.video_lost();
        });
        let d = VideoDecoder::new(&VideoDecoderInit::new(error.as_ref().unchecked_ref(), output.as_ref().unchecked_ref()))?;
        // The decoder lives as long as the page, so its callbacks do too.
        output.forget();
        error.forget();
        let cfg = VideoDecoderConfig::new(codec);
        cfg.set_optimize_for_latency(true);
        d.configure(&cfg)?;
        Ok(d)
    }

    /// Canvas position to page position in CSS pixels.
    fn page_pos(&self, client_x: f64, client_y: f64) -> (f32, f32) {
        let r = self.canvas.get_bounding_client_rect();
        // Before the first frame, the page is the size this view asked for, so positions map one to one.
        let (fw, fh) = self.frame_size.get().unwrap_or((r.width(), r.height()));
        let x = (client_x - r.left()) * fw / r.width().max(1.0);
        let y = (client_y - r.top()) * fh / r.height().max(1.0);
        (x as f32, y as f32)
    }

    fn mods(&self, alt: bool, ctrl: bool, meta: bool, shift: bool) -> u8 {
        use rb_proto::mods::*;
        let m = (alt as u8 * ALT) | (ctrl as u8 * CTRL) | (meta as u8 * META) | (shift as u8 * SHIFT);
        rb_proto::host_mods(m, self.cmd_is_ctrl.get())
    }

    fn mouse(&self, kind: MouseKind, e: &MouseEvent, dx: f64, dy: f64) {
        let (x, y) = self.page_pos(e.client_x() as f64, e.client_y() as f64);
        let button = if matches!(kind, MouseKind::Down | MouseKind::Up) { Button::from_dom(e.button()) } else { Button::None };
        self.send(ToHost::Mouse(Mouse {
            kind,
            x,
            y,
            button,
            buttons: e.buttons() as u8,
            clicks: if matches!(kind, MouseKind::Down | MouseKind::Up) { e.detail().clamp(1, 3) as u8 } else { 0 },
            mods: self.mods(e.alt_key(), e.ctrl_key(), e.meta_key(), e.shift_key()),
            dx: dx as f32,
            dy: dy as f32,
        }));
    }

    fn tap(&self, x: f64, y: f64) {
        let (x, y) = self.page_pos(x, y);
        let m = |kind, buttons| ToHost::Mouse(Mouse { kind, x, y, button: Button::Left, buttons, clicks: 1, mods: 0, dx: 0.0, dy: 0.0 });
        self.send(m(MouseKind::Move, 0));
        self.send(m(MouseKind::Down, 1));
        self.send(m(MouseKind::Up, 0));
    }

    fn wheel_at(&self, x: f64, y: f64, dx: f64, dy: f64) {
        let (x, y) = self.page_pos(x, y);
        self.send(ToHost::Mouse(Mouse { kind: MouseKind::Wheel, x, y, button: Button::None, buttons: 0, clicks: 0, mods: 0, dx: dx as f32, dy: dy as f32 }));
    }

    fn wire_input(self: Rc<Self>) {
        let c: &EventTarget = self.canvas.as_ref();

        // Pointer: a mouse goes across as is; a finger taps, and drags to scroll.
        let a = self.clone();
        listen::<PointerEvent>(c, "pointerdown", false, move |e| {
            e.prevent_default();
            if a.panel_open() {
                // A tap on the page closes the panel rather than clicking through it.
                a.set_panel(false);
                return;
            }
            if e.pointer_type() == "touch" {
                let (x, y) = (e.client_x() as f64, e.client_y() as f64);
                a.touch.set(Some(Touch { x, y, last_x: x, last_y: y, scrolling: false }));
            } else {
                // On a phone, focusing the field opens the keyboard, so that waits for the keyboard button.
                let _ = a.keys.focus();
                let _ = a.canvas.set_pointer_capture(e.pointer_id());
                a.mouse(MouseKind::Down, &e, 0.0, 0.0);
            }
        });
        let a = self.clone();
        listen::<PointerEvent>(c, "pointermove", false, move |e| {
            if e.pointer_type() == "touch" {
                if let Some(mut t) = a.touch.get() {
                    let (x, y) = (e.client_x() as f64, e.client_y() as f64);
                    if !t.scrolling && ((x - t.x).abs() > 8.0 || (y - t.y).abs() > 8.0) {
                        t.scrolling = true;
                    }
                    if t.scrolling {
                        a.wheel_at(x, y, t.last_x - x, t.last_y - y);
                    }
                    t.last_x = x;
                    t.last_y = y;
                    a.touch.set(Some(t));
                }
            } else {
                a.mouse(MouseKind::Move, &e, 0.0, 0.0);
            }
        });
        let a = self.clone();
        listen::<PointerEvent>(c, "pointerup", false, move |e| {
            if e.pointer_type() == "touch" {
                if let Some(t) = a.touch.take() {
                    if !t.scrolling {
                        a.tap(t.x, t.y);
                    }
                }
            } else {
                a.mouse(MouseKind::Up, &e, 0.0, 0.0);
            }
        });
        let a = self.clone();
        listen::<PointerEvent>(c, "pointercancel", false, move |_| a.touch.set(None));
        let a = self.clone();
        listen::<WheelEvent>(c, "wheel", false, move |e| {
            e.prevent_default();
            // deltaMode 1 is lines, 2 is pages.
            let k = match e.delta_mode() { 1 => 40.0, 2 => 800.0, _ => 1.0 };
            a.mouse(MouseKind::Wheel, &e, e.delta_x() * k, e.delta_y() * k);
        });
        listen::<MouseEvent>(c, "contextmenu", false, |e| e.prevent_default());

        // Keyboard, through the hidden field.
        let k: &EventTarget = self.keys.as_ref();
        let a = self.clone();
        listen::<KeyboardEvent>(k, "keydown", false, move |e| a.key(&e, true));
        let a = self.clone();
        listen::<KeyboardEvent>(k, "keyup", false, move |e| a.key(&e, false));
        // Phone keyboards and IMEs send text, not keys.
        let a = self.clone();
        listen::<InputEvent>(k, "input", false, move |e| {
            if let Some(t) = e.data() {
                if !t.is_empty() {
                    a.send(ToHost::Text { text: t });
                }
            }
            a.keys.set_value("");
        });
        let a = self.clone();
        listen::<ClipboardEvent>(k, "paste", false, move |e| {
            e.prevent_default();
            if let Some(t) = e.clipboard_data().and_then(|d| d.get_data("text/plain").ok()) {
                a.send(ToHost::Text { text: t });
            }
        });
    }

    fn key(&self, e: &KeyboardEvent, down: bool) {
        let key = e.key();
        // 229 / "Process" / "Unidentified" come from IMEs and phone keyboards; their text arrives as an input event.
        if e.key_code() == 229 || key == "Process" || key == "Unidentified" || e.is_composing() {
            return;
        }
        let mods = self.mods(e.alt_key(), e.ctrl_key(), e.meta_key(), e.shift_key());
        // Let the local browser paste, so the paste event can carry the local clipboard across.
        if down && mods == rb_proto::mods::CTRL && key.eq_ignore_ascii_case("v") {
            return;
        }
        e.prevent_default();
        self.send(ToHost::Key(Key {
            down,
            text: if down { rb_proto::key_text(&key, mods) } else { None },
            key,
            code: e.code(),
            key_code: e.key_code(),
            mods,
            repeat: e.repeat(),
        }));
    }

    fn wire_toolbar(self: Rc<Self>) -> Result<(), JsValue> {
        let a = self.clone();
        listen::<KeyboardEvent>(self.url.as_ref(), "keydown", false, move |e| {
            if e.key() == "Enter" {
                e.prevent_default();
                a.send(ToHost::Navigate { url: a.url.value() });
                let _ = a.keys.focus();
            }
        });
        for (id, action) in [("back", NavAction::Back), ("forward", NavAction::Forward), ("reload", NavAction::Reload)] {
            let a = self.clone();
            let b: HtmlElement = el(&self.doc, id)?;
            listen::<MouseEvent>(b.as_ref(), "click", false, move |_| {
                a.send(ToHost::Go(action));
                let _ = a.keys.focus();
            });
        }
        let a = self.clone();
        let kbd: HtmlElement = el(&self.doc, "kbd")?;
        listen::<MouseEvent>(kbd.as_ref(), "click", false, move |_| {
            let _ = a.keys.focus();
        });
        Ok(())
    }

    fn panel_open(&self) -> bool {
        self.panel.class_list().contains("open")
    }

    fn set_panel(&self, open: bool) {
        let _ = self.panel.class_list().toggle_with_force("open", open);
        let _ = self.handle.set_attribute("aria-expanded", if open { "true" } else { "false" });
        if !open {
            let _ = self.keys.focus();
        }
    }

    fn storage(&self) -> Option<web_sys::Storage> {
        self.win.local_storage().ok().flatten()
    }

    /// Put the button at (x, y), kept inside the window.
    fn place_handle(&self, x: f64, y: f64) {
        let w = self.win.inner_width().ok().and_then(|v| v.as_f64()).unwrap_or(800.0);
        let h = self.win.inner_height().ok().and_then(|v| v.as_f64()).unwrap_or(600.0);
        let size = self.handle.offset_width().max(44) as f64;
        let x = x.clamp(4.0, (w - size - 4.0).max(4.0));
        let y = y.clamp(4.0, (h - size - 4.0).max(4.0));
        let st = self.handle.style();
        let _ = st.set_property("left", &format!("{x}px"));
        let _ = st.set_property("top", &format!("{y}px"));
        let _ = st.set_property("right", "auto");
        let _ = st.set_property("bottom", "auto");
    }

    fn restore_handle(&self) {
        let saved = self.storage().and_then(|s| s.get_item("rb.handle").ok().flatten());
        if let Some((x, y)) = saved.as_deref().and_then(|v| v.split_once(',')) {
            if let (Ok(x), Ok(y)) = (x.parse(), y.parse()) {
                self.place_handle(x, y);
            }
        }
    }

    /// The options button: drag it anywhere, tap it to open or close the panel.
    fn wire_handle(self: Rc<Self>) -> Result<(), JsValue> {
        self.restore_handle();
        let h: &EventTarget = self.handle.as_ref();
        let a = self.clone();
        listen::<PointerEvent>(h, "pointerdown", false, move |e| {
            e.prevent_default();
            let r = a.handle.get_bounding_client_rect();
            let (x, y) = (e.client_x() as f64, e.client_y() as f64);
            a.drag.set(Some(Drag { start_x: x, start_y: y, off_x: x - r.left(), off_y: y - r.top(), moved: false }));
            let _ = a.handle.set_pointer_capture(e.pointer_id());
        });
        let a = self.clone();
        listen::<PointerEvent>(h, "pointermove", false, move |e| {
            let Some(mut d) = a.drag.get() else { return };
            let (x, y) = (e.client_x() as f64, e.client_y() as f64);
            if !d.moved && ((x - d.start_x).abs() > 5.0 || (y - d.start_y).abs() > 5.0) {
                d.moved = true;
            }
            if d.moved {
                a.place_handle(x - d.off_x, y - d.off_y);
            }
            a.drag.set(Some(d));
        });
        let a = self.clone();
        listen::<PointerEvent>(h, "pointerup", false, move |_| {
            let Some(d) = a.drag.take() else { return };
            if d.moved {
                let r = a.handle.get_bounding_client_rect();
                if let Some(s) = a.storage() {
                    let _ = s.set_item("rb.handle", &format!("{},{}", r.left().round(), r.top().round()));
                }
            } else {
                a.set_panel(!a.panel_open());
            }
        });
        let a = self.clone();
        listen::<PointerEvent>(h, "pointercancel", false, move |_| a.drag.set(None));
        // Keyboard users: Enter or Space on the focused button.
        let a = self.clone();
        listen::<KeyboardEvent>(h, "keydown", false, move |e| {
            if e.key() == "Enter" || e.key() == " " {
                e.prevent_default();
                a.set_panel(!a.panel_open());
            }
        });
        let a = self.clone();
        listen::<web_sys::Event>(&self.win, "resize", true, move |_| a.restore_handle());

        let reset: HtmlElement = el(&self.doc, "reset-handle")?;
        let a = self.clone();
        listen::<MouseEvent>(reset.as_ref(), "click", false, move |_| {
            if let Some(s) = a.storage() {
                let _ = s.remove_item("rb.handle");
            }
            let st = a.handle.style();
            for p in ["left", "top", "right", "bottom"] {
                let _ = st.remove_property(p);
            }
        });

        let mirror: HtmlInputElement = el(&self.doc, "mirror-on")?;
        self.mirror_on.set(self.storage().and_then(|s| s.get_item("rb.mirror").ok().flatten()).as_deref() == Some("1"));
        mirror.set_checked(self.mirror_on.get());
        let a = self.clone();
        let c = mirror.clone();
        listen::<web_sys::Event>(mirror.as_ref(), "change", false, move |_| {
            a.mirror_on.set(c.checked());
            if let Some(s) = a.storage() {
                let _ = s.set_item("rb.mirror", if c.checked() { "1" } else { "0" });
            }
            if !c.checked() {
                if let Some(m) = a.mirror.borrow().as_ref() {
                    m.reset();
                }
            }
            a.send(ToHost::Mirror { on: c.checked() });
            a.update_surface();
        });

        let cmd: HtmlInputElement = el(&self.doc, "cmd-ctrl")?;
        if let Some(v) = self.storage().and_then(|s| s.get_item("rb.cmdctrl").ok().flatten()) {
            self.cmd_is_ctrl.set(v == "1");
        }
        cmd.set_checked(self.cmd_is_ctrl.get());
        let a = self.clone();
        let c = cmd.clone();
        listen::<web_sys::Event>(cmd.as_ref(), "change", false, move |_| {
            a.cmd_is_ctrl.set(c.checked());
            if let Some(s) = a.storage() {
                let _ = s.set_item("rb.cmdctrl", if c.checked() { "1" } else { "0" });
            }
        });
        Ok(())
    }
}
