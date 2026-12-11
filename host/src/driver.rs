//! Drives one browser over CDP for one viewer at a time: streams the active tab (as H.264
//! video of its private display where it has one and the viewer can decode it, otherwise as
//! JPEG frames), applies input, and follows new tabs.
//!
//! The driver knows nothing about the network. A transport (the local WebSocket
//! server today, HP2P later) hands it a [`Cmd::Connect`] with a channel for
//! [`ToClient`] messages and forwards each [`ToHost`] message as [`Cmd::Msg`].
use anyhow::{Context, Result};
use base64::Engine;
use rb_proto::{Button, Key, Mouse, MouseKind, NavAction, ToClient, ToHost};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::cdp::{Cdp, Event};
use crate::video::{self, Codec, Encoder, Out};

pub type ClientId = u64;

pub enum Cmd {
    Connect { id: ClientId, tx: mpsc::Sender<ToClient> },
    Msg { id: ClientId, msg: ToHost },
    Disconnect { id: ClientId },
}

#[derive(Clone, Copy, Debug)]
struct View {
    width: u32,
    height: u32,
    scale: f32,
}

pub struct Options {
    pub jpeg_quality: u8,
    /// When the browser has a private Wayland display, the viewer's size is set on that display's
    /// output, so the window really is that size. Otherwise the page's size is emulated.
    pub output: Option<std::sync::Arc<crate::display::Compositor>>,
    /// Stream that display as video when the viewer can decode it.
    pub video: bool,
}

struct Driver {
    cdp: Cdp,
    opts: Options,
    /// Page targets, oldest first. The last one is the active tab.
    tabs: Vec<String>,
    active: Option<(String, String)>, // (target id, session id)
    client: Option<(ClientId, mpsc::Sender<ToClient>)>,
    view: View,
    seq: u32,
    /// A frame the client has not acked yet: (our seq, CDP screencast session id).
    unacked: Option<(u32, i64)>,
    url: String,
    title: String,
    mirror: crate::mirror::Mirror,
    /// Whether the current viewer gets video rather than JPEG frames.
    video_on: bool,
    encoder: Option<Encoder>,
    /// Counts encoders, so output from a replaced one is dropped.
    gen: u64,
    /// Codecs still worth trying, best first. One that fails to start is dropped.
    codecs: Vec<Codec>,
    video_tx: mpsc::Sender<Out>,
}

pub async fn run(cdp: Cdp, mut events: mpsc::UnboundedReceiver<Event>, mut cmds: mpsc::Receiver<Cmd>, opts: Options) -> Result<()> {
    let (video_tx, mut video_rx) = mpsc::channel(64);
    let codecs = match &opts.output {
        Some(c) if opts.video && video::available() => video::codecs(c),
        _ => vec![],
    };
    let mut d = Driver {
        cdp,
        opts,
        tabs: vec![],
        active: None,
        client: None,
        view: View { width: 1280, height: 800, scale: 1.0 },
        seq: 0,
        unacked: None,
        url: String::new(),
        title: String::new(),
        mirror: Default::default(),
        video_on: false,
        encoder: None,
        gen: 0,
        codecs,
        video_tx,
    };
    d.start().await?;
    loop {
        tokio::select! {
            ev = events.recv() => match ev {
                Some(ev) => if let Err(e) = d.on_event(ev).await { warn!("{e:#}") },
                None => anyhow::bail!("the browser closed its DevTools connection"),
            },
            Some(out) = video_rx.recv() => d.on_video(out).await,
            cmd = cmds.recv() => match cmd {
                Some(cmd) => if let Err(e) = d.on_cmd(cmd).await { warn!("{e:#}") },
                None => return Ok(()),
            },
        }
    }
}

impl Driver {
    async fn start(&mut self) -> Result<()> {
        self.cdp.call("Target.setDiscoverTargets", json!({ "discover": true }), None).await?;
        let targets = self.cdp.call("Target.getTargets", json!({}), None).await?;
        for t in targets["targetInfos"].as_array().into_iter().flatten() {
            if t["type"] == "page" {
                if let Some(id) = t["targetId"].as_str() {
                    self.tabs.push(id.to_string());
                }
            }
        }
        if self.tabs.is_empty() {
            let r = self.cdp.call("Target.createTarget", json!({ "url": "about:blank" }), None).await?;
            self.tabs.push(r["targetId"].as_str().context("createTarget gave no id")?.to_string());
        }
        let last = self.tabs.last().unwrap().clone();
        self.activate(&last).await
    }

