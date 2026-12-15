//! Device groups (hp2p's `group` module): this host joins the group of a device it pairs
//! with, so every member of the group can reach it with no code, and a device the group
//! revokes is cut off here too.
//!
//! The host joins groups and never makes one or holds a root: the group belongs to your
//! hp2p devices (`hp2p group`), and a root on one of them signs the host in. It says it is
//! the remote browser ([`crate::hp2p::KEY_APP`]), so hp2p daemons don't dial it, and the
//! web client finds it in the group's device list. Kept in `group/` beside the pairings:
//! `group.json` (the group secret and its signed state) and `member.key`, both 0600.
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result};
use hp2p::group::{self, Local, Membership, Outcome};
use hp2p::{Options, Session};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::driver::Cmd;
use crate::hp2p::{Config, KEY_APP};

/// How often the host merges the Worker's copy of the group (revocations from members it
/// isn't connected to arrive this way).
const SYNC_EVERY: Duration = Duration::from_secs(300);
/// How often the host looks for `rb-host group leave|off|on` from the command line.
const WATCH_EVERY: Duration = Duration::from_secs(3);

/// Where the group is kept: beside the pairings folder.
pub fn dir(pairs: &Path) -> PathBuf {
    pairs.parent().unwrap_or(pairs).join("group")
}

fn group_file(pairs: &Path) -> PathBuf {
    dir(pairs).join("group.json")
}

fn key_file(pairs: &Path) -> PathBuf {
    dir(pairs).join("member.key")
}

/// `rb-host group off`: don't join groups.
pub fn off_file(pairs: &Path) -> PathBuf {
    dir(pairs).join("off")
}

/// The group key the peer of a pairing showed at its first hello, kept beside the pairing.
fn member_file(pairing: &Path) -> PathBuf {
    pairing.with_extension("member")
}

pub fn load(pairs: &Path) -> Option<Membership> {
    std::fs::read(group_file(pairs)).ok().and_then(|b| serde_json::from_slice(&b).ok())
}

fn load_key(pairs: &Path) -> Result<iroh::SecretKey> {
    if let Some(b) = std::fs::read_to_string(key_file(pairs)).ok().and_then(|s| hex_decode(s.trim())) {
        return Ok(iroh::SecretKey::from_bytes(&b));
    }
    let k = iroh::SecretKey::generate();
    write_private(&key_file(pairs), hex_encode(&k.to_bytes()).as_bytes())?;
    Ok(k)
}

