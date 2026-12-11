//! Starting the browser: its own display (Xvfb) where possible, its own profile, DevTools on a local port.
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use tokio::process::{Child, Command};
use tracing::info;

pub struct Launch {
    pub browser: Option<PathBuf>,
    pub profile: PathBuf,
    pub headless: bool,
    pub width: u32,
    pub height: u32,
}

/// Child processes that stop when this is dropped.
pub struct Running {
    pub devtools_url: String,
    _children: Vec<Child>,
}

const CANDIDATES: &[&str] = &["google-chrome", "google-chrome-stable", "chromium", "chromium-browser", "microsoft-edge", "brave-browser"];

pub fn find_browser() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for name in CANDIDATES {
        for dir in std::env::split_paths(&path) {
            let p = dir.join(name);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(name)).find(|p| p.is_file())
}

/// Start an Xvfb display of its own, so the browser runs headful (as sites expect)
/// with nothing shared with the desktop. Returns the display name.
async fn start_xvfb(width: u32, height: u32, children: &mut Vec<Child>) -> Result<String> {
    let xvfb = find_on_path("Xvfb").context("Xvfb not found")?;
    for n in 99..140 {
        if Path::new(&format!("/tmp/.X11-unix/X{n}")).exists() || Path::new(&format!("/tmp/.X{n}-lock")).exists() {
            continue;
        }
        let disp = format!(":{n}");
        let child = Command::new(&xvfb)
            .args([&disp, "-screen", "0", &format!("{width}x{height}x24"), "-nolisten", "tcp"])
            .kill_on_drop(true)
            .spawn()
            .context("starting Xvfb")?;
        children.push(child);
        for _ in 0..50 {
            if Path::new(&format!("/tmp/.X11-unix/X{n}")).exists() {
                info!("started display {disp} for the browser");
                return Ok(disp);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        bail!("Xvfb did not start on {disp}");
    }
    bail!("no free X display number")
}

pub async fn launch(l: &Launch) -> Result<Running> {
    let browser = match &l.browser {
        Some(b) => b.clone(),
        None => find_browser().context("no Chrome or Chromium found on PATH; pass --browser PATH")?,
    };
    std::fs::create_dir_all(&l.profile).with_context(|| format!("creating profile folder {}", l.profile.display()))?;
    let port_file = l.profile.join("DevToolsActivePort");
    let _ = std::fs::remove_file(&port_file);

    let mut children = vec![];
    let mut headless = l.headless;
    let mut display = None;
    if !headless {
        // A display of its own, so each instance is isolated and X vs Wayland on the desktop does not matter.
        match start_xvfb(l.width, l.height, &mut children).await {
            Ok(d) => display = Some(d),
            Err(e) if std::env::var_os("DISPLAY").is_some() => info!("{e:#}; using the current DISPLAY"),
            Err(e) => {
                info!("{e:#}; running the browser headless instead");
                headless = true;
            }
        }
    }

    let mut cmd = Command::new(&browser);
    cmd.arg(format!("--user-data-dir={}", l.profile.display()))
        .arg("--remote-debugging-address=127.0.0.1")
        .arg("--remote-debugging-port=0")
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg(format!("--window-size={},{}", l.width, l.height))
        .arg("--window-position=0,0")
        .arg("about:blank")
        .kill_on_drop(true);
    if headless {
        cmd.arg("--headless=new");
    }
    if let Some(d) = &display {
        cmd.env("DISPLAY", d).env_remove("WAYLAND_DISPLAY");
    }
    // Chrome's sandbox needs user namespaces, which containers often lack. Opt out only when asked.
    if std::env::var_os("RB_NO_SANDBOX").is_some() {
        cmd.arg("--no-sandbox");
    }
    info!(browser = %browser.display(), headless, "starting the browser");
    children.push(cmd.spawn().with_context(|| format!("starting {}", browser.display()))?);

    // Chrome writes the port and browser path here once DevTools is listening.
    for _ in 0..200 {
        if let Ok(s) = std::fs::read_to_string(&port_file) {
            let mut lines = s.lines();
            if let (Some(port), Some(path)) = (lines.next(), lines.next()) {
                return Ok(Running { devtools_url: format!("ws://127.0.0.1:{port}{path}"), _children: children });
            }
        }
        if let Some(status) = children.last_mut().unwrap().try_wait()? {
            bail!("the browser exited early ({status})");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    bail!("the browser did not open DevTools within 20 seconds")
}
