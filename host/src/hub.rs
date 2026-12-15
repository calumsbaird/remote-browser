//! Several browsers at once: one for each profile that is open, each on a display of its own and
//! with a [`driver`] of its own, so tabs in different profiles (or different browsers) are drawn,
//! encoded and streamed at the same time.
//!
//! The hub stands where the driver used to: the transports hand it every viewer
//! ([`Cmd::Connect`], [`Cmd::Msg`], [`Cmd::Disconnect`]), and it hands each viewer on to the
//! driver of the profile its tab is in. A viewer names the profile with [`ToHost::Open`]; one that
//! names none ([`ToHost::Tab`], a client that predates profiles) goes to the profile that has its
//! tab, else the default one. A profile's browser starts the first time a tab is opened in it and
//! runs until it is quit ([`ToHost::Quit`]) or the host stops.
//!
//! What the hub keeps of each viewer (its view size, whether it is on screen, the mirror) is
//! replayed to a driver that meets it for the first time, so a native tab can move to another
//! profile, or wait for a browser to start, and arrive as if it had connected there.
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rb_proto::{Browsers, ToClient, ToHost};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::cdp::{Cdp, Event};
use crate::display::Mode;
use crate::driver::{self, ClientId, Cmd, Listing};
use crate::launch::{self, Running};
use crate::profiles::Profiles;

pub struct Config {
    pub profiles: Profiles,
    /// The browser for profiles that name none: `--browser`, else the first installed.
    pub browser: Option<PathBuf>,
    pub display: Mode,
    pub download: bool,
    /// The default profile is a browser that is already running (`--cdp`).
    pub cdp: Option<String>,
    pub quality: u8,
    pub video: bool,
    /// The size a browser's window starts at, before a viewer says its own.
    pub width: u32,
    pub height: u32,
}

/// A profile's browser, started: the browser and its display, and its DevTools connection.
type Launched = Result<(Option<Running>, Cdp, mpsc::UnboundedReceiver<Event>)>;
/// What became of a profile's browser starting.
type Started = (String, Launched);

enum Inst {
    Starting,
    Up {
        tx: mpsc::Sender<Cmd>,
        listing: Listing,
        /// Held so the browser and its display run; dropping it stops them.
        _running: Option<Running>,
        since: Instant,
        gen: u64,
    },
}

/// A viewer waiting for its profile's browser to start.
enum Pending {
    /// [`ToHost::Tab`] or [`ToHost::Open`].
    Tab { id: Option<String>, url: Option<String> },
    /// A client that knows nothing of tabs: its [`ToHost::Hello`] binds it.
    Plain,
}

struct Viewer {
    tx: mpsc::Sender<ToClient>,
    /// The profile its tab is in.
    profile: Option<String>,
    /// The profile's driver has met it ([`Cmd::Connect`]).
    connected: bool,
    pending: Option<Pending>,
    /// Its [`ToHost::Hello`], with the size of its last [`ToHost::Resize`].
    hello: Option<ToHost>,
    visible: bool,
    mirror: bool,
    /// It sent [`ToHost::Tab`] or [`ToHost::Open`].
    tabbed: bool,
    /// It knows profiles: it gets [`ToClient::Browsers`] whenever they change.
    aware: bool,
}

pub struct Hub {
    cfg: Config,
    insts: HashMap<String, Inst>,
    viewers: HashMap<ClientId, Viewer>,
    gen: u64,
    started_tx: mpsc::UnboundedSender<Started>,
    started_rx: mpsc::UnboundedReceiver<Started>,
    ended_tx: mpsc::UnboundedSender<(String, u64, Result<()>)>,
    ended_rx: mpsc::UnboundedReceiver<(String, u64, Result<()>)>,
}

/// A browser that stops this soon after it started is not started again by itself.
const QUICK_END: Duration = Duration::from_secs(10);

impl Hub {
    /// Start the default profile's browser, so a host that can't start one says so at once.
    pub async fn start(cfg: Config) -> Result<Hub> {
        let (started_tx, started_rx) = mpsc::unbounded_channel();
        let (ended_tx, ended_rx) = mpsc::unbounded_channel();
        let mut hub = Hub { cfg, insts: HashMap::new(), viewers: HashMap::new(), gen: 0, started_tx, started_rx, ended_tx, ended_rx };
        let name = hub.cfg.profiles.default().to_string();
        let (running, cdp, events) = hub.launcher(&name)?.await?;
        hub.up(&name, running, cdp, events);
        Ok(hub)
    }

