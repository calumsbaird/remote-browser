//! The commands besides starting the host: pair, status, devices, unpair, doctor, service
//! and config. They read what the running host shares (see `rb_host::state`) and the files
//! it keeps; none of them needs the host to be stopped.
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use rb_host::{chrome, display, hp2p, state};

use crate::{config_path, Args};

const UNIT: &str = "rb-host.service";

/// "just now", "5 min ago", "3 h ago", "2 days ago".
fn ago(t: u64) -> String {
    let s = state::now().saturating_sub(t);
    match s {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", s / 60),
        3600..=172_799 => format!("{} h ago", s / 3600),
        _ => format!("{} days ago", s / 86_400),
    }
}

fn duration(s: u64) -> String {
    match s {
        0..=59 => format!("{s} s"),
        60..=3599 => format!("{} min", s / 60),
        _ => format!("{} h {} min", s / 3600, s % 3600 / 60),
    }
}

fn not_running() -> String {
    "rb-host isn't running. Start it with `rb-host`, or `rb-host service install` to keep it running in the background.".into()
}

pub fn pair(args: &Args) -> Result<i32> {
    if !args.hp2p {
        bail!("pairing is off: your saved settings have --no-hp2p (`rb-host config` shows them)");
    }
    let path = state::default_path();
    let Some(mut s) = state::running(&path) else {
        eprintln!("{}", not_running());
        return Ok(1);
    };
    if s.pairing_off {
        bail!("the running host was started with --no-pair, so it takes no new devices. Start it without --no-pair to pair one.");
    }
    // Just after a start or a pairing, the next code takes a moment.
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(p) = s.pairing.as_ref().filter(|p| p.expires > state::now() + 15) {
            print!("{}", hp2p::pairing_text(&p.site, &p.code, (p.expires - state::now()).div_ceil(60)));
            return Ok(0);
        }
        if Instant::now() > until {
            bail!("the host has no pairing code yet. Is it online? `rb-host doctor` checks the connection.");
        }
        std::thread::sleep(Duration::from_millis(500));
        s = state::running(&path).with_context(not_running)?;
    }
}

struct Listed {
    id: String,
    kind: &'static str,
    paired_at: u64,
    live: Option<state::Device>,
}

fn listed(args: &Args, s: Option<&state::State>) -> Vec<Listed> {
    let mut out: Vec<Listed> = hp2p::load(&args.pairs)
        .into_iter()
        .map(|(_, r)| {
            let id = hp2p::short_id(&r.peer);
            Listed {
                live: s.and_then(|s| s.devices.get(&id).cloned()),
                kind: if r.peer_is_browser { "browser" } else { "app" },
                paired_at: r.paired_at,
                id,
            }
        })
        .collect();
    out.sort_by_key(|d| std::cmp::Reverse(d.paired_at));
    out
}

fn describe(d: &Listed, running: bool) -> String {
    match &d.live {
        Some(l) if running && l.connected => {
            let route = l.route.as_deref().unwrap_or("connected");
            let rtt = l.rtt_ms.map(|r| format!(", {r} ms")).unwrap_or_default();
            let since = l.since.map(|t| format!(", for {}", duration(state::now().saturating_sub(t)))).unwrap_or_default();
            format!("connected now: {route}{rtt}{since}")
        }
        Some(state::Device { last_seen: Some(t), .. }) => format!("last seen {}", ago(*t)),
        _ => "not seen since pairing".into(),
    }
}

