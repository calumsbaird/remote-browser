//! Starting the browser: a normal, headful Chrome on a display of its own, with its own
//! persistent profile, driven over the DevTools pipe (no port for anything else to reach).
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde_json::json;
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::cdp::{Cdp, Event};
use crate::display::{self, Compositor, Display, Mode};
use crate::proc;

pub struct Launch {
    pub browser: Option<PathBuf>,
    pub profile: PathBuf,
    pub display: Mode,
    pub width: u32,
    pub height: u32,
}

/// The browser and its display. Dropping this stops them both.
pub struct Running {
    pub display: Display,
    children: Vec<Child>,
}

impl Running {
    /// The compositor, when the browser runs on a private Wayland display.
    pub fn compositor(&self) -> Option<Arc<Compositor>> {
        self.display.compositor()
    }

    /// The ids of the processes started for the browser and its display.
    pub fn pids(&self) -> Vec<u32> {
        self.children.iter().filter_map(|c| c.id()).collect()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        proc::stop_all(&mut self.children, Duration::from_secs(3));
    }
}

const CANDIDATES: &[&str] = &["google-chrome", "google-chrome-stable", "chromium", "chromium-browser", "microsoft-edge", "brave-browser"];

pub fn find_browser() -> Option<PathBuf> {
    CANDIDATES.iter().find_map(|n| display::find_on_path(n))
}

/// The flags for a browser that sites should see as an ordinary one.
pub fn browser_args(profile: &Path, width: u32, height: u32) -> Vec<String> {
    vec![
        format!("--user-data-dir={}", profile.display()),
        "--remote-debugging-pipe".into(),
        // Without this, Chrome under DevTools sets navigator.webdriver, which many sites treat as a bot.
        "--disable-blink-features=AutomationControlled".into(),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
        format!("--window-size={width},{height}"),
        "--window-position=0,0".into(),
    ]
}

pub async fn launch(l: &Launch) -> Result<(Running, Cdp, mpsc::UnboundedReceiver<Event>)> {
    let browser = match &l.browser {
        Some(b) => b.clone(),
        None => find_browser().context("no Chrome or Chromium found on PATH; pass --browser PATH")?,
    };
    std::fs::create_dir_all(&l.profile).with_context(|| format!("creating profile folder {}", l.profile.display()))?;
    clear_stale_lock(&l.profile)?;

    let mut running = Running { display: Display::Headless, children: vec![] };
    running.display = Display::start(l.display, l.width, l.height, &mut running.children).await?;

    let mut cmd = Command::new(&browser);
    cmd.args(browser_args(&l.profile, l.width, l.height));
    running.display.apply(&mut cmd);
    // Chrome's sandbox needs user namespaces, which containers often lack. Opt out only when asked.
    if std::env::var_os("RB_NO_SANDBOX").is_some() {
        cmd.arg("--no-sandbox");
    }
    cmd.arg("about:blank").stdin(std::process::Stdio::null());

    // --remote-debugging-pipe: Chrome reads commands on fd 3 and writes replies and events on fd 4.
    let (cmd_r, cmd_w) = std::io::pipe()?;
    let (ev_r, ev_w) = std::io::pipe()?;
    let (child_in, child_out) = (cmd_r.as_raw_fd(), ev_w.as_raw_fd());
    proc::own(&mut cmd);
    // SAFETY: only fcntl, dup2 and close, which are async-signal-safe.
    unsafe {
        cmd.pre_exec(move || {
            // Move both ends above 3 and 4 first, so placing one cannot overwrite the other.
            let a = libc::fcntl(child_in, libc::F_DUPFD, 10);
            let b = libc::fcntl(child_out, libc::F_DUPFD, 10);
            if a < 0 || b < 0 || libc::dup2(a, 3) < 0 || libc::dup2(b, 4) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            libc::close(a);
            libc::close(b);
            Ok(())
        });
    }
    info!(browser = %browser.display(), display = running.display.name(), "starting the browser");
    running.children.push(cmd.spawn().with_context(|| format!("starting {}", browser.display()))?);
    drop((cmd_r, ev_w));
    let from_browser = tokio::net::unix::pipe::Receiver::from_owned_fd(OwnedFd::from(ev_r))?;
    let to_browser = tokio::net::unix::pipe::Sender::from_owned_fd(OwnedFd::from(cmd_w))?;
    let (cdp, events) = Cdp::over_pipe(from_browser, to_browser);

    match tokio::time::timeout(Duration::from_secs(30), cdp.call("Browser.getVersion", json!({}), None)).await {
        Ok(Ok(v)) => info!(version = v["product"].as_str().unwrap_or("?"), "browser ready"),
        Ok(Err(_)) | Err(_) => {
            tokio::time::sleep(Duration::from_millis(200)).await;
            match running.children.last_mut().unwrap().try_wait()? {
                Some(s) => bail!("the browser exited early ({s}); try RUST_LOG=rb_host=debug or a different --display"),
                None => bail!("the browser did not answer on its DevTools pipe within 30 seconds"),
            }
        }
    }
    Ok((running, cdp, events))
}

/// Chrome refuses to open a profile another Chrome holds. After a crash, or a host that was
/// killed outright, the lock stays behind; remove it when the process it names is gone.
fn clear_stale_lock(profile: &Path) -> Result<()> {
    let lock = profile.join("SingletonLock");
    let Ok(target) = std::fs::read_link(&lock) else { return Ok(()) };
    let target = target.to_string_lossy().into_owned();
    let Some((host, pid)) = target.rsplit_once('-') else { return Ok(()) };
    let pid: i32 = pid.parse().unwrap_or(0);
    let ours = std::fs::read_to_string("/proc/sys/kernel/hostname").map(|h| h.trim() == host).unwrap_or(false);
    if !ours {
        warn!("the profile is locked by {target} on another machine; Chrome may refuse to start");
        return Ok(());
    }
    if proc::pid_alive(pid) {
        bail!(
            "the profile {} is in use by another browser (process {pid}). Close it, or pass --profile DIR",
            profile.display()
        );
    }
    for f in ["SingletonLock", "SingletonCookie", "SingletonSocket"] {
        let _ = std::fs::remove_file(profile.join(f));
    }
    info!("removed a stale profile lock left by process {pid}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_automation_flags() {
        let a = browser_args(Path::new("/p"), 800, 600);
        assert!(a.contains(&"--disable-blink-features=AutomationControlled".to_string()));
        assert!(a.contains(&"--remote-debugging-pipe".to_string()));
        assert!(!a.iter().any(|x| x.starts_with("--enable-automation") || x.starts_with("--remote-debugging-port")));
    }

    #[test]
    fn stale_lock_is_removed() {
        let dir = std::env::temp_dir().join(format!("rb-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let host = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
        // A pid that cannot exist.
        std::os::unix::fs::symlink(format!("{}-2147483000", host.trim()), dir.join("SingletonLock")).unwrap();
        clear_stale_lock(&dir).unwrap();
        assert!(std::fs::symlink_metadata(dir.join("SingletonLock")).is_err());
        // A live pid (ours) is refused.
        std::os::unix::fs::symlink(format!("{}-{}", host.trim(), std::process::id()), dir.join("SingletonLock")).unwrap();
        assert!(clear_stale_lock(&dir).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