    /// A hub with a browser already connected as its default profile (tests, and `--cdp`).
    pub fn with_browser(cfg: Config, cdp: Cdp, events: mpsc::UnboundedReceiver<Event>) -> Hub {
        let (started_tx, started_rx) = mpsc::unbounded_channel();
        let (ended_tx, ended_rx) = mpsc::unbounded_channel();
        let mut hub = Hub { cfg, insts: HashMap::new(), viewers: HashMap::new(), gen: 0, started_tx, started_rx, ended_tx, ended_rx };
        let name = hub.cfg.profiles.default().to_string();
        hub.up(&name, None, cdp, events);
        hub
    }

    /// Profiles whose browser runs now.
    pub fn running(&self) -> Vec<String> {
        self.insts.iter().filter(|(_, i)| matches!(i, Inst::Up { .. })).map(|(n, _)| n.clone()).collect()
    }

    pub async fn run(mut self, mut cmds: mpsc::Receiver<Cmd>) -> Result<()> {
        loop {
            tokio::select! {
                cmd = cmds.recv() => match cmd {
                    Some(c) => self.on_cmd(c).await,
                    None => return Ok(()),
                },
                Some((name, r)) = self.started_rx.recv() => self.on_started(name, r).await,
                Some((name, gen, r)) = self.ended_rx.recv() => self.on_ended(name, gen, r).await,
            }
        }
    }