pub fn status(args: &Args) -> Result<i32> {
    let path = state::default_path();
    let s = state::running(&path);
    match &s {
        Some(s) => println!("rb-host {} is running (process {}, started {}).", s.version, s.pid, ago(s.started)),
        None => println!("{}", not_running()),
    }
    if let Some(active) = service_state() {
        println!("Service: {active}. `rb-host service status` shows its log.");
    }
    if let Some(s) = &s {
        if let Some(url) = &s.local_url {
            println!("On this machine: {url}");
        }
        match &s.pairing {
            Some(p) if p.expires > state::now() => println!(
                "Pairing code: {} ({} min left). `rb-host pair` shows the QR code and link.",
                p.code,
                (p.expires - state::now()).div_ceil(60)
            ),
            _ if s.pairing_off => println!("Pairing: off (started with --no-pair or --no-hp2p)."),
            _ => println!("Pairing code: getting a new one."),
        }
        if !s.browsers.is_empty() {
            println!("Browsers running, by profile: {}.", s.browsers.join(", "));
        }
    }
    let devices = listed(args, s.as_ref());
    if devices.is_empty() {
        println!("No devices paired yet.");
    } else {
        println!("Paired devices ({}):", devices.len());
        for d in &devices {
            println!("  {}  {:<7}  {}", d.id, d.kind, describe(d, s.is_some()));
        }
    }
    Ok(0)
}

pub fn devices(args: &Args) -> Result<i32> {
    let s = state::running(&state::default_path()).or_else(|| state::read(&state::default_path()));
    let running = s.as_ref().map(|s| state::alive(s.pid)).unwrap_or(false);
    let devices = listed(args, s.as_ref());
    if devices.is_empty() {
        println!("No devices paired yet. `rb-host pair` shows how to pair one.");
        return Ok(0);
    }
    println!("{:<10}{:<9}{:<18}NOW", "NAME", "KIND", "PAIRED");
    for d in &devices {
        println!("{:<10}{:<9}{:<18}{}", d.id, d.kind, ago(d.paired_at), describe(d, running));
    }
    println!("\nForget one with `rb-host unpair NAME`.");
    Ok(0)
}

pub fn unpair(args: &Args, name: &str) -> Result<i32> {
    let n = if name == "all" {
        hp2p::forget_all(&args.pairs)?
    } else {
        let name = name.to_ascii_lowercase();
        if name.len() < 4 {
            bail!("give at least the first 4 letters of the name `rb-host devices` shows");
        }
        let matches = hp2p::load(&args.pairs).into_iter().filter(|(_, r)| r.peer.starts_with(&name)).count();
        match matches {
            0 => bail!("no paired device is called {name}. `rb-host devices` lists them."),
            1 => hp2p::forget(&args.pairs, |r| r.peer.starts_with(&name))?,
            _ => bail!("{name} matches {matches} devices; give more of the name"),
        }
    };
    let running = state::running(&state::default_path()).is_some();
    println!(
        "Forgot {n} paired device{}.{}",
        if n == 1 { "" } else { "s" },
        if running && n > 0 { " The running host disconnects it within a few seconds." } else { "" }
    );
    Ok(0)
}

