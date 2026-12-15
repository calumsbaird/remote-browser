//! Device groups (hp2p's `group` module) in the web client: this browser joins the group of
//! a host it pairs with, waits for a root to sign it in (a touch of a security key that is
//! one), and then reaches every host in the group with no code. Kept in localStorage.
use anyhow::{anyhow, Result};
use hp2p::group::{self, Local, Membership, Outcome};

use crate::key::APP;

/// Where the group is kept in localStorage: the group secret, this browser's group key
/// and the signed state.
const GROUP_KEY: &str = "rb.group";
/// This browser's group key while it is in no group, so a host's pin stays good.
const MEMBER_KEY: &str = "rb.group.key";

fn storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok().flatten()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

pub fn membership() -> Option<Membership> {
    storage()?.get_item(GROUP_KEY).ok().flatten().and_then(|s| serde_json::from_str(&s).ok())
}

fn save(m: Option<&Membership>) {
    let Some(st) = storage() else { return };
    match m {
        Some(m) => {
            if let Ok(s) = serde_json::to_string(m) {
                let _ = st.set_item(GROUP_KEY, &s);
            }
        }
        None => {
            let _ = st.remove_item(GROUP_KEY);
        }
    }
}

fn member_key() -> iroh::SecretKey {
    let st = storage();
    if let Some(b) = st.as_ref().and_then(|s| s.get_item(MEMBER_KEY).ok().flatten()).and_then(|s| unhex(&s)) {
        return iroh::SecretKey::from_bytes(&b);
    }
    new_key()
}

fn new_key() -> iroh::SecretKey {
    let k = iroh::SecretKey::generate();
    if let Some(s) = storage() {
        let _ = s.set_item(MEMBER_KEY, &hex(&k.to_bytes()));
    }
    k
}

/// What members see this browser as.
fn name() -> String {
    format!("remote browser viewer on {}", hp2p::platform::device_description())
}

fn local(worker: &str) -> Local {
    Local {
        membership: membership(),
        key: member_key(),
        name: name(),
        browser: true,
        roots: vec![],
        auto: false,
        wants: true,
        worker: worker.to_string(),
    }
}

/// Take what a hello taught in. Returns a line for the log when something changed.
fn adopt(after: Local) -> Option<String> {
    let mut cur = membership();
    let mut line = None;
    match (cur.as_mut(), after.membership) {
        (Some(c), Some(new)) if c.group() == new.group() => {
            if c.merge(&new.bundle).unwrap_or(false) {
                line = Some("device group: news merged".to_string());
            }
        }
        (None, Some(new)) => {
            line = Some(if new.certified() {
                "joined the device group".to_string()
            } else {
                "joined the device group, waiting to be signed in (Sign in with my security key)".to_string()
            });
            cur = Some(new);
        }
        _ => {}
    }
    if cur.as_ref().is_some_and(|m| m.revoked()) {
        leave();
        return Some("this browser was revoked from the device group: it left".into());
    }
    if line.is_some() {
        save(cur.as_ref());
    }
    line
}

/// Say hello about groups to the host on a new session, as the side that dialed.
/// `group_peer`: the session came through the group, so the host must be a member.
pub async fn hello(s: &hp2p::Session, worker: &str, group_peer: bool) -> Result<Option<String>> {
    let (mut send, mut recv) = s.open_proto(group::PROTO).await?;
    let mut l = local(worker);
    let r = hp2p::session::timeout(group::HELLO_WAIT, group::exchange(&mut send, &mut recv, &mut l, group_peer.then_some(s.peer))).await;
    let _ = send.finish();
    match r {
        None => Ok(None),
        Some(Err(e)) if group::is_not_member(&e) => Err(e),
        // A host from before device groups doesn't answer: nothing changes.
        Some(Err(_)) => Ok(None),
        Some(Ok((outcome, _))) => {
            let line = adopt(l);
            Ok(line.or_else(|| match outcome {
                Outcome::Nothing | Outcome::Synced { changed: false } => None,
                o => Some(format!("device group: {o:?}")),
            }))
        }
    }
}

/// Connect to host `dev` through the group (its lobby id).
pub async fn connect(worker: &str, dev: &str) -> Result<hp2p::Session> {
    let mut l = local(worker);
    let (s, _, _) = Box::pin(group::connect(hp2p::Options::new(worker.to_string()), &mut l, dev)).await?;
    adopt(l);
    Ok(s)
}

/// Merge the Worker's copy of the group, and give it this browser's.
pub async fn sync(worker: &str) -> Result<()> {
    let Some(mut m) = membership() else { return Ok(()) };
    group::store_state(&hp2p::Options::new(worker.to_string()), &mut m).await?;
    let mut l = local(worker);
    l.membership = Some(m);
    adopt(l);
    Ok(())
}

/// Sign this browser in with a security key that is a root of the group (its PRF secret).
pub async fn admit_self(worker: &str, prf: &[u8]) -> Result<()> {
    let root = group::RootKey::from_prf(prf)?;
    let mut m = membership().ok_or_else(|| anyhow!("this browser isn't in a device group"))?;
    let st = m.state()?;
    if !st.is_root(&root.public().id()) {
        return Err(anyhow!("that security key isn't a root of this group (add it with `hp2p group add-key`)"));
    }
    let me = m.me().to_string();
    m.admit(&root, &me, &name(), true)?;
    save(Some(&m));
    sync(worker).await
}

/// The remote browser hosts in the group, online or not.
pub async fn hosts(worker: &str) -> Result<Vec<hp2p::KeyDevice>> {
    let Some(m) = membership() else { return Ok(vec![]) };
    if !m.certified() {
        return Ok(vec![]);
    }
    Ok(group::devices(&hp2p::Options::new(worker.to_string()), &m).await?.into_iter().filter(|d| d.app.as_deref() == Some(APP)).collect())
}

/// Where this browser stands, for the panel.
pub enum Standing {
    None,
    Pending,
    Member { members: usize },
}

pub fn standing() -> Standing {
    match membership().and_then(|m| m.state().ok().map(|st| (m.certified(), st.members.len()))) {
        None => Standing::None,
        Some((false, _)) => Standing::Pending,
        Some((true, members)) => Standing::Member { members },
    }
}

/// Leave the group on this browser, with a new group key so it can be let in again.
pub fn leave() {
    save(None);
    new_key();
}
