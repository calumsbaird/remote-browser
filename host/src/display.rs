//! The screen the browser draws on.
//!
//! The host gives the browser a display of its own, so nothing is shared with the
//! desktop and it does not matter whether the desktop runs X11, Wayland or nothing:
//!
//! - **Wayland**: a private, headless sway (wlroots) compositor. With a GPU render
//!   node it renders on the GPU; without one it renders in software. The host sizes
//!   its one output to match the viewer, and can capture it as video.
//! - **Xvfb**: a private virtual X server, for machines without sway.
//! - **Headless**: Chrome's own headless mode, the last resort.
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tracing::info;

use crate::proc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// The best this machine has: Wayland on a GPU, then Xvfb, then Wayland in software, then headless.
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

/// The first GPU render node, e.g. /dev/dri/renderD128.
pub fn render_node() -> Option<PathBuf> {
    let mut nodes: Vec<PathBuf> = std::fs::read_dir("/dev/dri")
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).map(|n| n.starts_with("renderD")).unwrap_or(false))
        .collect();
    nodes.sort();
    nodes.into_iter().next()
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
        let sway = find_on_path("sway");
        let gpu = render_node();
        match mode {
            Mode::Headless => Ok(Display::Headless),
            Mode::Wayland => Ok(Display::Wayland(Arc::new(Compositor::start(sway.context("sway not found")?, gpu, width, height, children).await?))),
            Mode::Xvfb => Ok(Display::X11 { display: start_xvfb(width, height, children).await? }),
            Mode::Auto => {
                if let (Some(sway), Some(_)) = (&sway, &gpu) {
                    match Compositor::start(sway.clone(), gpu.clone(), width, height, children).await {
                        Ok(c) => return Ok(Display::Wayland(Arc::new(c))),
                        Err(e) => info!("{e:#}; trying Xvfb"),
                    }
                }
                match start_xvfb(width, height, children).await {
                    Ok(d) => return Ok(Display::X11 { display: d }),
                    Err(e) => info!("{e:#}"),
                }
                if let Some(sway) = &sway {
                    match Compositor::start(sway.clone(), None, width, height, children).await {
                        Ok(c) => return Ok(Display::Wayland(Arc::new(c))),
                        Err(e) => info!("{e:#}"),
                    }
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

/// A private headless sway with one output.
pub struct Compositor {
    pub runtime_dir: PathBuf,
    pub wayland_display: String,
    pub output: String,
    pub gpu: Option<PathBuf>,
    ipc: PathBuf,
}

impl Compositor {
    async fn start(sway: PathBuf, gpu: Option<PathBuf>, width: u32, height: u32, children: &mut Vec<Child>) -> Result<Compositor> {
        let n = children.len();
        let runtime_dir = private_dir("rb-wayland")?;
        let r = Self::start_inner(sway, gpu, width, height, children, runtime_dir.clone()).await;
        undo_on_error(&r, children, n);
        if r.is_err() {
            let _ = std::fs::remove_dir_all(&runtime_dir);
        }
        r
    }

    async fn start_inner(
        sway: PathBuf,
        gpu: Option<PathBuf>,
        width: u32,
        height: u32,
        children: &mut Vec<Child>,
        runtime_dir: PathBuf,
    ) -> Result<Compositor> {
        let config = runtime_dir.join("sway.conf");
        std::fs::write(
            &config,
            format!(
                "output * mode {width}x{height} scale 1 bg #ffffff solid_color\n\
                 default_border none\n\
                 default_floating_border none\n\
                 xwayland disable\n\
                 focus_follows_mouse no\n\
                 for_window [app_id=\".*\"] fullscreen enable\n"
            ),
        )?;
        let mut cmd = Command::new(&sway);
        cmd.arg("-c").arg(&config);
        for v in ["DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "SWAYSOCK"] {
            cmd.env_remove(v);
        }
        cmd.env("XDG_RUNTIME_DIR", &runtime_dir)
            .env("WLR_BACKENDS", "headless")
            .env("WLR_HEADLESS_OUTPUTS", "1")
            .env("WLR_LIBINPUT_NO_DEVICES", "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::fs::File::create(runtime_dir.join("sway.log"))?);
        match &gpu {
            Some(node) => cmd.env("WLR_RENDER_DRM_DEVICE", node),
            None => cmd.env("WLR_RENDERER", "pixman"),
        };
        proc::own(&mut cmd);
        children.push(cmd.spawn().context("starting sway")?);

        // sway makes its Wayland socket and its IPC socket in the private runtime folder.
        for _ in 0..100 {
            let mut wl = None;
            let mut ipc = None;
            for e in std::fs::read_dir(&runtime_dir)?.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if n.starts_with("wayland-") && !n.ends_with(".lock") {
                    wl = Some(n);
                } else if n.starts_with("sway-ipc.") && n.ends_with(".sock") {
                    ipc = Some(e.path());
                }
            }
            if let (Some(wayland_display), Some(ipc)) = (wl, ipc) {
                let mut c = Compositor { runtime_dir: runtime_dir.clone(), wayland_display, output: String::new(), gpu: gpu.clone(), ipc };
                // The IPC socket can appear a moment before sway answers on it.
                for _ in 0..20 {
                    if let Ok(outs) = c.request(3, "").await {
                        if let Some(name) = outs.as_array().and_then(|a| a.first()).and_then(|o| o["name"].as_str()) {
                            c.output = name.to_string();
                            info!(gpu = ?c.gpu, output = %c.output, "started a private Wayland display");
                            return Ok(c);
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                bail!("sway started but reports no output");
            }
            if let Some(s) = children.last_mut().unwrap().try_wait()? {
                let log = std::fs::read_to_string(runtime_dir.join("sway.log")).unwrap_or_default();
                let tail: Vec<&str> = log.lines().rev().take(5).collect();
                bail!("sway exited ({s}): {}", tail.into_iter().rev().collect::<Vec<_>>().join(" | "));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        bail!("sway did not start within 10 seconds")
    }

    /// One sway IPC request: `type` 0 runs a command, 3 lists outputs.
    async fn request(&self, kind: u32, payload: &str) -> Result<Value> {
        let mut s = UnixStream::connect(&self.ipc).await?;
        let mut msg = b"i3-ipc".to_vec();
        msg.extend_from_slice(&(payload.len() as u32).to_ne_bytes());
        msg.extend_from_slice(&kind.to_ne_bytes());
        msg.extend_from_slice(payload.as_bytes());
        s.write_all(&msg).await?;
        let mut head = [0u8; 14];
        s.read_exact(&mut head).await?;
        if &head[..6] != b"i3-ipc" {
            bail!("unexpected reply from sway");
        }
        let len = u32::from_ne_bytes(head[6..10].try_into().unwrap()) as usize;
        let mut body = vec![0u8; len];
        s.read_exact(&mut body).await?;
        Ok(serde_json::from_slice(&body)?)
    }

    /// Size the output to the viewer: `width`×`height` CSS pixels at `scale` device pixels each.
    /// The browser fills the output, so this sizes the page and sets its devicePixelRatio.
    pub async fn set_size(&self, width: u32, height: u32, scale: f32) -> Result<()> {
        let (pw, ph) = ((width as f32 * scale).round() as u32, (height as f32 * scale).round() as u32);
        let cmd = format!("output {} mode --custom {pw}x{ph} scale {scale}", self.output);
        let r = self.request(0, &cmd).await?;
        if let Some(err) = r.as_array().and_then(|a| a.iter().find(|x| x["success"] == false)) {
            bail!("sway: {}", err["error"].as_str().unwrap_or("command failed"));
        }
        Ok(())
    }
}

impl Drop for Compositor {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.runtime_dir);
    }
}

/// A new folder only this user can open, for sockets that must not be shared.
fn private_dir(prefix: &str) -> Result<PathBuf> {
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