/// `rb-host key [enroll [--name NAME] [--rp ID] | leave]`.
pub async fn key(args: &Args, rest: &[String]) -> Result<i32> {
    let opt = |k: &str| rest.iter().position(|w| w == k).and_then(|i| rest.get(i + 1)).cloned();
    match rest.first().map(String::as_str) {
        None | Some("status") => {
            match hp2p::load_key(&args.pairs) {
                Some(id) => {
                    println!("Enrolled with a security key as \"{}\" (site {}).", id.name.unwrap_or_default(), id.rp_id);
                    println!("Touch the key on any device at {} to connect; `rb-host key leave` stops that.", args.site);
                }
                None => println!("Not enrolled with a security key. `rb-host key enroll` (needs `fido2-tools`) lets you connect from any device by touching your YubiKey."),
            }
            Ok(0)
        }
        Some("enroll") => {
            let worker = ::hp2p::Options::new(args.worker.clone());
            let rp = match opt("--rp") {
                Some(rp) => rp,
                None => ::hp2p::key::rp_id(&worker).await.context("asking the HP2P Worker which site the key is for")?,
            };
            let prf = match std::env::var("HP2P_INSECURE_TEST_PRF") {
                Ok(h) => {
                    eprintln!("rb-host: using HP2P_INSECURE_TEST_PRF instead of a security key (tests only)");
                    hex_decode(&h)?
                }
                Err(_) => {
                    eprintln!("Security key: enter its PIN if asked, then touch it when it blinks.");
                    ::hp2p::key::fido2::derive(&rp)
                        .map_err(|e| if format!("{e:#}").contains("no hp2p credential") {
                            anyhow::anyhow!("this key isn't set up for {rp} yet: use Set up a key on {} (or `hp2p key setup`), then try again", args.worker)
                        } else { e })?
                        .to_vec()
                }
            };
            let mut id = ::hp2p::KeyIdentity::from_prf(&args.worker, &rp, &prf)?;
            if let Some(cur) = hp2p::load_key(&args.pairs).filter(|c| c.group() == id.group()) {
                id = cur;
            }
            id.app = Some(hp2p::KEY_APP.into());
            let name = opt("--name").unwrap_or_else(|| format!("browser on {}", host_name()));
            id.enroll(&name, None);
            hp2p::save_key(&args.pairs, &id)?;
            let running = state::running(&state::default_path()).is_some();
            println!(
                "Enrolled as \"{name}\". Open {} on any device and choose Use my security key.{}",
                args.site,
                if running { "" } else { " (Start the host with `rb-host` first.)" }
            );
            Ok(0)
        }
        Some("leave") => {
            let Some(id) = hp2p::load_key(&args.pairs) else {
                println!("Not enrolled with a security key.");
                return Ok(0);
            };
            let _ = std::fs::remove_file(hp2p::key_path(&args.pairs));
            if let Some(dev) = &id.device {
                let _ = ::hp2p::key::forget(&::hp2p::Options::new(args.worker.clone()), &id, dev).await;
            }
            println!("Left: touching the key no longer reaches this host. Devices paired through it stay paired (`rb-host unpair`).");
            Ok(0)
        }
        Some(w) => bail!("`rb-host key` takes enroll, leave or nothing, not {w}"),
    }
}

fn hex_decode(h: &str) -> Result<Vec<u8>> {
    (0..h.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(h.get(i..i + 2).unwrap_or("x"), 16).context("bad hex"))
        .collect()
}

/// `rb-host group [leave|off|on]`.
pub async fn group(args: &Args, rest: &[String]) -> Result<i32> {
    use rb_host::group;
    let msg = match rest.first().map(String::as_str) {
        None | Some("status") => group::status(&args.pairs),
        Some("leave") => group::leave(&args.pairs).await?,
        Some("off") => group::set_off(&args.pairs, true)?,
        Some("on") => group::set_off(&args.pairs, false)?,
        Some(s) => bail!("use `rb-host group`, `rb-host group leave`, `rb-host group off` or `rb-host group on`, not `{s}`"),
    };
    println!("{msg}");
    Ok(0)
}

fn host_name() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname").map(|s| s.trim().to_string()).ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "this machine".into())
}

pub fn config() -> Result<i32> {
    let path = config_path();
    match std::fs::read_to_string(&path) {
        Ok(t) => print!("Saved settings ({}):\n{t}", path.display()),
        Err(_) => println!(
            "No saved settings; rb-host uses its defaults.\nTo save some: `rb-host run --save --listen 0.0.0.0:8080` (any start options), or edit {}",
            path.display()
        ),
    }
    Ok(0)
}

/// Options that take a value, for writing the settings file.
const WITH_VALUE: &[&str] =
    &["--listen", "--browser", "--profile", "--display", "--cdp", "--client", "--quality", "--token", "--worker", "--site", "--pairs"];