fn hex_encode(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn hex_decode(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    if let Some(d) = path.parent() {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(d).with_context(|| format!("creating {}", d.display()))?;
    }
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// The running host's side of its group.
struct Here {
    cfg: Arc<Config>,
    cmds: mpsc::Sender<Cmd>,
    key: iroh::SecretKey,
    membership: Option<Membership>,
    lobby: Option<tokio::task::JoinHandle<()>>,
}

static HERE: OnceLock<Mutex<Here>> = OnceLock::new();

/// Sessions running now with installed hp2p apps (not browsers, which only say hello as
/// they connect): the host passes the group's news to them, so it crosses the group at once.
static APPS: Mutex<Vec<std::sync::Weak<Session>>> = Mutex::new(Vec::new());

fn here() -> Option<&'static Mutex<Here>> {
    HERE.get()
}

/// Start groups for a running host: its lobby if it is a member, a sync with the Worker,
/// and a watch for the command line's changes.
pub fn start(cfg: Arc<Config>, cmds: mpsc::Sender<Cmd>) -> Result<()> {
    let key = load_key(&cfg.dir)?;
    let membership = load(&cfg.dir);
    if let Some(st) = membership.as_ref().and_then(|m| m.state().ok()) {
        info!("in device group {} ({} members)", &st.group[..8], st.members.len());
    }
    let _ = HERE.set(Mutex::new(Here { cfg, cmds, key, membership, lobby: None }));
    restart_lobby();
    tokio::spawn(async {
        loop {
            push().await;
            tokio::time::sleep(SYNC_EVERY).await;
        }
    });
    tokio::spawn(watch());
    Ok(())
}

/// Pick up `rb-host group leave` from the command line: the file goes, so the group goes.
async fn watch() {
    loop {
        tokio::time::sleep(WATCH_EVERY).await;
        let Some(h) = here() else { return };
        let gone = {
            let h = h.lock().unwrap();
            h.membership.is_some() && !group_file(&h.cfg.dir).exists()
        };
        if gone {
            info!("left the device group");
            leave_here(false);
        }
    }
}

/// What this host brings to a group hello now.
fn local() -> Option<Local> {
    let h = here()?.lock().unwrap();
    let off = off_file(&h.cfg.dir).exists();
    Some(Local {
        membership: h.membership.clone(),
        key: h.key.clone(),
        name: name(&h.cfg),
        browser: false,
        roots: vec![],
        auto: false,
        wants: !off,
        worker: h.cfg.worker.clone(),
    })
}

/// What members see this host as: its security key name if enrolled, else the machine's.
fn name(cfg: &Config) -> String {
    crate::hp2p::load_key(&cfg.dir).and_then(|k| k.name).unwrap_or_else(|| {
        let host = std::fs::read_to_string("/proc/sys/kernel/hostname").map(|s| s.trim().to_string()).ok().filter(|s| !s.is_empty());
        format!("browser on {}", host.unwrap_or_else(|| "this machine".into()))
    })
}

/// Take what a hello taught `after` in. Returns (joined or got its cert just now, changed).
fn adopt(after: Local) -> (bool, bool) {
    let Some(h) = here() else { return (false, false) };
    let mut h = h.lock().unwrap();
    let was = h.membership.as_ref().is_some_and(|m| m.certified());
    let had = h.membership.is_some();
    let mut changed = false;
    match (h.membership.as_mut(), after.membership) {
        (Some(cur), Some(new)) if cur.group() == new.group() => changed = cur.merge(&new.bundle).unwrap_or(false),
        (None, Some(mut new)) => {
            new.app = Some(KEY_APP.into());
            info!("joined device group {}", &new.group()[..8.min(new.group().len())]);
            h.membership = Some(new);
            changed = true;
        }
        _ => {}
    }
    if let Some(m) = h.membership.as_ref().filter(|_| changed) {
        match serde_json::to_vec_pretty(m) {
            Ok(b) => {
                if let Err(e) = write_private(&group_file(&h.cfg.dir), &b) {
                    warn!("saving the device group: {e:#}");
                }
            }
            Err(e) => warn!("saving the device group: {e:#}"),
        }
    }
    let now = h.membership.as_ref().is_some_and(|m| m.certified());
    ((!had && h.membership.is_some()) || (!was && now), changed)
}

/// After a change: drop devices that are out, open the lobby if the host just got in, and
/// give the Worker the news.
fn changed(joined: bool) {
    if joined {
        restart_lobby();
    }
    enforce();
    tokio::spawn(push());
    let live: Vec<Arc<Session>> = {
        let mut apps = APPS.lock().unwrap();
        apps.retain(|w| w.strong_count() > 0);
        apps.iter().filter_map(|w| w.upgrade()).collect()
    };
    for s in live {
        tokio::spawn(tell(s));
    }
}

/// Open a hello to an installed hp2p app on `s`, with what the host knows now.
async fn tell(s: Arc<Session>) {
    let Some(mut l) = local() else { return };
    let Ok(Ok((mut send, mut recv))) = tokio::time::timeout(Duration::from_secs(4), s.open_proto(group::PROTO)).await else { return };
    let r = tokio::time::timeout(Duration::from_secs(4), group::exchange(&mut send, &mut recv, &mut l, None)).await;
    let _ = send.finish();
    if let Ok(Ok(_)) = r {
        let (joined, ch) = adopt(l);
        if joined {
            restart_lobby();
        }
        if ch {
            enforce();
        }
    }
}

/// Answer the group hellos a paired device sends on `s` (on every connection, and again
/// whenever its group changes) until the session ends. `group_peer`: the session came
/// through the group lobby, so the device must stay a member.
pub async fn hellos(s: Arc<Session>, pairing: PathBuf, group_peer: bool) {
    // A visit through a security key keeps nothing: no group for it.
    let rec = s.pair_record();
    if rec.key_device.as_deref() == Some(hp2p::key::VISITOR) {
        return;
    }
    if !rec.peer_is_browser {
        APPS.lock().unwrap().push(Arc::downgrade(&s));
    }
    while let Some((proto, mut send, mut recv)) = s.accept_proto().await {
        if proto != group::PROTO {
            continue;
        }
        let Some(mut l) = local() else { return };
        let r = tokio::time::timeout(group::HELLO_WAIT, group::exchange(&mut send, &mut recv, &mut l, group_peer.then_some(s.peer))).await;
        let _ = send.finish();
        match r {
            Err(_) => debug!("a group hello timed out"),
            Ok(Err(e)) if group::is_not_member(&e) => {
                info!("a device isn't in the group any more: {e:#}");
                // Give our hello (with the revocation in it) time to arrive first.
                tokio::time::sleep(Duration::from_secs(2)).await;
                let _ = std::fs::remove_file(&pairing);
                let _ = std::fs::remove_file(member_file(&pairing));
                return;
            }
            Ok(Err(e)) => debug!("group hello: {e:#}"),
            Ok(Ok((outcome, theirs))) => {
                let mf = member_file(&pairing);
                if !mf.exists() && pairing.exists() {
                    let _ = write_private(&mf, theirs.member.as_bytes());
                }
                if !matches!(outcome, Outcome::Nothing | Outcome::Synced { changed: false }) {
                    info!("group hello: {outcome:?}");
                }
                let (joined, ch) = adopt(l);
                if joined || ch {
                    changed(joined);
                }
            }
        }
    }
}

/// Keep the group's lobby open while this host is a signed-in member.
fn restart_lobby() {
    let Some(h) = here() else { return };
    let mut h = h.lock().unwrap();
    if let Some(l) = h.lobby.take() {
        l.abort();
    }
    let Some(m) = h.membership.clone() else { return };
    if !m.certified() {
        info!("waiting for a root of the group to sign this host in (`hp2p group admit NAME` on a device with one)");
        return;
    }
    let (cfg, cmds) = (h.cfg.clone(), h.cmds.clone());
    h.lobby = Some(tokio::spawn(lobby(cfg, cmds, m)));
}

async fn lobby(cfg: Arc<Config>, cmds: mpsc::Sender<Cmd>, m: Membership) {
    let opts = Options::new(cfg.worker.clone());
    let mut lobby = match group::lobby(&opts, &m) {
        Ok(l) => l,
        Err(e) => return warn!("device group: {e:#}"),
    };
    info!("the group's devices can connect with no code");
    loop {
        let knock = match lobby.next().await {
            Ok(k) => k,
            Err(e) => return warn!("device group lobby closed: {e:#}"),
        };
        let (cfg, cmds, opts) = (cfg.clone(), cmds.clone(), opts.clone());
        tokio::spawn(async move {
            let Some(mut l) = local() else { return };
            match Box::pin(group::answer(&opts, &mut l, &knock)).await {
                Ok((s, _, theirs)) => {
                    let (joined, ch) = adopt(l);
                    if joined || ch {
                        changed(joined);
                    }
                    info!("{} connected through the device group", theirs.name);
                    crate::hp2p::group_visit(cfg, s, theirs.member, cmds).await;
                }
                Err(e) => warn!("a device group connection failed: {e:#}"),
            }
        });
    }
}

/// Note a group visit's member key beside its pairing file, so a revocation ends it.
pub fn pin(pairing: &Path, member: &str) {
    let _ = write_private(&member_file(pairing), member.as_bytes());
}

/// Merge the Worker's copy of the group and give it the host's.
async fn push() {
    let Some((mut m, worker)) = here().and_then(|h| {
        let h = h.lock().unwrap();
        h.membership.clone().map(|m| (m, h.cfg.worker.clone()))
    }) else {
        return;
    };
    if let Err(e) = group::store_state(&Options::new(worker), &mut m).await {
        debug!("device group state: {e:#}");
    }
    let Some(mut l) = local() else { return };
    l.membership = Some(m);
    let (joined, ch) = adopt(l);
    if joined {
        restart_lobby();
    }
    if ch {
        enforce();
    }
}

/// Drop pairings and visits of revoked devices, and group visits of devices no longer
/// members. Leave the group if this host was revoked.
fn enforce() {
    let Some(h) = here() else { return };
    let (m, pairs) = {
        let h = h.lock().unwrap();
        (h.membership.clone(), h.cfg.dir.clone())
    };
    let Some(m) = m else { return };
    let Ok(st) = m.state() else { return };
    if st.revoked.contains_key(&m.me().to_string()) {
        warn!("this host was revoked from its device group: leaving it");
        leave_here(true);
        return;
    }
    for (dir, group_only) in [(pairs.clone(), false), (pairs.join("visits"), true)] {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("member") {
                continue;
            }
            let Ok(member) = std::fs::read_to_string(&p) else { continue };
            let member = member.trim();
            let out = st.revoked.contains_key(member) || (group_only && !st.members.contains_key(member));
            if out {
                info!("dropping a device the group revoked ({})", &member[..10.min(member.len())]);
                let _ = std::fs::remove_file(p.with_extension("json"));
                let _ = std::fs::remove_file(&p);
            }
        }
    }
}

