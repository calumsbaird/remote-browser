//! The HP2P transport: devices pair once with a short code, then reach the host from
//! anywhere over a peer to peer session (github.com/calumsbaird/hp2p).
//!
//! Every session starts on the connection manager's relay over HTTPS and then moves to a
//! direct path (a WebRTC data channel with a browser) without a pause. Each end pins the
//! other's key at pairing, so later sessions need no code. The viewer opens one stream and
//! sends [`rb_proto::frame`]d messages; the host answers on the same stream. It feeds the
//! same [`Cmd`] channel as the local WebSocket.
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use hp2p::{KeyIdentity, Options, PairRecord, Session};
use iroh::endpoint::{RecvStream, SendStream};
use rb_proto::{ToClient, ToHost};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::driver::Cmd;
use crate::state;

/// Default connection manager: the project's public HP2P Worker.
pub const DEFAULT_WORKER: &str = "https://hp2p.csbaird.com";
/// Default web client for invite links.
pub const DEFAULT_SITE: &str = "https://browser.csbaird.com";
/// Saved pairings kept; the oldest go first.
const MAX_PAIRS: usize = 16;
/// A code lives 10 minutes on the Worker; take a new one a little before that.
const CODE_LIFETIME: Duration = Duration::from_secs(9 * 60 + 30);

pub struct Config {
    /// Connection manager (HP2P Worker) base URL.
    pub worker: String,
    /// Web client that invite links open.
    pub site: String,
    /// Where pairings are kept (they hold this host's private key for each pair).
    pub dir: PathBuf,
    /// Keep a pairing code available for new devices.
    pub pair: bool,
}

/// Viewer ids for HP2P sessions, kept apart from the local server's.
static NEXT_ID: AtomicU64 = AtomicU64::new(1 << 32);

/// Serve paired devices, and pair new ones while `cfg.pair` is on. Runs until the host stops.
pub async fn run(cfg: Config, cmds: mpsc::Sender<Cmd>) -> Result<()> {
    make_private_dir(&cfg.dir)?;
    let cfg = Arc::new(cfg);
    let saved = load(&cfg.dir);
    if !saved.is_empty() {
        info!("{} paired device(s) can reconnect (pairings in {})", saved.len(), cfg.dir.display());
    }
    for (path, rec) in saved {
        tokio::spawn(peer_loop(cfg.clone(), path, rec, None, cmds.clone()));
    }
    // Enrolled with a security key (`rb-host key enroll`): answer the key's holders.
    tokio::spawn(key_watch(cfg.clone(), cmds.clone()));
    // In a device group (or joining one at the next pairing): its lobby and its news.
    if let Err(e) = crate::group::start(cfg.clone(), cmds.clone()) {
        warn!("device groups: {e:#}");
    }
    if !cfg.pair {
        state::update(|s| s.pairing_off = true);
        std::future::pending::<()>().await;
    }
    let mut backoff = Duration::from_secs(2);
    loop {
        let hosting = match hp2p::host(options(&cfg.worker)).await {
            Ok(h) => h,
            Err(e) => {
                warn!("couldn't get a pairing code from {}: {e:#}", cfg.worker);
                report("pair.host", "pairing", &cfg.worker, &e);
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(60));
                continue;
            }
        };
        backoff = Duration::from_secs(2);
        let code = hosting.code.to_string();
        show_code(&cfg.site, &code, CODE_LIFETIME);
        match tokio::time::timeout(CODE_LIFETIME, hosting.wait()).await {
            Err(_) => debug!("pairing code {code} expired; taking a new one"),
            Ok(Err(e)) => {
                warn!("pairing with code {code} failed: {e:#}");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            Ok(Ok(session)) => {
                let rec = session.pair_record();
                let path = cfg.dir.join(format!("{}.json", &rec.peer[..16.min(rec.peer.len())]));
                match save(&path, &rec) {
                    Ok(()) => info!("paired with a new device; it reconnects with no code from now on"),
                    Err(e) => warn!("paired, but couldn't save the pairing: {e:#}"),
                }
                prune(&cfg.dir);
                state::update(|s| s.pairing = None);
                tokio::spawn(peer_loop(cfg.clone(), path, rec, Some(session), cmds.clone()));
            }
        }
    }
}