pub fn save_options(given: &[String]) -> Result<()> {
    let mut lines = vec!["# rb-host start options, saved by `rb-host run --save`. One per line.".to_string()];
    let mut it = given.iter().filter(|w| *w != "--save");
    while let Some(opt) = it.next() {
        let name = opt.trim_start_matches("--");
        if WITH_VALUE.contains(&opt.as_str()) {
            lines.push(format!("{name} {}", it.next().map(String::as_str).unwrap_or_default()));
        } else {
            lines.push(name.to_string());
        }
    }
    let path = config_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    write_private(&path, &(lines.join("\n") + "\n"))?;
    println!("Saved to {}. Plain `rb-host`, and the service, start with these from now on.", path.display());
    Ok(())
}

fn write_private(path: &Path, text: &str) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("writing {}", path.display()))?;
    f.write_all(text.as_bytes())?;
    Ok(())
}

// ---------------------------------------------------------------------------------------
// The systemd user service.

fn unit_path() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| ".".into());
    std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".config")).join("systemd/user").join(UNIT)
}

fn systemctl(args: &[&str]) -> Result<std::process::Output> {
    Command::new("systemctl").arg("--user").args(args).output().context("running systemctl")
}

/// "running", "installed, not running" or None when there is no service.
fn service_state() -> Option<String> {
    if !unit_path().is_file() {
        return None;
    }
    let active = systemctl(&["is-active", UNIT]).ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    Some(match active.as_deref() {
        Some("active") => "installed and running".into(),
        Some(other) if !other.is_empty() => format!("installed, {other}"),
        _ => "installed".into(),
    })
}

/// True if process `pid` runs in the service's cgroup.
fn in_service(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/cgroup")).map(|c| c.contains(UNIT)).unwrap_or(false)
}

pub fn unit_text(exe: &Path) -> String {
    format!(
        "# Written by `rb-host service install`; `rb-host service remove` takes it away.\n\
         [Unit]\n\
         Description=remote-browser host\n\
         Wants=network-online.target\n\
         After=network-online.target\n\
         \n\
         [Service]\n\
         ExecStart=\"{}\" run\n\
         Restart=on-failure\n\
         RestartSec=3\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        exe.display()
    )
}

pub fn service(action: &str) -> Result<i32> {
    match action {
        "install" => service_install(),
        "remove" | "uninstall" => {
            if !unit_path().is_file() {
                println!("The service isn't installed.");
                return Ok(0);
            }
            let _ = systemctl(&["disable", "--now", UNIT]);
            std::fs::remove_file(unit_path())?;
            let _ = systemctl(&["daemon-reload"]);
            println!("Stopped the service and removed it. Start the host by hand with `rb-host`.");
            Ok(0)
        }
        "status" => {
            if !unit_path().is_file() {
                println!("The service isn't installed. `rb-host service install` sets it up.");
                return Ok(1);
            }
            let st = Command::new("systemctl").args(["--user", "status", "--no-pager", "--lines=20", UNIT]).status()?;
            Ok(st.code().unwrap_or(1))
        }
        other => bail!("`rb-host service {other}`? Use install, remove or status."),
    }
}