    /// How a profile's browser starts. Its own folder, a display of its own.
    fn launcher(&self, name: &str) -> Result<impl std::future::Future<Output = Launched> + Send + 'static> {
        let entry = self.cfg.profiles.get(name).with_context(|| format!("no profile called {name}"))?.clone();
        let cdp = if name == self.cfg.profiles.default() { self.cfg.cdp.clone() } else { None };
        let browser = if entry.browser.is_empty() { self.cfg.browser.clone() } else { Some(crate::chrome::resolve(&entry.browser)?) };
        let l = launch::Launch {
            browser,
            profile: self.cfg.profiles.dir(name),
            display: self.cfg.display,
            download: self.cfg.download,
            width: self.cfg.width,
            height: self.cfg.height,
        };
        Ok(async move {
            match cdp {
                Some(url) => {
                    let (cdp, events) = Cdp::connect(&url).await?;
                    Ok((None, cdp, events))
                }
                None => {
                    let (r, cdp, events) = launch::launch(&l).await?;
                    Ok((Some(r), cdp, events))
                }
            }
        })
    }

    /// Start a profile's browser in the background; [`Hub::on_started`] hears how it went.
    fn launch(&mut self, name: &str) {
        info!(profile = name, "starting a browser for the profile");
        self.insts.insert(name.to_string(), Inst::Starting);
        let done = self.started_tx.clone();
        let name = name.to_string();
        match self.launcher(&name) {
            Ok(f) => {
                tokio::spawn(async move {
                    let r = f.await;
                    let _ = done.send((name, r));
                });
            }
            Err(e) => {
                let _ = done.send((name, Err(e)));
            }
        }
    }

    /// A profile's browser is running: give it a driver.
    fn up(&mut self, name: &str, running: Option<Running>, cdp: Cdp, events: mpsc::UnboundedReceiver<Event>) {
        let (tx, rx) = mpsc::channel(256);
        let listing = Listing::default();
        let output = running.as_ref().and_then(|r| r.compositor());
        let opts = driver::Options { jpeg_quality: self.cfg.quality, output, video: self.cfg.video, listing: Some(listing.clone()) };
        self.gen += 1;
        let gen = self.gen;
        let ended = self.ended_tx.clone();
        let n = name.to_string();
        tokio::spawn(async move {
            let r = driver::run(cdp, events, rx, opts).await;
            let _ = ended.send((n, gen, r));
        });
        info!(profile = name, "browser ready");
        self.insts.insert(name.to_string(), Inst::Up { tx, listing, _running: running, since: Instant::now(), gen });
        crate::state::update(|s| s.browsers = self.running());
    }

    async fn on_started(&mut self, name: String, r: Launched) {
        match r {
            Ok((running, cdp, events)) => {
                if !matches!(self.insts.get(&name), Some(Inst::Starting)) {
                    return; // quit while it started
                }
                self.up(&name, running, cdp, events);
                let waiting: Vec<ClientId> = self.viewers.iter().filter(|(_, v)| v.profile.as_deref() == Some(&name) && v.pending.is_some()).map(|(id, _)| *id).collect();
                for id in waiting {
                    let Some(p) = self.viewers.get_mut(&id).and_then(|v| v.pending.take()) else { continue };
                    match p {
                        Pending::Tab { id: tab, url } => self.attach(id, &name, Some((tab, url))).await,
                        Pending::Plain => self.attach(id, &name, None).await,
                    }
                }
            }
            Err(e) => {
                warn!(profile = %name, "the browser didn't start: {e:#}");
                self.insts.remove(&name);
                let message = format!("The browser for the profile {name} didn't start: {e:#}");
                let waiting: Vec<ClientId> = self.viewers.iter().filter(|(_, v)| v.profile.as_deref() == Some(&name)).map(|(id, _)| *id).collect();
                for id in waiting {
                    self.unbind(id, &message).await;
                }
            }
        }
        self.tell_all().await;
    }

    async fn on_ended(&mut self, name: String, gen: u64, r: Result<()>) {
        let since = match self.insts.get(&name) {
            Some(Inst::Up { gen: g, since, .. }) if *g == gen => *since,
            _ => return, // quit, or replaced already
        };
        self.insts.remove(&name);
        crate::state::update(|s| s.browsers = self.running());
        let why = match &r {
            Ok(()) => "it stopped".to_string(),
            Err(e) => format!("{e:#}"),
        };
        warn!(profile = %name, "the browser stopped: {why}");
        let viewers: Vec<ClientId> = self.viewers.iter().filter(|(_, v)| v.profile.as_deref() == Some(&name)).map(|(id, _)| *id).collect();
        let quick = since.elapsed() < QUICK_END;
        for id in viewers {
            if quick {
                self.unbind(id, &format!("The browser for the profile {name} stopped ({why})")).await;
            } else {
                // Start it again, and bring back the native tabs that showed it.
                if let Some(v) = self.viewers.get_mut(&id) {
                    v.connected = false;
                    v.pending = Some(if v.tabbed { Pending::Tab { id: None, url: None } } else { Pending::Plain });
                }
                self.send(id, ToClient::Status { message: format!("The browser for {name} stopped; starting it again…") }).await;
            }
        }
        if !quick && self.viewers.values().any(|v| v.profile.as_deref() == Some(&name)) {
            self.launch(&name);
        }
        self.tell_all().await;
    }

    async fn on_cmd(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Connect { id, tx } => {
                self.viewers.insert(id, Viewer { tx, profile: None, connected: false, pending: None, hello: None, visible: true, mirror: false, tabbed: false, aware: false });
                self.send(id, ToClient::Hello { version: rb_proto::VERSION }).await;
                // Also how the client learns that this host knows profiles. Older clients skip it.
                let b = self.browsers();
                self.send(id, ToClient::Browsers(b)).await;
            }
            Cmd::Disconnect { id } => {
                if let Some(v) = self.viewers.remove(&id) {
                    if v.connected {
                        self.to_driver(v.profile.as_deref(), Cmd::Disconnect { id }).await;
                    }
                }
            }
            Cmd::Msg { id, msg } => {
                if self.viewers.contains_key(&id) {
                    self.on_msg(id, msg).await;
                }
            }
        }
    }

    async fn on_msg(&mut self, id: ClientId, msg: ToHost) {
        let Some(v) = self.viewers.get_mut(&id) else { return };
        match msg {
            ToHost::Tab { id: tab, url, visible } => self.open(id, None, tab, url, visible).await,
            ToHost::Open { profile, id: tab, url, visible } => {
                v.aware = true;
                self.open(id, profile, tab, url, visible).await
            }
            ToHost::Browsers => {
                v.aware = true;
                let b = self.browsers();
                self.send(id, ToClient::Browsers(b)).await;
            }
            ToHost::NewProfile { name, browser } => {
                v.aware = true;
                match self.cfg.profiles.create(&name, &browser) {
                    Ok(name) => info!(profile = %name, browser = %browser, "new profile"),
                    Err(e) => self.send(id, ToClient::Error { message: format!("Can't make that profile: {e:#}") }).await,
                }
                self.tell_all().await;
            }
            ToHost::SetDefault { profile } => {
                v.aware = true;
                if let Err(e) = self.cfg.profiles.set_default(&profile) {
                    self.send(id, ToClient::Error { message: format!("{e:#}") }).await;
                }
                self.tell_all().await;
            }
            ToHost::Quit { profile } => {
                v.aware = true;
                self.quit(&profile).await;
            }
            ToHost::Hello { .. } => {
                v.hello = Some(msg.clone());
                if v.connected {
                    self.to_viewer_driver(id, msg).await;
                } else if !v.tabbed && v.profile.is_none() {
                    // A client that knows nothing of tabs: the default profile, as before profiles.
                    let name = self.cfg.profiles.default().to_string();
                    self.bind(id, &name, Pending::Plain).await;
                }
            }
            ToHost::Resize { width, height, scale } => {
                if let Some(ToHost::Hello { width: w, height: h, scale: s, .. }) = &mut v.hello {
                    (*w, *h, *s) = (width, height, scale);
                }
                if v.connected {
                    self.to_viewer_driver(id, msg).await;
                }
            }
            ToHost::Visible { on } => {
                v.visible = on;
                if v.connected {
                    self.to_viewer_driver(id, msg).await;
                }
            }
            ToHost::Mirror { on } => {
                v.mirror = on;
                if v.connected {
                    self.to_viewer_driver(id, msg).await;
                }
            }
            msg => {
                if v.connected {
                    self.to_viewer_driver(id, msg).await;
                }
            }
        }
    }

    /// Show a tab in a profile in this viewer.
    async fn open(&mut self, id: ClientId, profile: Option<String>, tab: Option<String>, url: Option<String>, visible: bool) {
        let name = match profile {
            Some(p) => match self.cfg.profiles.get(&p) {
                Some(e) => e.name.clone(),
                None => return self.unbind(id, &format!("There is no profile called {p} on this host")).await,
            },
            None => tab.as_deref().and_then(|t| self.profile_of_tab(t)).unwrap_or_else(|| self.cfg.profiles.default().to_string()),
        };
        if let Some(v) = self.viewers.get_mut(&id) {
            v.tabbed = true;
            v.visible = visible;
        }
        self.bind(id, &name, Pending::Tab { id: tab, url }).await;
    }

    /// Bind a viewer to a profile, starting its browser if it is not running.
    async fn bind(&mut self, id: ClientId, name: &str, how: Pending) {
        let Some(v) = self.viewers.get_mut(&id) else { return };
        let old = v.profile.replace(name.to_string());
        if v.connected && old.as_deref() != Some(name) {
            // It leaves another profile's browser: that one shows its next viewer.
            v.connected = false;
            self.to_driver(old.as_deref(), Cmd::Disconnect { id }).await;
        }
        self.cfg.profiles.touch(name);
        match self.insts.get(name) {
            Some(Inst::Up { .. }) => {
                if let Some(v) = self.viewers.get_mut(&id) {
                    v.pending = None;
                }
                match how {
                    Pending::Tab { id: tab, url } => self.attach(id, name, Some((tab, url))).await,
                    Pending::Plain => self.attach(id, name, None).await,
                }
            }
            starting => {
                let start = starting.is_none();
                if let Some(v) = self.viewers.get_mut(&id) {
                    v.pending = Some(how);
                }
                if start {
                    self.launch(name);
                }
                self.send(id, ToClient::Status { message: format!("Starting the browser for {name}…") }).await;
                self.tell_all().await;
            }
        }
    }

    /// Hand a viewer to its profile's running driver, replaying what that driver has not seen.
    async fn attach(&mut self, id: ClientId, name: &str, tab: Option<(Option<String>, Option<String>)>) {
        let Some(Inst::Up { tx, .. }) = self.insts.get(name) else { return };
        let tx = tx.clone();
        let Some(v) = self.viewers.get_mut(&id) else { return };
        let fresh = !v.connected;
        v.connected = true;
        let (vtx, hello, visible, mirror) = (v.tx.clone(), v.hello.clone(), v.visible, v.mirror);
        let mut msgs = vec![];
        if fresh {
            msgs.push(Cmd::Connect { id, tx: vtx });
        }
        if let Some((tab, url)) = tab {
            msgs.push(Cmd::Msg { id, msg: ToHost::Tab { id: tab, url, visible } });
        }
        if fresh {
            if let Some(h) = hello {
                msgs.push(Cmd::Msg { id, msg: h });
            }
            if mirror {
                msgs.push(Cmd::Msg { id, msg: ToHost::Mirror { on: true } });
            }
        }
        for m in msgs {
            let _ = tx.send(m).await;
        }
        let default = self.cfg.profiles.default().to_string();
        self.send(id, ToClient::Bound { profile: Some(name.to_string()), default }).await;
    }

    /// The viewer's tab is in no profile now: the client shows its start page, with `why`.
    async fn unbind(&mut self, id: ClientId, why: &str) {
        let Some(v) = self.viewers.get_mut(&id) else { return };
        let old = v.profile.take();
        v.pending = None;
        if std::mem::take(&mut v.connected) {
            self.to_driver(old.as_deref(), Cmd::Disconnect { id }).await;
        }
        self.send(id, ToClient::Error { message: why.to_string() }).await;
        let default = self.cfg.profiles.default().to_string();
        self.send(id, ToClient::Bound { profile: None, default }).await;
    }

    async fn quit(&mut self, name: &str) {
        let Some(e) = self.cfg.profiles.get(name) else { return };
        let name = e.name.clone();
        if self.insts.remove(&name).is_none() {
            return;
        }
        info!(profile = %name, "quitting the profile's browser");
        crate::state::update(|s| s.browsers = self.running());
        let viewers: Vec<ClientId> = self.viewers.iter().filter(|(_, v)| v.profile.as_deref() == Some(&name)).map(|(id, _)| *id).collect();
        for id in viewers {
            if let Some(v) = self.viewers.get_mut(&id) {
                // Its driver went with the browser.
                v.connected = false;
            }
            self.unbind(id, &format!("You quit the browser for {name}")).await;
        }
        self.tell_all().await;
    }

    /// The profile that has this tab open.
    fn profile_of_tab(&self, tab: &str) -> Option<String> {
        self.insts.iter().find_map(|(n, i)| match i {
            Inst::Up { listing, .. } if listing.lock().unwrap().iter().any(|t| t.id == tab) => Some(n.clone()),
            _ => None,
        })
    }

    pub fn browsers(&self) -> Browsers {
        let host_browser = self
            .cfg
            .browser
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .or_else(|| crate::chrome::installed().map(|p| p.to_string_lossy().into_owned()))
            .map(|b| crate::chrome::label(&b))
            .unwrap_or_else(|| "Chrome for Testing".into());
        let profiles = self
            .cfg
            .profiles
            .list()
            .iter()
            .map(|e| {
                let state = self.insts.get(&e.name);
                rb_proto::Profile {
                    name: e.name.clone(),
                    browser: e.browser.clone(),
                    label: if e.browser.is_empty() { host_browser.clone() } else { crate::chrome::label(&e.browser) },
                    running: matches!(state, Some(Inst::Up { .. })),
                    starting: matches!(state, Some(Inst::Starting)),
                    used: e.used,
                }
            })
            .collect();
        let mut tabs = vec![];
        for e in self.cfg.profiles.list() {
            if let Some(Inst::Up { listing, .. }) = self.insts.get(&e.name) {
                tabs.extend(listing.lock().unwrap().iter().cloned().map(|mut t| {
                    t.profile = e.name.clone();
                    t
                }));
            }
        }
        let installed = crate::chrome::all_installed().into_iter().map(|(id, label, _)| rb_proto::BrowserKind { id: id.into(), label: label.into() }).collect();
        Browsers { profiles, default: self.cfg.profiles.default().to_string(), installed, tabs }
    }

    /// Tell every client that knows profiles what they are now.
    async fn tell_all(&mut self) {
        let b = self.browsers();
        let ids: Vec<ClientId> = self.viewers.iter().filter(|(_, v)| v.aware).map(|(id, _)| *id).collect();
        for id in ids {
            self.send(id, ToClient::Browsers(b.clone())).await;
        }
    }

    async fn send(&mut self, id: ClientId, m: ToClient) {
        if let Some(v) = self.viewers.get(&id) {
            // A viewer that is gone is told by its transport's Disconnect.
            let _ = v.tx.send(m).await;
        }
    }

    async fn to_driver(&self, profile: Option<&str>, cmd: Cmd) {
        if let Some(Inst::Up { tx, .. }) = profile.and_then(|p| self.insts.get(p)) {
            let _ = tx.send(cmd).await;
        }
    }

    async fn to_viewer_driver(&self, id: ClientId, msg: ToHost) {
        let profile = self.viewers.get(&id).and_then(|v| v.profile.clone());
        self.to_driver(profile.as_deref(), Cmd::Msg { id, msg }).await;
    }
}
