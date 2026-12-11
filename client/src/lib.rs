//! remote-browser web client. All of it is Rust; the page only loads it and calls [`start`].
mod mirror;
mod transport;

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use mirror::MirrorView;
use rb_proto::{Button, Key, Mouse, MouseKind, NavAction, ToClient, ToHost};
use transport::{LinkState, Transport, WsTransport};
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
    link: RefCell<Option<Rc<WsTransport>>>,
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

/// Start the client. Expects #screen (canvas), #mirror (sandboxed iframe), #keys and #url (inputs), #status, #how,
/// #handle, #panel, #cmd-ctrl and #mirror-on (checkboxes) and #back, #forward, #reload, #kbd, #reset-handle buttons.
#[wasm_bindgen]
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
    });
    let frame: HtmlIFrameElement = el(&doc, "mirror")?;
    *app.mirror.borrow_mut() = Some(MirrorView::new(win.clone(), frame, Rc::new(MirrorSink(Rc::downgrade(&app)))));

    let loc = win.location();
    let token = loc.hash()?.trim_start_matches('#').split('&').find_map(|kv| kv.strip_prefix("t=").map(str::to_string)).unwrap_or_default();
    let scheme = if loc.protocol()? == "https:" { "wss" } else { "ws" };
    let ws_url = format!("{scheme}://{}/ws?t={}", loc.host()?, js_sys::encode_uri_component(&token));

    app.clone().wire_input();
    app.clone().wire_toolbar()?;
    app.clone().wire_handle()?;

    if token.is_empty() {
        // Opened without a host behind it (the public site): there is nothing to connect to
        // until pairing exists, so say so and show the docs.
        app.set_status("Not connected");
        app.handle.set_attribute("data-link", "none")?;
        app.set_panel(true);
    } else {
        let how: HtmlElement = el(&doc, "how")?;
        how.style().set_property("display", "none")?;
        let a = app.clone();
        let b = app.clone();
        let link = WsTransport::connect(ws_url, move |m| a.clone().on_message(m), move |s| b.on_link(s));
        *app.link.borrow_mut() = Some(link);
    }
    let a = app.clone();
    listen::<web_sys::Event>(&win, "resize", true, move |_| a.clone().schedule_resize());
    app.fit_canvas();
    let _ = app.keys.focus();
    Ok(())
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

    fn on_link(&self, s: LinkState) {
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
                let (width, height, scale) = self.view();
                // A fresh connection starts at a key picture.
                self.video.lost.set(true);
                self.video.asked.set(true);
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
                web_sys::console::warn_1(&message.into());
            }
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
            let init = EncodedVideoChunkInit::new(&js_sys::Uint8Array::from(data), ts, kind);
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