fn service_install() -> Result<i32> {
    if display::find_on_path("systemctl").is_none() || systemctl(&["show-environment"]).map(|o| !o.status.success()).unwrap_or(true) {
        bail!(
            "this system has no systemd user session, so the host can't run as a service here. \
             Start it from your login instead, e.g. add `rb-host >/dev/null 2>&1 &` to ~/.profile."
        );
    }
    if let Some(s) = state::running(&state::default_path()) {
        if !in_service(s.pid) {
            bail!(
                "rb-host is already running by hand (process {}). Stop it first (Ctrl+C in its terminal, or `kill {}`), \
                 then run `rb-host service install` again.",
                s.pid,
                s.pid
            );
        }
    }
    let exe = std::env::current_exe().context("finding this program")?;
    let exe = exe.canonicalize().unwrap_or(exe);
    let path = unit_path();
    std::fs::create_dir_all(path.parent().unwrap())?;
    std::fs::write(&path, unit_text(&exe)).with_context(|| format!("writing {}", path.display()))?;
    for step in [&["daemon-reload"][..], &["enable", UNIT], &["restart", UNIT]] {
        let o = systemctl(step)?;
        if !o.status.success() {
            bail!("systemctl --user {} failed: {}", step.join(" "), String::from_utf8_lossy(&o.stderr).trim());
        }
    }
    println!("Installed the service: the host runs now, starts when you log in, and restarts if it stops.");
    let user = std::env::var("USER").unwrap_or_default();
    let linger = Command::new("loginctl")
        .args(["show-user", &user, "--property=Linger"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "Linger=yes")
        .unwrap_or(true);
    if !linger {
        println!(
            "To keep it running after you log out, and to start it at boot before you log in, run once:\n  sudo loginctl enable-linger {user}"
        );
    }
    // Show how to pair as soon as the service has a code.
    let until = Instant::now() + Duration::from_secs(30);
    while Instant::now() < until {
        if let Some(p) = state::running(&state::default_path()).and_then(|s| s.pairing) {
            println!();
            print!("{}", hp2p::pairing_text(&p.site, &p.code, p.expires.saturating_sub(state::now()).div_ceil(60)));
            return Ok(0);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    println!("It's starting. `rb-host pair` shows how to pair a device, and `rb-host service status` shows its log.");
    Ok(0)
}

// ---------------------------------------------------------------------------------------
// doctor

struct Report {
    failed: usize,
}

impl Report {
    fn ok(&mut self, what: &str) {
        println!("  ok    {what}");
    }
    fn note(&mut self, what: &str) {
        println!("  note  {what}");
    }
    fn fail(&mut self, what: &str) {
        self.failed += 1;
        println!("  FAIL  {what}");
    }
}

fn read_trim(p: &str) -> Option<String> {
    std::fs::read_to_string(p).ok().map(|s| s.trim().to_string())
}

/// Libraries `bin` needs that this machine lacks, by asking the dynamic loader.
fn missing_libraries(bin: &Path) -> Vec<String> {
    let Ok(o) = Command::new("ldd").arg(bin).output() else { return vec![] };
    String::from_utf8_lossy(&o.stdout)
        .lines()
        .filter(|l| l.contains("not found"))
        .filter_map(|l| l.split_whitespace().next().map(str::to_string))
        .collect()
}

/// Send a STUN binding request; true if an answer comes back.
async fn stun(server: &str) -> bool {
    let probe = async {
        let sock = tokio::net::UdpSocket::bind("0.0.0.0:0").await.ok()?;
        sock.connect(server).await.ok()?;
        let mut req = [0u8; 20];
        req[1] = 0x01; // Binding request
        req[4..8].copy_from_slice(&0x2112_A442u32.to_be_bytes());
        rand::Rng::fill(&mut rand::thread_rng(), &mut req[8..20]);
        let mut buf = [0u8; 512];
        for _ in 0..3 {
            sock.send(&req).await.ok()?;
            if let Ok(Ok(n)) = tokio::time::timeout(Duration::from_millis(800), sock.recv(&mut buf)).await {
                if n >= 20 && buf[0..2] == [0x01, 0x01] && buf[8..20] == req[8..20] {
                    return Some(());
                }
            }
        }
        None
    };
    probe.await.is_some()
}

pub async fn doctor(args: &Args) -> Result<i32> {
    let mut r = Report { failed: 0 };
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
    println!("rb-host {} ({exe})\n", env!("CARGO_PKG_VERSION"));

    println!("Host");
    let running = state::running(&state::default_path());
    match &running {
        Some(s) => r.ok(&format!("running (process {}, started {})", s.pid, ago(s.started))),
        None => r.note("not running; start it with `rb-host`, or `rb-host service install`"),
    }
    match service_state() {
        Some(st) => r.ok(&format!("service {st}")),
        None => r.note("no service; `rb-host service install` keeps the host running across restarts"),
    }
    if config_path().is_file() {
        r.ok(&format!("saved settings in {}", config_path().display()));
    }

    println!("\nBrowser");
    let browser: Option<PathBuf> = if args.cdp.is_some() {
        r.ok("uses a browser that is already running (--cdp)");
        None
    } else if let Some(b) = &args.browser {
        if b.is_file() {
            r.ok(&format!("{} (from --browser)", b.display()));
            Some(b.clone())
        } else {
            r.fail(&format!("--browser {} doesn't exist", b.display()));
            None
        }
    } else if let Some(b) = chrome::installed() {
        r.ok(&format!("{} (installed)", b.display()));
        Some(b)
    } else if let Some(b) = chrome::cached(&chrome::cache_dir()) {
        r.ok(&format!("Chrome for Testing, downloaded earlier: {}", b.display()));
        if std::env::consts::ARCH == "x86_64" {
            r.note(&format!("Chrome for Testing never updates itself. {}", chrome::INSTALL_GOOGLE_CHROME));
        }
        Some(b)
    } else if std::env::consts::ARCH == "x86_64" && args.download {
        r.note(&format!(
            "no Chrome or Chromium installed; the host downloads Chrome for Testing (about 150 MB) on first start, \
             which never updates itself. {}",
            chrome::INSTALL_GOOGLE_CHROME
        ));
        None
    } else {
        r.fail(
            "no Chrome or Chromium. Install Brave (curl -fsSL https://browser.csbaird.com/install.sh | RB_BROWSER=brave sh) \
             or Chromium with your package manager (sudo apt install chromium, sudo dnf install chromium or \
             sudo pacman -S chromium), or pass --browser PATH",
        );
        None
    };
    if args.cdp.is_none() {
        let others: Vec<_> = chrome::all_installed()
            .into_iter()
            .filter(|(_, _, p)| browser.as_ref().map(|b| !same_file(b, p)).unwrap_or(true))
            .collect();
        if !others.is_empty() {
            let names: Vec<String> = others.iter().map(|(k, label, _)| format!("{label} ({k})")).collect();
            r.note(&format!(
                "also installed: {}. To switch: rb-host run --browser {} --save",
                names.join(", "),
                others[0].0
            ));
        }
    }
    if let Some(b) = &browser {
        let missing = missing_libraries(b);
        if missing.is_empty() {
            r.ok("the browser has all its libraries");
        } else {
            r.fail(&format!(
                "the browser can't start, it's missing {}. On Debian or Ubuntu, installing Chromium pulls them in \
                 (sudo apt install chromium), or install them one by one",
                missing.join(", ")
            ));
        }
    }
    if std::env::var_os("RB_NO_SANDBOX").is_some() {
        r.note("Chrome's sandbox is off (RB_NO_SANDBOX)");
    } else if read_trim("/proc/sys/kernel/unprivileged_userns_clone").as_deref() == Some("0")
        || read_trim("/proc/sys/user/max_user_namespaces").as_deref() == Some("0")
    {
        r.fail("this kernel turns off user namespaces, which Chrome's sandbox needs. Turn them on, or set RB_NO_SANDBOX=1 (less safe)");
    } else if read_trim("/proc/sys/kernel/apparmor_restrict_unprivileged_userns").as_deref() == Some("1")
        && browser.as_ref().map(|b| chrome::is_downloaded(b)).unwrap_or(args.browser.is_none() && chrome::installed().is_none())
    {
        r.fail(
            "AppArmor blocks the sandbox for a downloaded Chrome (Ubuntu 23.10 and later). Install Google Chrome or Brave \
             from its package, which comes with an AppArmor profile, or set RB_NO_SANDBOX=1 (less safe)",
        );
    } else {
        r.ok("Chrome's sandbox can run");
    }

    println!("\nDisplay");
    let xkb = std::env::var_os("XKB_CONFIG_ROOT").map(PathBuf::from).unwrap_or_else(|| "/usr/share/X11/xkb".into());
    match display::Compositor::start(640, 480) {
        Ok(c) => {
            r.ok(&format!("the built-in display starts ({})", if c.gpu.is_some() { "GPU" } else { "software rendering" }));
            drop(c);
        }
        Err(e) if !xkb.is_dir() => r.fail(&format!(
            "the built-in display can't start ({e:#}): keyboard layouts are missing from {}. \
             Install xkb-data (Debian, Ubuntu) or xkeyboard-config (Fedora, Arch)",
            xkb.display()
        )),
        Err(e) => match display::find_on_path("Xvfb") {
            Some(_) => r.note(&format!("the built-in display can't start ({e:#}); the host uses Xvfb instead")),
            None => r.fail(&format!("the built-in display can't start ({e:#}), and Xvfb isn't installed either; the browser runs headless")),
        },
    }
    let nodes = display::render_nodes();
    if !nodes.is_empty() {
        let list: Vec<String> = nodes.iter().map(|n| n.display().to_string()).collect();
        r.ok(&format!("GPU render node{}: {}", if nodes.len() == 1 { "" } else { "s" }, list.join(", ")));
    }

    println!("\nNetwork");
    match running.as_ref() {
        Some(_) => r.ok(&format!("{} is the host's", args.listen)),
        None => match std::net::TcpListener::bind(args.listen) {
            Ok(_) => r.ok(&format!("{} is free for the local address", args.listen)),
            Err(e) => r.fail(&format!("can't use {}: {e}. Pick another port: `rb-host run --listen 127.0.0.1:8081 --save`", args.listen)),
        },
    }
    if args.hp2p {
        let url = format!("{}/health", args.worker.trim_end_matches('/'));
        let t = Instant::now();
        let res = tokio::task::spawn_blocking(move || ureq::get(&url).timeout(Duration::from_secs(8)).call().map(|_| ()).map_err(|e| e.to_string())).await?;
        match res {
            Ok(()) => r.ok(&format!("connection manager {} answers ({} ms)", args.worker, t.elapsed().as_millis())),
            Err(e) => r.fail(&format!(
                "can't reach the connection manager {} ({e}). Paired devices can't connect until it can: check the internet connection, or a proxy or firewall",
                args.worker
            )),
        }
        let (stun_ok, turn_ok) = tokio::join!(stun("stun.cloudflare.com:3478"), stun("turn.cloudflare.com:3478"));
        if stun_ok {
            r.ok("UDP reaches the internet (STUN), so devices can connect directly");
        } else {
            r.note("no answer over UDP from STUN: sessions stay on the relay, which works but is slower");
        }
        if turn_ok {
            r.ok("the TURN server answers over UDP");
        } else {
            r.note("no answer over UDP from the TURN server; where no direct path exists, sessions use the relay");
        }
    } else {
        r.note("pairing and peer to peer sessions are off (--no-hp2p)");
    }

    println!("\nPairings");
    let n = hp2p::load(&args.pairs).len();
    r.ok(&format!("{n} paired device{} in {}", if n == 1 { "" } else { "s" }, args.pairs.display()));
    if let Ok(m) = std::fs::metadata(&args.pairs) {
        use std::os::unix::fs::PermissionsExt;
        if m.permissions().mode() & 0o077 != 0 {
            r.fail(&format!("{} can be read by other users; it holds private keys. Fix: chmod 700 {}", args.pairs.display(), args.pairs.display()));
        }
    }

    println!();
    if r.failed == 0 {
        println!("Everything rb-host needs is in place.");
        Ok(0)
    } else {
        println!("{} problem{} to fix; each FAIL line says how.", r.failed, if r.failed == 1 { "" } else { "s" });
        Ok(1)
    }
}

/// Whether two paths are the same file, through links (google-chrome is a link to /opt/google/chrome).
fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}