// ---------- security keys ----------

/// What this host says it is in a key's group, so other hp2p apps leave it alone and the
/// remote browser client finds it.
pub const KEY_APP: &str = "remote-browser";
/// A visit (a browser that touched the key without keeping the pairing) is forgotten this
/// long after it ends.
const VISIT_GONE: Duration = Duration::from_secs(600);

/// Where the key enrollment is kept: beside the pairings folder.
pub fn key_path(pairs: &Path) -> PathBuf {
    pairs.parent().unwrap_or(pairs).join("key.json")
}

pub fn load_key(pairs: &Path) -> Option<KeyIdentity> {
    std::fs::read(key_path(pairs)).ok().and_then(|b| serde_json::from_slice(&b).ok())
}

pub fn save_key(pairs: &Path, id: &KeyIdentity) -> Result<()> {
    make_private_dir(pairs.parent().unwrap_or(pairs))?;
    let path = key_path(pairs);
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    f.write_all(&serde_json::to_vec_pretty(id)?)?;
    f.sync_all()?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// Keep the key's lobby open while this host is enrolled, picking up `rb-host key enroll`
/// and `rb-host key leave` while it runs.
async fn key_watch(cfg: Arc<Config>, cmds: mpsc::Sender<Cmd>) {
    let mut current: Option<(String, tokio::task::JoinHandle<()>)> = None;
    loop {
        let id = load_key(&cfg.dir);
        let want = id.as_ref().and_then(|i| Some(format!("{}/{}", i.group(), i.device.clone()?)));
        if want.as_deref() != current.as_ref().map(|c| c.0.as_str()) {
            if let Some((_, h)) = current.take() {
                h.abort();
                info!("left the security key's group");
            }
            if let (Some(w), Some(id)) = (want, id) {
                info!("enrolled with a security key as \"{}\": any device you touch it on can connect", id.name.clone().unwrap_or_default());
                current = Some((w, tokio::spawn(key_lobby(cfg.clone(), id, cmds.clone()))));
            }
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

async fn key_lobby(cfg: Arc<Config>, mut id: KeyIdentity, cmds: mpsc::Sender<Cmd>) {
    // The Worker this host runs with, whichever it enrolled on.
    id.worker = cfg.worker.clone();
    let opts = options(&cfg.worker);
    let mut lobby = match hp2p::key::lobby(&opts, &id) {
        Ok(l) => l,
        Err(e) => return warn!("security key: {e:#}"),
    };
    loop {
        let knock = match lobby.next().await {
            Ok(k) => k,
            Err(e) => return warn!("security key lobby closed: {e:#}"),
        };
        let (cfg, id, opts, cmds) = (cfg.clone(), id.clone(), opts.clone(), cmds.clone());
        tokio::spawn(async move {
            let s = match Box::pin(hp2p::key::answer(&opts, &id, &knock)).await {
                Ok(s) => s,
                Err(e) => {
                    warn!("a security key pairing failed: {e:#}");
                    report("key.answer", "pairing", &cfg.worker, &e);
                    return;
                }
            };
            let rec = s.pair_record();
            if knock.temp {
                info!("a device connected with the security key, for this visit");
                visit_loop(cfg, rec, s, cmds, None).await;
            } else {
                let path = cfg.dir.join(format!("{}.json", &rec.peer[..16.min(rec.peer.len())]));
                match save(&path, &rec) {
                    Ok(()) => info!("paired with a device through the security key; it reconnects with no key from now on"),
                    Err(e) => warn!("paired, but couldn't save the pairing: {e:#}"),
                }
                prune(&cfg.dir);
                peer_loop(cfg, path, rec, Some(s), cmds).await;
            }
        });
    }
}

/// A device that came through the device group: served as a visit, ended if the group
/// revokes `member` (its group key).
pub async fn group_visit(cfg: Arc<Config>, s: Session, member: String, cmds: mpsc::Sender<Cmd>) {
    let rec = s.pair_record();
    visit_loop(cfg, rec, s, cmds, Some(member)).await;
}

/// Serve a visit like a pairing, kept in a file only while it lasts (so `rb-host unpair`
/// can end it), and dropped once the device has been gone [`VISIT_GONE`]. `member`: it
/// came through the device group with this group key.
async fn visit_loop(cfg: Arc<Config>, rec: PairRecord, first: Session, cmds: mpsc::Sender<Cmd>, member: Option<String>) {
    let dir = cfg.dir.join("visits");
    let _ = make_private_dir(&dir);
    let path = dir.join(format!("{}.json", &rec.peer[..16.min(rec.peer.len())]));
    if let Err(e) = save(&path, &rec) {
        warn!("couldn't note the visit: {e:#}");
    }
    if let Some(m) = &member {
        crate::group::pin(&path, m);
    }
    let short = short_id(&rec.peer);
    let mut next = Some(first);
    let mut deadline = tokio::time::Instant::now() + VISIT_GONE;
    while path.exists() {
        let s = match next.take() {
            Some(s) => s,
            None => {
                if tokio::time::Instant::now() >= deadline {
                    break;
                }
                match tokio::time::timeout_at(deadline, hp2p::reconnect(options(""), &rec)).await {
                    Ok(Ok(s)) => s,
                    Ok(Err(_)) => {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                    Err(_) => break,
                }
            }
        };
        next = serve(s, &short, &path, &cmds, member.is_some()).await;
        deadline = tokio::time::Instant::now() + VISIT_GONE;
    }
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("member"));
    state::update(|s| {
        s.devices.remove(&short);
    });
    info!(device = %short, "visit over");
}

fn options(worker: &str) -> Options {
    Options::new(worker.to_string())
}

fn report(code: &str, stage: &'static str, worker: &str, e: &anyhow::Error) {
    hp2p::errors::spawn_report(worker, hp2p::errors::ErrorReport::new(code, "rb-host", stage, e));
}

/// The invite link a code makes.
pub fn invite_link(site: &str, code: &str) -> String {
    format!("{}/#pair={code}", site.trim_end_matches('/'))
}

/// A QR code of `text`, drawn with block characters for a terminal.
pub fn qr_text(text: &str) -> String {
    qrcode::QrCode::new(text.as_bytes())
        .map(|q| q.render::<qrcode::render::unicode::Dense1x2>().quiet_zone(true).build())
        .unwrap_or_default()
}

/// Every way to pair a device with this code, for a terminal.
pub fn pairing_text(site: &str, code: &str, minutes: u64) -> String {
    let link = invite_link(site, code);
    format!(
        "{qr}\nTo use this browser from another device, pair it once:\n  \
         - Phone or tablet: scan the QR code above with the camera.\n  \
         - Any device: open {link}\n  \
         - Or open {site} and enter the code {code}\n\n\
         The code works for {minutes} minutes; `rb-host pair` shows the current one any time.\n",
        qr = qr_text(&link),
    )
}

/// Print the code and share it with `rb-host pair`.
fn show_code(site: &str, code: &str, lifetime: Duration) {
    let link = invite_link(site, code);
    state::update(|s| {
        s.pairing = Some(state::Pairing { code: code.into(), link: link.clone(), site: site.into(), expires: state::now() + lifetime.as_secs() })
    });
    // A code lasts about ten minutes and pairs one device, so a QR code left on screen goes
    // stale and its link stops working. In a terminal, print the new one each time, saying so;
    // in the service's log only the first, so it isn't filled with QR codes.
    static SHOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let again = SHOWN.swap(true, Ordering::Relaxed);
    if !again {
        println!("{}", pairing_text(site, code, lifetime.as_secs() / 60));
    } else if std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        println!("\nThe code above has expired or was used. A new one:\n{}", pairing_text(site, code, lifetime.as_secs() / 60));
    }
    info!("pairing code {code} ({link})");
}

/// Short id of a paired device: the start of its key, as `rb-host devices` shows it.
pub fn short_id(peer: &str) -> String {
    peer.chars().take(8).collect()
}

/// Resolves once the pairing file is gone (`rb-host unpair` removed it).
async fn removed(path: &Path) {
    while path.exists() {
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// Keep one paired device served: wait for it, serve it, wait again.
async fn peer_loop(cfg: Arc<Config>, path: PathBuf, rec: PairRecord, mut first: Option<Session>, cmds: mpsc::Sender<Cmd>) {
    let short = short_id(&rec.peer);
    state::update(|s| {
        s.devices.entry(short.clone()).or_default();
    });
    let mut backoff = Duration::from_secs(1);
    let mut failures = 0u32;
    loop {
        if !path.exists() {
            break;
        }
        let s = match first.take() {
            Some(s) => Ok(s),
            // An empty Worker means the one the pair was made on.
            None => tokio::select! {
                s = hp2p::reconnect(options(""), &rec) => s,
                _ = removed(&path) => break,
            },
        };
        match s {
            Ok(s) => {
                backoff = Duration::from_secs(1);
                failures = 0;
                first = serve(s, &short, &path, &cmds, false).await;
            }
            Err(e) => {
                failures += 1;
                if failures == 3 {
                    report("session.reconnect", "relay", &cfg.worker, &e);
                }
                debug!(device = %short, "waiting for the device failed: {e:#}");
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    _ = removed(&path) => break,
                }
                backoff = (backoff * 2).min(Duration::from_secs(30));
            }
        }
    }
    info!(device = %short, "pairing removed; no longer waiting for this device");
    state::update(|s| {
        s.devices.remove(&short);
    });
}

fn show_route(s: &Session, device: &str) {
    let (route, rtt) = s.current_route();
    state::update(|st| {
        let d = st.devices.entry(device.to_string()).or_default();
        d.route = Some(route);
        d.rtt_ms = rtt.map(|d| d.as_millis() as u64);
        d.last_seen = Some(state::now());
    });
}

/// Serve one session until it ends. A new connection from the same device (a page reload,
/// a network change) replaces it straight away rather than waiting for the old one to time out.
async fn serve(s: Session, device: &str, path: &Path, cmds: &mpsc::Sender<Cmd>, group_peer: bool) -> Option<Session> {
    let s = Arc::new(s);
    // Device groups: the device says hello about its group on this session's own streams.
    let hellos = tokio::spawn(crate::group::hellos(s.clone(), path.to_path_buf(), group_peer));
    let ev = s.clone();
    let dev = device.to_string();
    let events = tokio::spawn(async move {
        while let Some(e) = ev.next_event().await {
            info!(device = %dev, "{e}");
            show_route(&ev, &dev);
        }
    });
    // Each native tab of the device's browser opens a stream of its own on the one session, so
    // several can be served at once. A stream that is not a viewer's (an hp2p app in the device
    // group saying hello) ends without one, and the session stays.
    let viewers: std::sync::Mutex<Vec<(u64, tokio::task::JoinHandle<()>)>> = Default::default();
    let viewer = async {
        loop {
            let Some((send, recv)) = s.accept().await else {
                debug!(device = %device, "the session stopped taking streams");
                return std::future::pending::<()>().await;
            };
            let vid = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = mpsc::channel::<ToClient>(16);
            if cmds.send(Cmd::Connect { id: vid, tx }).await.is_err() {
                return;
            }
            let cmds = cmds.clone();
            let task = tokio::spawn(async move {
                let viewed = std::sync::atomic::AtomicBool::new(false);
                tokio::select! {
                    r = write_loop(send, rx) => if let Err(e) = r { debug!("viewer stream: {e:#}") },
                    r = read_loop(recv, vid, &cmds, &viewed) => if let Err(e) = r { debug!("viewer stream: {e:#}") },
                }
                let _ = cmds.send(Cmd::Disconnect { id: vid }).await;
            });
            let mut v = viewers.lock().unwrap();
            v.retain(|(_, t)| !t.is_finished());
            v.push((vid, task));
        }
    };
    let (route, rtt) = s.current_route();
    info!(device = %device, route = %route, rtt_ms = rtt.map(|d| d.as_millis() as u64).unwrap_or(0), "device connected");
    state::update(|st| {
        let d = st.devices.entry(device.to_string()).or_default();
        *d = state::Device { connected: true, route: Some(route), rtt_ms: rtt.map(|d| d.as_millis() as u64), since: Some(state::now()), last_seen: Some(state::now()) };
    });
    tokio::select! {
        _ = viewer => {}
        e = s.conn.closed() => debug!(device = %device, "session closed: {e}"),
        _ = removed(path) => info!(device = %device, "pairing removed; disconnecting the device"),
    }
    debug!(device = %device, reason = ?s.conn.close_reason(), "session ending");
    let ended: Vec<_> = viewers.lock().unwrap().drain(..).collect();
    for (vid, task) in ended {
        task.abort();
        let _ = cmds.send(Cmd::Disconnect { id: vid }).await;
    }
    events.abort();
    hellos.abort();
    // HP2P keeps listening while a session runs: the same device connecting again (a page
    // reload, a network change) ends this session and hands over the new connection.
    if path.exists() {
        if let Some(newer) = s.take_newer() {
            info!(device = %device, "device reconnected; serving its new connection");
            return Some(newer);
        }
    }
    s.conn.close(0u32.into(), b"bye");
    s.endpoint.close().await;
    state::update(|st| {
        if let Some(d) = st.devices.get_mut(device) {
            d.connected = false;
            d.route = None;
            d.rtt_ms = None;
            d.last_seen = Some(state::now());
        }
    });
    info!(device = %device, "device disconnected");
    None
}

async fn write_loop(mut send: SendStream, mut rx: mpsc::Receiver<ToClient>) -> Result<()> {
    while let Some(m) = rx.recv().await {
        send.write_all(&rb_proto::frame(&m)).await?;
    }
    Ok(())
}

async fn read_loop(mut recv: RecvStream, id: u64, cmds: &mpsc::Sender<Cmd>, viewed: &std::sync::atomic::AtomicBool) -> Result<()> {
    let mut len = [0u8; 4];
    loop {
        recv.read_exact(&mut len).await?;
        let n = u32::from_le_bytes(len) as usize;
        anyhow::ensure!(n <= rb_proto::MAX_FRAME, "message of {n} bytes is too big");
        let mut buf = vec![0u8; n];
        recv.read_exact(&mut buf).await?;
        match rb_proto::decode::<ToHost>(&buf) {
            Ok(msg) => {
                viewed.store(true, Ordering::Relaxed);
                cmds.send(Cmd::Msg { id, msg }).await.context("driver stopped")?
            }
            Err(e) => warn!("bad message from viewer: {e}"),
        }
    }
}

/// The pairings saved in `dir` (this host's side of each).
pub fn load(dir: &Path) -> Vec<(PathBuf, PairRecord)> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else { return out };
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) != Some("json") {
            continue;
        }
        match std::fs::read(&p).map_err(anyhow::Error::from).and_then(|b| Ok(serde_json::from_slice::<PairRecord>(&b)?)) {
            Ok(r) if r.role == "host" => out.push((p, r)),
            Ok(_) => {}
            Err(e) => warn!("skipping {}: {e:#}", p.display()),
        }
    }
    out
}

/// Keep the newest [`MAX_PAIRS`] pairings. Each one keeps a connection to the Worker open
/// while it waits, so old pairings from cleared browsers shouldn't pile up.
fn prune(dir: &Path) {
    let mut all = load(dir);
    if all.len() <= MAX_PAIRS {
        return;
    }
    all.sort_by_key(|(_, r)| std::cmp::Reverse(r.paired_at));
    for (p, _) in all.into_iter().skip(MAX_PAIRS) {
        info!("forgetting the oldest pairing {}", p.display());
        let _ = std::fs::remove_file(p);
    }
}

/// Forget every paired device.
pub fn forget_all(dir: &Path) -> Result<usize> {
    forget(dir, |_| true)
}

/// Forget the paired devices `which` picks; a running host drops them within seconds.
pub fn forget(dir: &Path, which: impl Fn(&PairRecord) -> bool) -> Result<usize> {
    let mut n = 0;
    for (p, r) in load(dir) {
        if which(&r) {
            std::fs::remove_file(&p).with_context(|| format!("removing {}", p.display()))?;
            n += 1;
        }
    }
    Ok(n)
}

fn save(path: &Path, rec: &PairRecord) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    f.write_all(&serde_json::to_vec_pretty(rec)?)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn make_private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).with_context(|| format!("creating {}", dir.display()))
}
