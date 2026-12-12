//! The screen the browser draws on.
//!
//! The host gives the browser a display of its own, so nothing is shared with the
//! desktop and it does not matter whether the desktop runs X11, Wayland or nothing:
//!
//! - **Wayland**: the host's own headless compositor ([`crate::compositor`]). The host
//!   sizes its one output to match the viewer and encodes it as video.
//! - **Xvfb**: a private virtual X server, if the compositor cannot start.
//! - **Headless**: Chrome's own headless mode, the last resort.
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use tokio::process::{Child, Command};
use tracing::info;

pub use crate::compositor::Compositor;
use crate::proc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// The best this machine has: the built-in Wayland compositor, then Xvfb, then headless.
    Auto,
    Wayland,
    Xvfb,
    Headless,
}

impl std::str::FromStr for Mode {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        Ok(match s {
            "auto" => Mode::Auto,
            "wayland" => Mode::Wayland,
            "xvfb" | "x11" => Mode::Xvfb,
            "headless" => Mode::Headless,
            _ => bail!("display must be auto, wayland, xvfb or headless"),
        })
    }
}

pub fn find_on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(name)).find(|p| p.is_file())
}

/// The machine's GPU render nodes, e.g. /dev/dri/renderD128, in order.
pub fn render_nodes() -> Vec<PathBuf> {
    let Ok(dir) = std::fs::read_dir("/dev/dri") else { return vec![] };
    let mut nodes: Vec<PathBuf> = dir
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).map(|n| n.starts_with("renderD")).unwrap_or(false))
        .collect();
    nodes.sort();
    nodes
}

/// A display the browser runs on, and what to set in the browser's environment to use it.
pub enum Display {
    Wayland(Arc<Compositor>),
    X11 { display: String },
    Headless,
}

impl Display {
    /// Start the display for `mode`. Started processes go into `children`.
    pub async fn start(mode: Mode, width: u32, height: u32, children: &mut Vec<Child>) -> Result<Display> {
        match mode {
            Mode::Headless => Ok(Display::Headless),
            Mode::Wayland => Ok(Display::Wayland(Arc::new(Compositor::start(width, height)?))),
            Mode::Xvfb => Ok(Display::X11 { display: start_xvfb(width, height, children).await? }),
            Mode::Auto => {
                match Compositor::start(width, height) {
                    Ok(c) => return Ok(Display::Wayland(Arc::new(c))),
                    Err(e) => info!("{e:#}; trying Xvfb"),
                }
                match start_xvfb(width, height, children).await {
                    Ok(d) => return Ok(Display::X11 { display: d }),
                    Err(e) => info!("{e:#}"),
                }
                info!("no private display could start; running the browser headless");
                Ok(Display::Headless)
            }
        }
    }

    /// Point the browser at this display, and nothing else.
    pub fn apply(&self, cmd: &mut Command) {
        for v in ["DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "SWAYSOCK", "XDG_SESSION_TYPE"] {
            cmd.env_remove(v);
        }
        match self {
            Display::Wayland(c) => {
                cmd.env("XDG_RUNTIME_DIR", &c.runtime_dir)
                    .env("WAYLAND_DISPLAY", &c.wayland_display)
                    .env("XDG_SESSION_TYPE", "wayland")
                    .arg("--ozone-platform=wayland")
                    // The compositor makes the one window fill the output; this keeps the tab strip and toolbar
                    // out of it, so the window is the page.
                    .arg("--start-fullscreen");
            }
            Display::X11 { display } => {
                // Chrome picks Wayland when XDG_SESSION_TYPE says so, even with DISPLAY set; say X11 plainly.
                cmd.env("DISPLAY", display).env("XDG_SESSION_TYPE", "x11").arg("--ozone-platform=x11");
            }
            Display::Headless => {
                cmd.arg("--headless=new");
            }
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Display::Wayland(c) if c.gpu.is_some() => "private Wayland display on the GPU",
            Display::Wayland(_) => "private Wayland display (software rendering)",
            Display::X11 { .. } => "private X display (Xvfb)",
            Display::Headless => "headless",
        }
    }

    pub fn compositor(&self) -> Option<Arc<Compositor>> {
        match self {
            Display::Wayland(c) => Some(c.clone()),
            _ => None,
        }
    }
}

/// Start an Xvfb display of its own. Returns the display name.
async fn start_xvfb(width: u32, height: u32, children: &mut Vec<Child>) -> Result<String> {
    let n = children.len();
    let r = xvfb_inner(width, height, children).await;
    undo_on_error(&r, children, n);
    r
}

/// If a start-up step failed, stop whatever it started, so the next choice starts clean.
fn undo_on_error<T>(r: &Result<T>, children: &mut Vec<Child>, n: usize) {
    if r.is_err() && children.len() > n {
        let mut started = children.split_off(n);
        proc::stop_all(&mut started, Duration::from_secs(1));
    }
}

async fn xvfb_inner(width: u32, height: u32, children: &mut Vec<Child>) -> Result<String> {
    let xvfb = find_on_path("Xvfb").context("Xvfb not found")?;
    for n in 99..140 {
        if Path::new(&format!("/tmp/.X11-unix/X{n}")).exists() || Path::new(&format!("/tmp/.X{n}-lock")).exists() {
            continue;
        }
        let disp = format!(":{n}");
        let mut cmd = Command::new(&xvfb);
        cmd.args([&disp, "-screen", "0", &format!("{width}x{height}x24"), "-nolisten", "tcp"]).stderr(std::process::Stdio::null());
        proc::own(&mut cmd);
        children.push(cmd.spawn().context("starting Xvfb")?);
        for _ in 0..50 {
            if Path::new(&format!("/tmp/.X11-unix/X{n}")).exists() {
                info!("started X display {disp} for the browser");
                return Ok(disp);
            }
            if let Some(s) = children.last_mut().unwrap().try_wait()? {
                bail!("Xvfb exited ({s})");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        bail!("Xvfb did not start on {disp}");
    }
    bail!("no free X display number")
}

/// A new folder only this user can open, for sockets that must not be shared.
pub(crate) fn private_dir(prefix: &str) -> Result<PathBuf> {
    use rand::Rng;
    use std::os::unix::fs::DirBuilderExt;
    let base = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|p| p.is_dir()).unwrap_or_else(std::env::temp_dir);
    for _ in 0..10 {
        let p = base.join(format!("{prefix}-{:08x}", rand::thread_rng().gen::<u32>()));
        if std::fs::DirBuilder::new().mode(0o700).create(&p).is_ok() {
            return Ok(p);
        }
    }
    bail!("could not make a private folder in {}", base.display())
}
