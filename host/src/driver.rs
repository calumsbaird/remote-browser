//! Drives one browser over CDP. Each viewer (a native tab of a client, or an older client that
//! knows nothing of tabs) is bound to one remote tab; the viewer that is on screen gets the
//! pictures of its tab (as H.264 video of the private display where there is one and the
//! viewer can decode it, otherwise as JPEG frames) and its input applies. Showing another
//! native tab switches the remote window to that tab.
//!
//! The driver knows nothing about the network. A transport (the local WebSocket
//! server, or HP2P) hands it a [`Cmd::Connect`] with a channel for
//! [`ToClient`] messages and forwards each [`ToHost`] message as [`Cmd::Msg`].
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use base64::Engine;
use rb_proto::{Button, Key, Mouse, MouseKind, NavAction, ToClient, ToHost};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::cdp::{Cdp, Event};
use crate::video::{self, Codec, Encoder, Out};

pub type ClientId = u64;

/// A tab no viewer has shown for this long is closed, unless it is the last one. Long, because
/// a phone drops the connection of a tab it puts away, and the native tab still expects it.
const ORPHAN_TTL: Duration = Duration::from_secs(30 * 60);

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
    /// Where to keep the list of this browser's tabs, for the client's start page.
    pub listing: Option<Listing>,
}

/// This browser's tabs as the driver last saw them (`profile` left empty).
pub type Listing = std::sync::Arc<std::sync::Mutex<Vec<rb_proto::TabSummary>>>;

struct Viewer {
    tx: mpsc::Sender<ToClient>,
    /// The remote tab (target id) it shows.
    tab: Option<String>,
    /// It sent [`ToHost::Tab`]: a client that knows about native tabs. Others follow new tabs
    /// as before.
    tabbed: bool,
    /// Its [`ToHost::Hello`] came: `view` and `video` are known.
    hello: bool,
    view: View,
    video: bool,
    mirror: bool,
    /// When it was last shown or used (a counter), while it is on screen.
    shown: Option<u64>,
}

#[derive(Clone, Default)]
struct TabInfo {
    url: String,
    title: String,
    index: u32,
}

struct Driver {
    cdp: Cdp,
    opts: Options,
    /// Page targets, oldest first.
    tabs: Vec<String>,
    /// What each tab shows.
    info: HashMap<String, TabInfo>,
    /// The CDP session attached to each tab.
    sessions: HashMap<String, String>,
    /// Tabs the host opened itself, which no page asked to open.
    ours: HashSet<String>,
    /// Since when no viewer has shown a tab.
    orphan: HashMap<String, Instant>,
    /// The tab in the window, being streamed: (target id, session id).
    active: Option<(String, String)>,
    viewers: HashMap<ClientId, Viewer>,
    /// The viewer that gets the pictures.
    streamer: Option<ClientId>,
    clock: u64,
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
        info: HashMap::new(),
        sessions: HashMap::new(),
        ours: HashSet::new(),
        orphan: HashMap::new(),
        active: None,
        viewers: HashMap::new(),
        streamer: None,
        clock: 0,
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
    d.publish();
    let mut sweep = tokio::time::interval(Duration::from_secs(60));
    loop {
        tokio::select! {
            ev = events.recv() => match ev {
                Some(ev) => {
                    let list = ev.method.starts_with("Target.") || ev.method == "Page.frameNavigated";
                    if let Err(e) = d.on_event(ev).await { warn!("{e:#}") }
                    if list { d.publish() }
                }
                None => anyhow::bail!("the browser closed its DevTools connection"),
            },
            Some(out) = video_rx.recv() => d.on_video(out).await,
            cmd = cmds.recv() => match cmd {
                Some(cmd) => {
                    let list = !matches!(&cmd, Cmd::Msg { msg: ToHost::Mouse(_) | ToHost::Key(_) | ToHost::FrameAck { .. }, .. });
                    if let Err(e) = d.on_cmd(cmd).await { warn!("{e:#}") }
                    if list { d.publish() }
                }
                None => return Ok(()),
            },
            _ = sweep.tick() => d.close_orphans(),
        }
    }
}