    fn session(&self) -> Option<&str> {
        self.active.as_ref().map(|(_, s)| s.as_str())
    }

    /// Make a tab the one being streamed.
    async fn activate(&mut self, target: &str) -> Result<()> {
        if let Some((_, s)) = self.active.take() {
            self.cdp.fire("Page.stopScreencast", json!({}), Some(&s));
            self.mirror.stop(&self.cdp, &s);
        }
        self.unacked = None;
        let r = self.cdp.call("Target.attachToTarget", json!({ "targetId": target, "flatten": true }), None).await?;
        let session = r["sessionId"].as_str().context("attachToTarget gave no session")?.to_string();
        let _ = self.cdp.call("Target.activateTarget", json!({ "targetId": target }), None).await;
        self.cdp.call("Page.enable", json!({}), Some(&session)).await?;
        self.active = Some((target.to_string(), session));
        if let Ok(info) = self.cdp.call("Target.getTargetInfo", json!({ "targetId": target }), None).await {
            self.url = info["targetInfo"]["url"].as_str().unwrap_or_default().to_string();
            self.title = info["targetInfo"]["title"].as_str().unwrap_or_default().to_string();
        }
        info!(tab = target, url = %self.url, "streaming tab");
        self.apply_view().await?;
        self.restart_screencast().await?;
        self.send_page().await;
        self.restart_mirror();
        Ok(())
    }

    /// Start page mirroring afresh (a new tab, document or viewer), if the viewer wants it.
    fn restart_mirror(&mut self) {
        let (Some(s), Some((_, tx))) = (self.session().map(str::to_string), self.client.as_ref()) else { return };
        if self.mirror.on {
            self.mirror.start(&self.cdp, &s, tx.clone());
        } else {
            self.mirror.stop(&self.cdp, &s);
        }
    }

    async fn apply_view(&mut self) -> Result<()> {
        let v = self.view;
        if let Some(out) = &self.opts.output {
            return out.set_size(v.width, v.height, v.scale).await;
        }
        let Some(s) = self.session().map(str::to_string) else { return Ok(()) };
        self.cdp
            .call(
                "Emulation.setDeviceMetricsOverride",
                json!({ "width": v.width, "height": v.height, "deviceScaleFactor": v.scale, "mobile": false }),
                Some(&s),
            )
            .await?;
        Ok(())
    }

    /// (Re)start the screencast, which also makes the browser send a fresh frame.
    /// With video on, the display is streamed instead and the screencast stays off.
    async fn restart_screencast(&mut self) -> Result<()> {
        let Some(s) = self.session().map(str::to_string) else { return Ok(()) };
        let v = self.view;
        self.ack_pending();
        let _ = self.cdp.call("Page.stopScreencast", json!({}), Some(&s)).await;
        if self.video_on {
            return Ok(());
        }
        self.cdp
            .call(
                "Page.startScreencast",
                json!({
                    "format": "jpeg",
                    "quality": self.opts.jpeg_quality,
                    "maxWidth": (v.width as f32 * v.scale).round() as u32,
                    "maxHeight": (v.height as f32 * v.scale).round() as u32,
                    "everyNthFrame": 1,
                }),
                Some(&s),
            )
            .await?;
        Ok(())
    }

    async fn send(&mut self, m: ToClient) {
        if let Some((_, tx)) = &self.client {
            if tx.send(m).await.is_err() {
                self.client = None;
            }
        }
    }

    async fn send_page(&mut self) {
        let m = ToClient::Page { url: self.url.clone(), title: self.title.clone(), tabs: self.tabs.len() as u32 };
        self.send(m).await;
    }

