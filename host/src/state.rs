//! What a running host shares with `rb-host status` and `rb-host pair`: the current pairing
//! code and how each paired device is connected. It lives in memory and, once [`init`] has
//! been called, in a small JSON file (readable by you only) that is rewritten on each change.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct State {
    /// Process id of the host that wrote this; 0 once it has stopped.
    pub pid: u32,
    pub version: String,
    /// Unix seconds when the host started.
    pub started: u64,
    /// Local address to open on this machine (with its token).
    pub local_url: Option<String>,
    /// The code new devices can pair with now, if any.
    pub pairing: Option<Pairing>,
    /// True when the host was started with pairing off.
    pub pairing_off: bool,
    /// Paired devices by short id.
    #[serde(default)]
    pub devices: BTreeMap<String, Device>,
    /// Profiles whose browser runs now.
    #[serde(default)]
    pub browsers: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pairing {
    pub code: String,
    pub link: String,
    pub site: String,
    /// Unix seconds when the code stops working.
    pub expires: u64,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Device {
    pub connected: bool,
    /// "direct", "relay", "TURN" and so on, while connected.
    pub route: Option<String>,
    pub rtt_ms: Option<u64>,
    /// Unix seconds: connected since, and last seen connected.
    pub since: Option<u64>,
    pub last_seen: Option<u64>,
}

struct Shared {
    path: Option<PathBuf>,
    state: State,
}

static SHARED: Mutex<Shared> = Mutex::new(Shared { path: None, state: empty() });

const fn empty() -> State {
    State { pid: 0, version: String::new(), started: 0, local_url: None, pairing: None, pairing_off: false, devices: BTreeMap::new(), browsers: Vec::new() }
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Where the state file goes: `$XDG_STATE_HOME/remote-browser/host.json`.
pub fn default_path() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| ".".into());
    std::env::var_os("XDG_STATE_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".local/state")).join("remote-browser/host.json")
}

/// Start sharing state through `path`, keeping when each device was last seen.
pub fn init(path: &Path) {
    let previous = read(path).map(|s| s.devices).unwrap_or_default();
    let mut g = SHARED.lock().unwrap();
    g.path = Some(path.to_path_buf());
    g.state = State { pid: std::process::id(), version: env!("CARGO_PKG_VERSION").into(), started: now(), ..empty() };
    for (id, d) in previous {
        g.state.devices.insert(id, Device { last_seen: d.last_seen, ..Device::default() });
    }
    write(&g);
}

/// Change the state and write it out.
pub fn update(f: impl FnOnce(&mut State)) {
    let mut g = SHARED.lock().unwrap();
    f(&mut g.state);
    write(&g);
}

/// A copy of this process's state.
pub fn get() -> State {
    SHARED.lock().unwrap().state.clone()
}

/// Mark the host stopped, so `status` doesn't take a reused process id for it.
pub fn stopped() {
    update(|s| {
        s.pid = 0;
        s.pairing = None;
        for d in s.devices.values_mut() {
            if d.connected {
                d.connected = false;
                d.last_seen = Some(now());
            }
        }
    });
}

fn write(g: &Shared) {
    let Some(path) = &g.path else { return };
    let _ = (|| -> std::io::Result<()> {
        use std::io::Write;
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        if let Some(dir) = path.parent() {
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        }
        let tmp = path.with_extension("tmp");
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        f.write_all(&serde_json::to_vec_pretty(&g.state).unwrap_or_default())?;
        std::fs::rename(&tmp, path)
    })();
}

/// The state another process wrote.
pub fn read(path: &Path) -> Option<State> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// The state of a host that is running now, if one is.
pub fn running(path: &Path) -> Option<State> {
    let s = read(path)?;
    alive(s.pid).then_some(s)
}

/// True if `pid` is a live rb-host process.
pub fn alive(pid: u32) -> bool {
    pid != 0
        && std::fs::read_to_string(format!("/proc/{pid}/comm")).map(|c| c.trim() == "rb-host").unwrap_or(false)
}