impl Driver {
    /// Write the tabs down for the client's start page.
    fn publish(&self) {
        let Some(l) = &self.opts.listing else { return };
        let tabs = self
            .tabs
            .iter()
            .map(|t| {
                let i = self.info.get(t).cloned().unwrap_or_default();
                rb_proto::TabSummary { profile: String::new(), id: t.clone(), url: i.url, title: i.title, shown: self.bound(t) }
            })
            .collect();
        *l.lock().unwrap() = tabs;
    }

    async fn start(&mut self) -> Result<()> {
        self.cdp.call("Target.setDiscoverTargets", json!({ "discover": true }), None).await?;
        let targets = self.cdp.call("Target.getTargets", json!({}), None).await?;
        for t in targets["targetInfos"].as_array().into_iter().flatten() {
            if t["type"] == "page" {
                if let Some(id) = t["targetId"].as_str() {
                    if !self.tabs.iter().any(|x| x == id) {
                        self.tabs.push(id.to_string());
                        self.orphan.insert(id.to_string(), Instant::now());
                    }
                    self.info.entry(id.to_string()).or_insert_with(|| TabInfo {
                        url: t["url"].as_str().unwrap_or_default().into(),
                        title: t["title"].as_str().unwrap_or_default().into(),
                        index: 0,
                    });
                }
            }
        }
        if self.tabs.is_empty() {
            self.new_tab("about:blank").await?;
        }
        let last = self.tabs.last().unwrap().clone();
        self.activate(&last).await
    }

    /// Open a tab of our own.
    async fn new_tab(&mut self, url: &str) -> Result<String> {
        let url = if url == "about:blank" { url.to_string() } else { rb_proto::fixup_url(url) };
        let r = self.cdp.call("Target.createTarget", json!({ "url": url }), None).await?;
        let id = r["targetId"].as_str().context("createTarget gave no id")?.to_string();
        self.ours.insert(id.clone());
        if !self.tabs.contains(&id) {
            self.tabs.push(id.clone());
        }
        self.info.insert(id.clone(), TabInfo { url, ..Default::default() });
        self.orphan.insert(id.clone(), Instant::now());
        Ok(id)
    }

    fn session(&self) -> Option<&str> {
        self.active.as_ref().map(|(_, s)| s.as_str())
    }

    /// The session attached to a tab, attaching once.
    async fn session_of(&mut self, target: &str) -> Result<String> {
        if let Some(s) = self.sessions.get(target) {
            return Ok(s.clone());
        }
        let r = self.cdp.call("Target.attachToTarget", json!({ "targetId": target, "flatten": true }), None).await?;
        let session = r["sessionId"].as_str().context("attachToTarget gave no session")?.to_string();
        self.cdp.call("Page.enable", json!({}), Some(&session)).await?;
        self.sessions.insert(target.to_string(), session.clone());
        Ok(session)
    }

    fn target_of(&self, session: &str) -> Option<String> {
        self.sessions.iter().find(|(_, s)| *s == session).map(|(t, _)| t.clone())
    }