    async fn on_event(&mut self, ev: Event) -> Result<()> {
        match ev.method.as_str() {
            "Page.screencastFrame" => {
                let cast_id = ev.params["sessionId"].as_i64().unwrap_or_default();
                if ev.session.as_deref() != self.session() {
                    // A frame from a tab we have left: ack it so it does not stall, and drop it.
                    self.cdp.fire("Page.screencastFrameAck", json!({ "sessionId": cast_id }), ev.session.as_deref());
                    return Ok(());
                }
                if self.client.is_none() || self.video_on {
                    self.cdp.fire("Page.screencastFrameAck", json!({ "sessionId": cast_id }), ev.session.as_deref());
                    return Ok(());
                }
                let jpeg = base64::engine::general_purpose::STANDARD
                    .decode(ev.params["data"].as_str().unwrap_or_default())
                    .context("frame was not base64")?;
                let meta = &ev.params["metadata"];
                let width = meta["deviceWidth"].as_f64().unwrap_or(self.view.width as f64).round() as u32;
                let height = meta["deviceHeight"].as_f64().unwrap_or(self.view.height as f64).round() as u32;
                self.seq = self.seq.wrapping_add(1);
                self.unacked = Some((self.seq, cast_id));
                let seq = self.seq;
                self.send(ToClient::Frame { seq, width, height, jpeg }).await;
            }
            "Target.targetCreated" => {
                let t = &ev.params["targetInfo"];
                if t["type"] == "page" {
                    let id = t["targetId"].as_str().unwrap_or_default().to_string();
                    if !self.tabs.contains(&id) {
                        // A new tab (a link opened in a new tab, window.open): follow it, as a browser would.
                        self.tabs.push(id.clone());
                        self.activate(&id).await?;
                    }
                }
            }
            "Target.targetDestroyed" => {
                let id = ev.params["targetId"].as_str().unwrap_or_default().to_string();
                self.tabs.retain(|t| *t != id);
                if self.active.as_ref().map(|(t, _)| t == &id).unwrap_or(false) {
                    self.active = None;
                    match self.tabs.last().cloned() {
                        Some(t) => self.activate(&t).await?,
                        None => self.start().await?,
                    }
                } else {
                    self.send_page().await;
                }
            }
            "Target.targetInfoChanged" => {
                let t = &ev.params["targetInfo"];
                if self.active.as_ref().map(|(id, _)| t["targetId"] == id.as_str()).unwrap_or(false) {
                    self.url = t["url"].as_str().unwrap_or_default().to_string();
                    self.title = t["title"].as_str().unwrap_or_default().to_string();
                    self.send_page().await;
                }
            }
            "Page.frameNavigated" => {
                // A new document in the main frame: the capture script went with the old one.
                if ev.session.as_deref() == self.session() && ev.params["frame"]["parentId"].is_null() {
                    self.restart_mirror();
                }
            }
            "Page.javascriptDialogOpening" => {
                // Dialogs do not come across yet. Dismiss them so the page does not hang.
                let msg = ev.params["message"].as_str().unwrap_or_default().to_string();
                self.cdp.fire("Page.handleJavaScriptDialog", json!({ "accept": false }), ev.session.as_deref());
                self.send(ToClient::Error { message: format!("The page opened a dialog, which was dismissed: {msg}") }).await;
            }
            _ => {}
        }
        Ok(())
    }

    async fn on_cmd(&mut self, cmd: Cmd) -> Result<()> {
        match cmd {
            Cmd::Connect { id, tx } => {
                info!(client = id, "viewer connected");
                // One viewer at a time: a new one takes over.
                if let Some((old, otx)) = self.client.replace((id, tx)) {
                    let _ = otx.send(ToClient::Error { message: "Another device took over this session.".into() }).await;
                    info!(client = old, "viewer replaced");
                }
                self.send(ToClient::Hello { version: rb_proto::VERSION }).await;
                self.send_page().await;
                // A new viewer asks for mirroring itself.
                self.mirror.on = false;
                self.restart_mirror();
            }
            Cmd::Disconnect { id } => {
                if self.client.as_ref().map(|(c, _)| *c == id).unwrap_or(false) {
                    info!(client = id, "viewer left");
                    self.client = None;
                    self.ack_pending();
                    if let Some(s) = self.session().map(str::to_string) {
                        self.mirror.stop(&self.cdp, &s);
                    }
                    self.encoder = None;
                    self.video_on = false;
                }
            }
            Cmd::Msg { id, msg } => {
                if self.client.as_ref().map(|(c, _)| *c != id).unwrap_or(true) {
                    return Ok(());
                }
                self.on_msg(msg).await?;
            }
        }
        Ok(())
    }