/// Stop being in the group here. `revoked`: also forget pairings with its members, who
/// won't answer any more.
fn leave_here(revoked: bool) {
    let Some(h) = here() else { return };
    let mut h = h.lock().unwrap();
    if let Some(l) = h.lobby.take() {
        l.abort();
    }
    if let Some(st) = h.membership.as_ref().filter(|_| revoked).and_then(|m| m.state().ok()) {
        for dir in [h.cfg.dir.clone(), h.cfg.dir.join("visits")] {
            let Ok(rd) = std::fs::read_dir(&dir) else { continue };
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().and_then(|x| x.to_str()) == Some("member")
                    && std::fs::read_to_string(&p).is_ok_and(|k| st.members.contains_key(k.trim()))
                {
                    let _ = std::fs::remove_file(p.with_extension("json"));
                    let _ = std::fs::remove_file(&p);
                }
            }
        }
    }
    h.membership = None;
    let _ = std::fs::remove_file(group_file(&h.cfg.dir));
    // A new group key, so a group can let it in again: a revoked key stays out for good.
    let k = iroh::SecretKey::generate();
    let _ = write_private(&key_file(&h.cfg.dir), hex_encode(&k.to_bytes()).as_bytes());
    h.key = k;
}

/// `rb-host group`: the group this host is in.
pub fn status(pairs: &Path) -> String {
    let off = off_file(pairs).exists();
    let Some(m) = load(pairs) else {
        return if off {
            "not in a device group, and staying out of them (`rb-host group on`)".into()
        } else {
            "not in a device group: pair it with a device that is in one (`hp2p pair` with this host's code), and it joins".into()
        };
    };
    let Ok(st) = m.state() else { return "the device group here can't be read".into() };
    let me = m.me().to_string();
    let mut lines = vec![format!(
        "device group {} (this host: \"{}\", {})",
        &st.group[..8],
        m.name,
        if st.members.contains_key(&me) { "a member: the group's devices connect with no code" } else { "waiting for a root to sign it in: `hp2p group admit NAME` on a device with one" }
    )];
    lines.push("members:".into());
    for c in st.members.values() {
        lines.push(format!("  {:<24} {}{}{}", c.name, &c.member[..10], if c.browser { " browser" } else { "" }, if c.member == me { ", this host" } else { "" }));
    }
    if !st.revoked.is_empty() {
        lines.push(format!("revoked: {}", st.revoked.len()));
    }
    lines.join("\n")
}

/// `rb-host group leave`: a running host notices within seconds.
pub async fn leave(pairs: &Path) -> Result<String> {
    let Some(m) = load(pairs) else { return Ok("this host isn't in a device group".into()) };
    let id = m.lobby_identity();
    let _ = hp2p::key::forget(&Options::new(m.worker.clone()), &id, id.device.as_deref().unwrap_or_default()).await;
    std::fs::remove_file(group_file(pairs))?;
    let k = iroh::SecretKey::generate();
    write_private(&key_file(pairs), hex_encode(&k.to_bytes()).as_bytes())?;
    Ok("left the device group: its devices no longer reach this host through it (pairings made with a code stay)".into())
}

/// `rb-host group off|on`.
pub fn set_off(pairs: &Path, off: bool) -> Result<String> {
    if off {
        write_private(&off_file(pairs), b"")?;
        Ok("this host stays out of device groups from now on (a group it's in stays: `rb-host group leave`)".into())
    } else {
        let _ = std::fs::remove_file(off_file(pairs));
        Ok("this host joins device groups again".into())
    }
}