    /// Make a tab the one in the window and being streamed.
    async fn activate(&mut self, target: &str) -> Result<()> {
        if let Some((_, s)) = self.active.take() {
            self.cdp.fire("Page.stopScreencast", json!({}), Some(&s));
            self.mirror.stop(&self.cdp, &s);
        }
        self.unacked = None;
        let session = self.session_of(target).await?;
        let _ = self.cdp.call("Target.activateTarget", json!({ "targetId": target }), None).await;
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
        let (Some(s), Some(tx)) = (self.session().map(str::to_string), self.streamer_tx()) else { return };
        if self.mirror.on {
            self.mirror.start(&self.cdp, &s, tx);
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
        if self.video_on || self.streamer.is_none() {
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

    fn streamer_tx(&self) -> Option<mpsc::Sender<ToClient>> {
        self.streamer.and_then(|id| self.viewers.get(&id)).map(|v| v.tx.clone())
    }

    /// Send to the viewer being shown.
    async fn send(&mut self, m: ToClient) {
        if let Some(id) = self.streamer {
            self.send_to(id, m).await;
        }
    }

    async fn send_to(&mut self, id: ClientId, m: ToClient) {
        let Some(v) = self.viewers.get(&id) else { return };
        if v.tx.send(m).await.is_err() {
            self.drop_viewer(id).await;
        }
    }

    /// For clients that know nothing of tabs: the page in the window.
    async fn send_page(&mut self) {
        let m = ToClient::Page { url: self.url.clone(), title: self.title.clone(), tabs: self.tabs.len() as u32 };
        self.send(m).await;
    }

    /// Tell every viewer of a tab what it shows now.
    async fn send_tab(&mut self, target: &str) {
        let info = self.info.get(target).cloned().unwrap_or_default();
        let ids: Vec<ClientId> = self.viewers.iter().filter(|(_, v)| v.tabbed && v.tab.as_deref() == Some(target)).map(|(id, _)| *id).collect();
        for id in ids {
            let m = ToClient::Tab { id: target.to_string(), url: info.url.clone(), title: info.title.clone(), index: info.index };
            self.send_to(id, m).await;
        }
    }

    /// Read a tab's place in its history again, after it navigated.
    async fn refresh_index(&mut self, target: &str) {
        let Some(s) = self.sessions.get(target).cloned() else { return };
        if let Ok(h) = self.cdp.call("Page.getNavigationHistory", json!({}), Some(&s)).await {
            let i = h["currentIndex"].as_u64().unwrap_or(0) as u32;
            let url = h["entries"][i as usize]["url"].as_str().map(str::to_string);
            let e = self.info.entry(target.to_string()).or_default();
            e.index = i;
            if let Some(u) = url {
                e.url = u;
            }
        }
    }

    fn bound(&self, target: &str) -> bool {
        self.viewers.values().any(|v| v.tab.as_deref() == Some(target))
    }

    /// The tab a viewer asked for ([`ToHost::Tab`]).
    async fn bind(&mut self, id: ClientId, want: Option<String>, url: Option<String>) -> Result<()> {
        let others_have = |d: &Self, t: &str| d.viewers.iter().any(|(o, v)| *o != id && v.tab.as_deref() == Some(t));
        let url = url.filter(|u| !u.trim().is_empty());
        let target = match want.filter(|t| self.tabs.contains(t)) {
            // Its own tab, after a reload or a dropped connection.
            Some(t) if !others_have(self, &t) => t,
            // A native tab that was duplicated: duplicate the remote one too.
            Some(t) => {
                let u = url.clone().unwrap_or_else(|| self.info.get(&t).map(|i| i.url.clone()).unwrap_or_default());
                self.new_tab(if u.is_empty() { "about:blank" } else { &u }).await?
            }
            None => {
                // The newest tab nobody shows: the session you left, or a tab a page opened.
                let free = self.tabs.iter().rev().find(|t| !others_have(self, t)).cloned();
                match (url, free) {
                    (Some(u), Some(t)) if self.info.get(&t).map(|i| i.url == "about:blank" || i.url.is_empty()).unwrap_or(false) => {
                        let s = self.session_of(&t).await?;
                        self.cdp.call("Page.navigate", json!({ "url": rb_proto::fixup_url(&u) }), Some(&s)).await?;
                        t
                    }
                    (Some(u), _) => self.new_tab(&u).await?,
                    (None, Some(t)) => t,
                    (None, None) => self.new_tab("about:blank").await?,
                }
            }
        };
        self.session_of(&target).await?;
        self.refresh_index(&target).await;
        self.orphan.remove(&target);
        let old = self.viewers.get_mut(&id).and_then(|v| {
            v.tabbed = true;
            v.tab.replace(target.clone())
        });
        if let Some(old) = old.filter(|o| *o != target && !self.bound(o)) {
            self.orphan.insert(old, Instant::now());
        }
        info!(viewer = id, tab = %target, "viewer shows tab");
        self.send_tab(&target).await;
        Ok(())
    }

    /// Give the pictures to a viewer, and its tab the window.
    async fn show(&mut self, id: ClientId) -> Result<()> {
        self.clock += 1;
        let clock = self.clock;
        let Some(v) = self.viewers.get_mut(&id) else { return Ok(()) };
        v.shown = Some(clock);
        if !v.hello {
            return Ok(());
        }
        let Some(tab) = v.tab.clone() else { return Ok(()) };
        let (view, video, mirror) = (v.view, v.video, v.mirror);
        let switch = self.streamer != Some(id);
        if switch {
            self.ack_pending();
            if let Some(old) = self.streamer.replace(id) {
                match self.viewers.get(&old).map(|v| v.tabbed) {
                    Some(true) => self.send_to(old, ToClient::Idle).await,
                    // A client that knows nothing of tabs hears it as before.
                    Some(false) => self.send_to(old, ToClient::Error { message: "Another device took over this session.".into() }).await,
                    None => {}
                }
            }
        }
        self.view = view;
        self.video_on = video && !self.codecs.is_empty();
        self.mirror.on = mirror;
        if self.active.as_ref().map(|(t, _)| t != &tab).unwrap_or(true) {
            self.activate(&tab).await?;
        } else if switch {
            self.apply_view().await?;
            self.send_page().await;
            self.restart_mirror();
        }
        self.restart_stream().await
    }

    /// The shown viewer went away or was hidden: show the next one on screen, if any.
    async fn show_next(&mut self) -> Result<()> {
        let next = self.viewers.iter().filter(|(_, v)| v.hello && v.tab.is_some() && v.shown.is_some()).max_by_key(|(_, v)| v.shown).map(|(id, _)| *id);
        match next {
            Some(n) => self.show(n).await,
            None => {
                self.streamer = None;
                self.ack_pending();
                self.encoder = None;
                if let Some(s) = self.session().map(str::to_string) {
                    self.mirror.stop(&self.cdp, &s);
                    self.cdp.fire("Page.stopScreencast", json!({}), Some(&s));
                }
                Ok(())
            }
        }
    }

    async fn drop_viewer(&mut self, id: ClientId) {
        let Some(v) = self.viewers.remove(&id) else { return };
        if let Some(t) = v.tab.filter(|t| !self.bound(t)) {
            self.orphan.insert(t, Instant::now());
        }
        if self.streamer == Some(id) {
            self.streamer = None;
            if let Err(e) = Box::pin(self.show_next()).await {
                warn!("{e:#}");
            }
        }
    }

    /// Close tabs nobody has shown for a long time, keeping at least one.
    fn close_orphans(&mut self) {
        let old: Vec<String> = self.orphan.iter().filter(|(t, since)| since.elapsed() > ORPHAN_TTL && !self.bound(t)).map(|(t, _)| t.clone()).collect();
        for t in old {
            if self.tabs.len() <= 1 || self.active.as_ref().map(|(a, _)| a == &t).unwrap_or(false) {
                continue;
            }
            info!(tab = %t, "closing a tab no viewer has shown for {} minutes", ORPHAN_TTL.as_secs() / 60);
            self.orphan.remove(&t);
            self.cdp.fire("Target.closeTarget", json!({ "targetId": t }), None);
        }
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
                if self.streamer.is_none() || self.video_on {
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
                    let url = t["url"].as_str().unwrap_or_default().to_string();
                    if !self.tabs.contains(&id) {
                        self.tabs.push(id.clone());
                        self.info.insert(id.clone(), TabInfo { url: url.clone(), ..Default::default() });
                        self.orphan.insert(id.clone(), Instant::now());
                    }
                    if !self.ours.contains(&id) && !self.bound(&id) {
                        self.opened(id, url).await?;
                    }
                }
            }
            "Target.targetDestroyed" => {
                let id = ev.params["targetId"].as_str().unwrap_or_default().to_string();
                self.closed(&id).await?;
            }
            "Target.targetInfoChanged" => {
                let t = &ev.params["targetInfo"];
                let Some(id) = t["targetId"].as_str().map(str::to_string) else { return Ok(()) };
                if t["type"] != "page" {
                    return Ok(());
                }
                let (url, title) = (t["url"].as_str().unwrap_or_default().to_string(), t["title"].as_str().unwrap_or_default().to_string());
                let e = self.info.entry(id.clone()).or_default();
                let changed = e.url != url || e.title != title;
                e.url = url.clone();
                e.title = title.clone();
                if self.active.as_ref().map(|(a, _)| *a == id).unwrap_or(false) {
                    self.url = url;
                    self.title = title;
                    self.send_page().await;
                }
                if changed {
                    self.send_tab(&id).await;
                }
            }
            "Page.frameNavigated" | "Page.navigatedWithinDocument" => {
                let main = ev.method == "Page.navigatedWithinDocument" || ev.params["frame"]["parentId"].is_null();
                if !main {
                    return Ok(());
                }
                // A new document in the main frame: the capture script went with the old one.
                if ev.method == "Page.frameNavigated" && ev.session.as_deref() == self.session() {
                    self.restart_mirror();
                }
                if let Some(t) = ev.session.as_deref().and_then(|s| self.target_of(s)) {
                    self.refresh_index(&t).await;
                    self.send_tab(&t).await;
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

    /// A page opened a tab.
    async fn opened(&mut self, id: String, url: String) -> Result<()> {
        let Some(sid) = self.streamer else {
            return Ok(());
        };
        let tabbed = self.viewers.get(&sid).map(|v| v.tabbed).unwrap_or(false);
        if !tabbed {
            // A client that knows nothing of tabs follows it, as a browser would.
            if let Some(v) = self.viewers.get_mut(&sid) {
                v.tab = Some(id.clone());
            }
            self.orphan.remove(&id);
            return self.activate(&id).await;
        }
        // The native tab that shows it opens a native tab for it, which binds to it. Chrome
        // brought the new tab to the front: put back the one being shown until then.
        self.send_to(sid, ToClient::Opened { id, url }).await;
        if let Some((t, _)) = self.active.clone() {
            let _ = self.cdp.call("Target.activateTarget", json!({ "targetId": t }), None).await;
        }
        Ok(())
    }

    /// A tab was closed (by its page, or by us).
    async fn closed(&mut self, id: &str) -> Result<()> {
        if !self.tabs.iter().any(|t| t == id) {
            return Ok(());
        }
        self.tabs.retain(|t| t != id);
        self.info.remove(id);
        self.sessions.remove(id);
        self.orphan.remove(id);
        self.ours.remove(id);
        let was_active = self.active.as_ref().map(|(t, _)| t == id).unwrap_or(false);
        if was_active {
            self.active = None;
        }
        if self.tabs.is_empty() {
            self.start().await?;
        }
        let viewers: Vec<(ClientId, bool)> = self.viewers.iter().filter(|(_, v)| v.tab.as_deref() == Some(id)).map(|(i, v)| (*i, v.tabbed)).collect();
        for (vid, tabbed) in viewers {
            if let Some(v) = self.viewers.get_mut(&vid) {
                v.tab = None;
            }
            if tabbed {
                // It binds again ([`ToHost::Tab`]) once it knows, or closes its native tab.
                self.send_to(vid, ToClient::Closed).await;
            } else if let Some(t) = self.tabs.last().cloned() {
                if let Some(v) = self.viewers.get_mut(&vid) {
                    v.tab = Some(t.clone());
                }
                self.orphan.remove(&t);
            }
        }
        if was_active {
            match self.streamer.and_then(|s| self.viewers.get(&s)).and_then(|v| v.tab.clone()) {
                Some(t) => self.activate(&t).await?,
                None => {
                    if let Some(t) = self.tabs.last().cloned() {
                        self.activate(&t).await?;
                    }
                }
            }
        } else {
            self.send_page().await;
        }
        Ok(())
    }

    async fn on_cmd(&mut self, cmd: Cmd) -> Result<()> {
        match cmd {
            Cmd::Connect { id, tx } => {
                info!(client = id, "viewer connected");
                let view = self.view;
                self.viewers.insert(id, Viewer { tx, tab: None, tabbed: false, hello: false, view, video: false, mirror: false, shown: None });
                self.send_to(id, ToClient::Hello { version: rb_proto::VERSION }).await;
            }
            Cmd::Disconnect { id } => {
                if self.viewers.contains_key(&id) {
                    info!(client = id, "viewer left");
                    if self.streamer == Some(id) {
                        self.ack_pending();
                    }
                    self.drop_viewer(id).await;
                }
            }
            Cmd::Msg { id, msg } => {
                if !self.viewers.contains_key(&id) {
                    return Ok(());
                }
                // The hub ([`crate::hub`]) picks the profile; here it is a tab like any other.
                let msg = match msg {
                    ToHost::Open { id, url, visible, .. } => ToHost::Tab { id, url, visible },
                    m => m,
                };
                self.on_msg(id, msg).await?;
            }
        }
        Ok(())
    }

    fn ack_pending(&mut self) {
        if let (Some((_, cast)), Some(s)) = (self.unacked.take(), self.session()) {
            self.cdp.fire("Page.screencastFrameAck", json!({ "sessionId": cast }), Some(s));
        }
    }

    async fn on_msg(&mut self, id: ClientId, msg: ToHost) -> Result<()> {
        debug!(?msg, "from viewer");
        let shown = self.streamer == Some(id);
        // Using a native tab that is on screen but not shown (two windows side by side, or two
        // devices) shows it.
        let takes_over = matches!(&msg, ToHost::Mouse(m) if m.kind != MouseKind::Move) || matches!(&msg, ToHost::Key(k) if k.down) || matches!(msg, ToHost::Text { .. });
        if !shown && takes_over {
            if let Some(v) = self.viewers.get_mut(&id) {
                v.shown.get_or_insert(0);
            }
            self.show(id).await?;
        }
        let shown = self.streamer == Some(id);
        // Its own tab's session: navigation works on a tab in the background too.
        let tab = self.viewers.get(&id).and_then(|v| v.tab.clone());
        let own = match &tab {
            Some(t) => Some(self.session_of(t).await?),
            None => None,
        };
        let s = if shown { self.session().map(str::to_string) } else { None };
        let s = s.as_deref();
        match msg {
            ToHost::Hello { version, width, height, scale, video } => {
                if version != rb_proto::VERSION {
                    self.send_to(id, ToClient::Error { message: format!("Client version {version} does not match host version {}", rb_proto::VERSION) }).await;
                }
                let Some(v) = self.viewers.get_mut(&id) else { return Ok(()) };
                v.view = clamp_view(width, height, scale);
                v.video = video;
                v.hello = true;
                // The mirror is asked for again by each viewer.
                v.mirror = false;
                if !v.tabbed {
                    // A client that knows nothing of tabs: the newest tab, and it takes over.
                    v.tab = self.active.as_ref().map(|(t, _)| t.clone()).or_else(|| self.tabs.last().cloned());
                    v.shown = Some(0);
                    if let Some(t) = v.tab.clone() {
                        self.orphan.remove(&t);
                    }
                }
                let on_screen = self.viewers.get(&id).map(|v| v.shown.is_some()).unwrap_or(false);
                if on_screen {
                    self.show(id).await?;
                }
            }
            ToHost::Tab { id: want, url, visible } => {
                self.bind(id, want, url).await?;
                if let Some(v) = self.viewers.get_mut(&id) {
                    v.shown = if visible { v.shown.or(Some(0)) } else { None };
                }
                if visible {
                    self.show(id).await?;
                } else if shown {
                    self.show_next().await?;
                }
            }
            ToHost::Visible { on } => {
                if on {
                    self.show(id).await?;
                } else {
                    if let Some(v) = self.viewers.get_mut(&id) {
                        v.shown = None;
                    }
                    if shown {
                        self.show_next().await?;
                    }
                }
            }
            ToHost::Resize { width, height, scale } => {
                let view = clamp_view(width, height, scale);
                if let Some(v) = self.viewers.get_mut(&id) {
                    v.view = view;
                }
                if shown {
                    self.view = view;
                    self.apply_view().await?;
                    self.restart_stream().await?;
                }
            }
            ToHost::NeedKeyframe => {
                if shown && self.video_on {
                    self.start_encoder();
                }
            }
            ToHost::FrameAck { seq } => {
                if shown && self.unacked.map(|(s, _)| s == seq).unwrap_or(false) {
                    self.ack_pending();
                }
            }
            ToHost::Mouse(m) => self.cdp.fire("Input.dispatchMouseEvent", mouse_params(&m), s),
            ToHost::Key(k) => self.cdp.fire("Input.dispatchKeyEvent", key_params(&k), s),
            ToHost::Text { text } => self.cdp.fire("Input.insertText", json!({ "text": text }), s),
            ToHost::Navigate { url } => {
                let url = rb_proto::fixup_url(&url);
                self.cdp.call("Page.navigate", json!({ "url": url }), own.as_deref()).await?;
            }
            ToHost::Go(NavAction::Reload) => self.cdp.fire("Page.reload", json!({}), own.as_deref()),
            ToHost::Go(NavAction::Stop) => self.cdp.fire("Page.stopLoading", json!({}), own.as_deref()),
            ToHost::Refresh => {
                if shown {
                    self.restart_screencast().await?
                }
            }
            ToHost::Mirror { on } => {
                if let Some(v) = self.viewers.get_mut(&id) {
                    v.mirror = on;
                }
                if shown {
                    self.mirror.on = on;
                    self.restart_mirror();
                }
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
                if let (Some(s), Some(tx)) = (s, self.streamer_tx()) {
                    self.mirror.fetch(&self.cdp, s, url, tx);
                }
            }
            ToHost::Go(dir) => {
                let h = self.cdp.call("Page.getNavigationHistory", json!({}), own.as_deref()).await?;
                let i = h["currentIndex"].as_i64().unwrap_or(0) + if dir == NavAction::Back { -1 } else { 1 };
                if let Some(e) = h["entries"].as_array().and_then(|es| es.get(usize::try_from(i).ok()?)) {
                    self.cdp.fire("Page.navigateToHistoryEntry", json!({ "entryId": e["id"] }), own.as_deref());
                }
            }
            // The hub answers these.
            ToHost::Open { .. } | ToHost::Browsers | ToHost::NewProfile { .. } | ToHost::SetDefault { .. } | ToHost::Quit { .. } => {}
            ToHost::History { index } => {
                let h = self.cdp.call("Page.getNavigationHistory", json!({}), own.as_deref()).await?;
                if h["currentIndex"].as_u64() != Some(index as u64) {
                    if let Some(e) = h["entries"].as_array().and_then(|es| es.get(index as usize)) {
                        self.cdp.fire("Page.navigateToHistoryEntry", json!({ "entryId": e["id"] }), own.as_deref());
                    }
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
                let Some(tx) = self.streamer_tx() else { return };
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
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        if let Some(id) = self.streamer {
                            self.drop_viewer(id).await;
                        }
                    }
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