    fn ack_pending(&mut self) {
        if let (Some((_, cast)), Some(s)) = (self.unacked.take(), self.session()) {
            self.cdp.fire("Page.screencastFrameAck", json!({ "sessionId": cast }), Some(s));
        }
    }

    async fn on_msg(&mut self, msg: ToHost) -> Result<()> {
        debug!(?msg, "from viewer");
        let s = self.session().map(str::to_string);
        let s = s.as_deref();
        match msg {
            ToHost::Hello { version, width, height, scale, video } => {
                if version != rb_proto::VERSION {
                    self.send(ToClient::Error { message: format!("Client version {version} does not match host version {}", rb_proto::VERSION) }).await;
                }
                self.view = clamp_view(width, height, scale);
                self.video_on = video && !self.codecs.is_empty();
                self.apply_view().await?;
                self.restart_stream().await?;
            }
            ToHost::Resize { width, height, scale } => {
                self.view = clamp_view(width, height, scale);
                self.apply_view().await?;
                self.restart_stream().await?;
            }
            ToHost::NeedKeyframe => {
                if self.video_on {
                    self.start_encoder();
                }
            }
            ToHost::FrameAck { seq } => {
                if self.unacked.map(|(s, _)| s == seq).unwrap_or(false) {
                    self.ack_pending();
                }
            }
            ToHost::Mouse(m) => self.cdp.fire("Input.dispatchMouseEvent", mouse_params(&m), s),
            ToHost::Key(k) => self.cdp.fire("Input.dispatchKeyEvent", key_params(&k), s),
            ToHost::Text { text } => self.cdp.fire("Input.insertText", json!({ "text": text }), s),
            ToHost::Navigate { url } => {
                let url = rb_proto::fixup_url(&url);
                self.cdp.call("Page.navigate", json!({ "url": url }), s).await?;
            }
            ToHost::Go(NavAction::Reload) => self.cdp.fire("Page.reload", json!({}), s),
            ToHost::Go(NavAction::Stop) => self.cdp.fire("Page.stopLoading", json!({}), s),
            ToHost::Refresh => self.restart_screencast().await?,
            ToHost::Mirror { on } => {
                self.mirror.on = on;
                self.restart_mirror();
            }
            ToHost::MirrorMouse { node, ox, oy, mut mouse } => {
                let Some(s) = s else { return Ok(()) };
                // Where that node is on the real page now; the same offset into it, kept inside it.
                if let Some(r) = self.mirror.rect(&self.cdp, s, node).await? {
                    mouse.x = (r.x + (ox as f64).clamp(0.0, (r.w - 1.0).max(0.0))) as f32;
                    mouse.y = (r.y + (oy as f64).clamp(0.0, (r.h - 1.0).max(0.0))) as f32;
                    self.cdp.fire("Input.dispatchMouseEvent", mouse_params(&mouse), Some(s));
                }
            }
            ToHost::MirrorScroll { node, x, y } => {
                if let Some(s) = s {
                    self.mirror.scroll(&self.cdp, s, node, x, y);
                }
            }
            ToHost::MirrorFetch { url } => {
                if let (Some(s), Some((_, tx))) = (s, &self.client) {
                    self.mirror.fetch(&self.cdp, s, url, tx.clone());
                }
            }
            ToHost::Go(dir) => {
                let h = self.cdp.call("Page.getNavigationHistory", json!({}), s).await?;
                let i = h["currentIndex"].as_i64().unwrap_or(0) + if dir == NavAction::Back { -1 } else { 1 };
                if let Some(e) = h["entries"].as_array().and_then(|es| es.get(usize::try_from(i).ok()?)) {
                    self.cdp.fire("Page.navigateToHistoryEntry", json!({ "entryId": e["id"] }), s);
                }
            }
        }
        Ok(())
    }
}

impl Driver {
    /// Start sending the viewer a fresh picture: a new encoder for video, or a new screencast.
    async fn restart_stream(&mut self) -> Result<()> {
        self.restart_screencast().await?;
        if self.video_on {
            self.start_encoder();
        } else {
            self.encoder = None;
        }
        Ok(())
    }

    /// (Re)start the encoder. A new one begins with a key picture at the output's current size.
    fn start_encoder(&mut self) {
        self.encoder = None;
        self.gen += 1;
        let Some(out) = self.opts.output.clone() else { return };
        while let Some(codec) = self.codecs.first().cloned() {
            match Encoder::start(&out, &codec, self.gen, self.video_tx.clone()) {
                Ok(e) => {
                    self.encoder = Some(e);
                    return;
                }
                Err(e) => {
                    warn!("{e:#}");
                    self.codecs.remove(0);
                }
            }
        }
    }

    async fn on_video(&mut self, out: Out) {
        match out {
            Out::Picture { gen, au } if gen == self.gen && self.video_on => {
                let Some((_, tx)) = &self.client else { return };
                let (width, height) = (self.view.width, self.view.height);
                let m = ToClient::Video { key: au.key, codec: au.codec, width, height, data: au.data };
                match tx.try_send(m) {
                    Ok(()) => {}
                    // The link is behind. Pictures after a dropped one would not decode, so start
                    // again from a key picture; restarting also paces this to the link.
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        debug!("viewer is behind; restarting video from a key picture");
                        self.start_encoder();
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => self.client = None,
                }
            }
            Out::Ended { gen, pictures } if gen == self.gen && self.video_on => {
                if pictures == 0 && !self.codecs.is_empty() {
                    // It never produced a picture: that codec does not work here.
                    let failed = self.codecs.remove(0);
                    warn!(?failed, "video encoder failed to start");
                }
                if self.codecs.is_empty() {
                    warn!("no working video encoder; sending JPEG frames instead");
                    self.video_on = false;
                    self.encoder = None;
                    if let Err(e) = self.restart_screencast().await {
                        warn!("{e:#}");
                    }
                } else {
                    self.start_encoder();
                }
            }
            _ => {}
        }
    }
}

fn clamp_view(width: u32, height: u32, scale: f32) -> View {
    View {
        width: width.clamp(200, 4096),
        height: height.clamp(200, 4096),
        // Above 2x the frames get large for little gain in sharpness.
        scale: if scale.is_finite() { scale.clamp(1.0, 2.0) } else { 1.0 },
    }
}

pub fn mouse_params(m: &Mouse) -> Value {
    let kind = match m.kind {
        MouseKind::Move => "mouseMoved",
        MouseKind::Down => "mousePressed",
        MouseKind::Up => "mouseReleased",
        MouseKind::Wheel => "mouseWheel",
    };
    let button = match m.button {
        Button::None => "none",
        Button::Left => "left",
        Button::Middle => "middle",
        Button::Right => "right",
        Button::Back => "back",
        Button::Forward => "forward",
    };
    let mut p = json!({
        "type": kind, "x": m.x, "y": m.y, "button": button, "buttons": m.buttons,
        "clickCount": m.clicks, "modifiers": m.mods,
    });
    if m.kind == MouseKind::Wheel {
        p["deltaX"] = json!(m.dx);
        p["deltaY"] = json!(m.dy);
    }
    p
}

pub fn key_params(k: &Key) -> Value {
    let kind = match (k.down, &k.text) {
        (false, _) => "keyUp",
        (true, Some(_)) => "keyDown",
        (true, None) => "rawKeyDown",
    };
    let mut p = json!({
        "type": kind, "key": k.key, "code": k.code, "modifiers": k.mods,
        "windowsVirtualKeyCode": k.key_code, "nativeVirtualKeyCode": k.key_code, "autoRepeat": k.repeat,
    });
    if let (true, Some(t)) = (k.down, &k.text) {
        p["text"] = json!(t);
        p["unmodifiedText"] = json!(t);
    }
    p
}
