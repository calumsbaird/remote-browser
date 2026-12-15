use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use rb_host::{cdp::Cdp, chrome, display::Mode, driver, hp2p, launch, server, state};
use tracing::{info, warn};

mod commands;

const HELP: &str = "\
rb-host: run a browser on this machine and use it from any device.

USAGE:
  rb-host                 Start the host. It shows a QR code and a code to pair a device
  rb-host pair            Show the QR code, link and code to pair another device
  rb-host status          Is it running, which devices are paired, how each one is connected
  rb-host devices         List paired devices
  rb-host unpair NAME     Forget a paired device (NAME from `rb-host devices`, or `all`)
  rb-host key enroll      With a security key (YubiKey): touch it here once, then from any
                          device touch it to connect, with no code (`--name NAME`;
                          needs fido2-tools). `rb-host key` shows it, `key leave` stops it
  rb-host group           The device group this host is in: pair it once with a device in
                          your hp2p group, and every device in the group connects with no
                          code. `group leave` leaves it; `group off|on` stays out of groups
  rb-host doctor          Check Chrome, the display, the network and the setup
  rb-host service install Start the host at login and keep it running (systemd user service)
  rb-host service remove  Stop doing that; `rb-host service status` shows how it is doing
  rb-host config          Show the saved settings
  rb-host version         Show the version

START OPTIONS (rb-host [run] [OPTIONS]):
  --save             Remember these options: plain `rb-host` (and the service) uses them
  --listen ADDR      Address to serve on [default: 127.0.0.1:8080]
  --browser NAME     The browser to run: chrome, chromium, edge, brave or vivaldi (the one
                     installed), or its path. With --save it stays the default
                     [default: the first installed of those, in that order, else
                     Chrome for Testing, downloaded into ~/.cache/remote-browser]
  --no-download      Never download Chrome; fail if none is installed
  --profile DIR      Browser profile folder [default: ~/.local/share/remote-browser/profile]
  --display MODE     Where the browser draws: auto, wayland, xvfb or headless [default: auto]
                     auto picks the built-in Wayland display, then Xvfb, then headless
  --headless         Same as --display headless
  --cdp URL          Use a browser that is already running (its ws://... DevTools URL)
  --client DIR       Serve the web client from this folder [default: the copy built in]
  --quality N        JPEG quality, 1-100 [default: 70]
  --no-video         Send JPEG frames even where H.264 video of the display is possible
  --token TOKEN      Access token for the local address [default: random]
  --worker URL       HP2P connection manager [default: https://hp2p.csbaird.com]
  --site URL         Web client that pairing links open [default: https://browser.csbaird.com]
  --no-pair          Show no pairing code; only devices paired earlier can connect
  --no-hp2p          Local port only: no pairing, no peer to peer sessions
  --pairs DIR        Where pairings are kept [default: ~/.local/share/remote-browser/pairs]

FILES:
  ~/.config/remote-browser/host.conf   Saved options, one per line (`listen 0.0.0.0:8080`)
  ~/.local/share/remote-browser/       Browser profile and pairings (private keys: yours only)
  ~/.local/state/remote-browser/       What `status` and `pair` read from the running host

DISPLAY:
  The host has its own Wayland compositor and H.264 encoder built in, so the browser
  gets a private display off your desktop and the page streams as video with nothing
  else installed. Both use the GPU where they can (OpenGL ES; VA-API or NVENC) and
  software where they cannot. Xvfb is the fallback; on it, or with --no-video, the
  page is sent as JPEG frames.

ENVIRONMENT:
  RB_NO_SANDBOX=1    Pass --no-sandbox to the browser (only where the sandbox cannot run)
  RB_GPU=PATH        GPU render node to draw on, e.g. /dev/dri/renderD129; none draws in
                     software [default: the first that works]
  RB_ENCODER=NAME    Video encoder: vaapi, nvenc or software [default: the GPU's, else software]
  RUST_LOG           Log level, e.g. rb_host=debug
";

pub struct Args {
    pub listen: SocketAddr,
    pub browser: Option<PathBuf>,
    pub profile: PathBuf,
    pub display: Mode,
    pub cdp: Option<String>,
    pub client: Option<PathBuf>,
    pub quality: u8,
    pub video: bool,
    pub download: bool,
    pub token: Option<String>,
    pub worker: String,
    pub site: String,
    pub pair: bool,
    pub hp2p: bool,
    pub pairs: PathBuf,
    pub save: bool,
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| ".".into())
}

fn data_dir() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".local/share")).join("remote-browser")
}

pub fn config_path() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".config")).join("remote-browser/host.conf")
}

/// Saved options as command-line words. Each line is an option and its value, with or
/// without the leading `--`; blank lines and `#` comments are skipped.
pub fn saved_options() -> Result<Vec<String>> {
    let path = config_path();
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    Ok(words_of(&text))
}

fn words_of(text: &str) -> Vec<String> {
    let mut out = vec![];
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let (opt, val) = match line.split_once(|c: char| c.is_whitespace() || c == '=') {
            Some((o, v)) => (o, v.trim_start_matches(|c: char| c.is_whitespace() || c == '=').trim()),
            None => (line, ""),
        };
        out.push(if opt.starts_with("--") { opt.to_string() } else { format!("--{opt}") });
        if !val.is_empty() {
            out.push(val.to_string());
        }
    }
    out
}

/// Parse start options: the saved ones first, then `words`, which win.
pub fn parse(words: &[String]) -> Result<Args> {
    let data = data_dir();
    let mut a = Args {
        listen: "127.0.0.1:8080".parse()?,
        browser: None,
        profile: data.join("profile"),
        display: Mode::Auto,
        cdp: None,
        client: None,
        quality: 70,
        video: true,
        download: true,
        token: None,
        worker: hp2p::DEFAULT_WORKER.into(),
        site: hp2p::DEFAULT_SITE.into(),
        pair: true,
        hp2p: true,
        pairs: data.join("pairs"),
        save: false,
    };
    apply(&mut a, &saved_options()?).with_context(|| format!("in the saved settings, {}", config_path().display()))?;
    apply(&mut a, words)?;
    Ok(a)
}

fn apply(a: &mut Args, words: &[String]) -> Result<()> {
    let mut it = words.iter();
    while let Some(arg) = it.next() {
        let mut val = || it.next().cloned().with_context(|| format!("{arg} needs a value, e.g. {arg} {}", example(arg)));
        match arg.as_str() {
            "--listen" => a.listen = val()?.parse().context("--listen takes an address like 127.0.0.1:8080")?,
            "--browser" => a.browser = Some(chrome::resolve(&val()?)?),
            "--profile" => a.profile = val()?.into(),
            "--headless" => a.display = Mode::Headless,
            "--display" => a.display = val()?.parse()?,
            "--cdp" => a.cdp = Some(val()?),
            "--client" => a.client = Some(val()?.into()),
            "--quality" => a.quality = val()?.parse::<u8>().context("--quality takes a number from 1 to 100")?.clamp(1, 100),
            "--token" => a.token = Some(val()?),
            "--no-video" => a.video = false,
            "--no-download" => a.download = false,
            "--worker" => a.worker = val()?,
            "--site" => a.site = val()?,
            "--no-pair" => a.pair = false,
            "--no-hp2p" => a.hp2p = false,
            "--pairs" => a.pairs = val()?.into(),
            "--save" => a.save = true,
            other => bail!("unknown option {other}. `rb-host help` lists the options."),
        }
    }
    Ok(())
}

fn example(opt: &str) -> &'static str {
    match opt {
        "--listen" => "0.0.0.0:8080",
        "--display" => "xvfb",
        "--browser" => "brave",
        "--quality" => "80",
        "--worker" | "--site" => "https://example.com",
        _ => "VALUE",
    }
}

fn random_token() -> String {
    use rand::RngCore;
    let mut b = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Wait for any signal that asks us to stop, so the browser and its display stop with us.
async fn stop_signal() -> &'static str {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
    let mut hup = signal(SignalKind::hangup()).expect("SIGHUP handler");
    let mut int = signal(SignalKind::interrupt()).expect("SIGINT handler");
    tokio::select! {
        _ = term.recv() => "SIGTERM",
        _ = hup.recv() => "SIGHUP",
        _ = int.recv() => "SIGINT",
    }
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "rb_host=info".into()))
        .with_writer(std::io::stderr)
        .init();
    let words: Vec<String> = std::env::args().skip(1).collect();
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let result = rt.block_on(dispatch(words));
    // The browser and its display have stopped by now; don't wait for stray tasks.
    rt.shutdown_timeout(std::time::Duration::from_secs(2));
    match result {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("rb-host: {e:#}");
            std::process::exit(1);
        }
    }
}

async fn dispatch(words: Vec<String>) -> Result<i32> {
    let (cmd, rest) = match words.first().map(String::as_str) {
        None => ("run", &words[..]),
        Some(w) if w.starts_with('-') && !matches!(w, "-h" | "--help" | "-V" | "--version") => ("run", &words[..]),
        Some(w) => (w, &words[1..]),
    };
    let none = rest.is_empty();
    match cmd {
        "-h" | "--help" | "help" => {
            print!("{HELP}");
            Ok(0)
        }
        _ if rest.iter().any(|w| w == "-h" || w == "--help") => {
            print!("{HELP}");
            Ok(0)
        }
        "-V" | "--version" | "version" => {
            println!("rb-host {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        // The old spelling of `unpair all`.
        "run" if rest.iter().any(|w| w == "--unpair") => commands::unpair(&parse(&[])?, "all"),
        "run" => run(parse(rest)?, rest).await.map(|()| 0),
        "pair" if none => commands::pair(&parse(&[])?),
        "status" if none => commands::status(&parse(&[])?),
        "devices" if none => commands::devices(&parse(&[])?),
        "unpair" if rest.len() == 1 => commands::unpair(&parse(&[])?, &rest[0]),
        "unpair" => bail!("say which device to forget: `rb-host unpair NAME` (names from `rb-host devices`), or `rb-host unpair all`"),
        "doctor" if none => commands::doctor(&parse(&[])?).await,
        "key" => commands::key(&parse(&[])?, rest).await,
        "group" => commands::group(&parse(&[])?, rest).await,
        "service" if rest.len() == 1 => commands::service(&rest[0]),
        "service" => bail!("use `rb-host service install`, `rb-host service remove` or `rb-host service status`"),
        "config" if none => commands::config(),
        "pair" | "status" | "devices" | "doctor" | "config" => {
            bail!("`rb-host {cmd}` takes no options. To change how the host starts, use `rb-host run --save OPTIONS`.")
        }
        other => bail!("unknown command `{other}`. `rb-host help` lists the commands."),
    }
}

async fn run(args: Args, given: &[String]) -> Result<()> {
    let state_path = state::default_path();
    if let Some(s) = state::running(&state_path) {
        bail!(
            "already running (process {}). `rb-host pair` pairs a device and `rb-host status` shows it.\n\
             To restart it: `systemctl --user restart rb-host` if it runs as a service, otherwise `kill {}` and start it again.",
            s.pid,
            s.pid
        );
    }
    if args.save {
        commands::save_options(given)?;
    }
    // The copy built into the binary, unless a folder is given; a build made before the
    // client was built has no whole copy, so it falls back to the checkout's folder.
    let client = match &args.client {
        Some(dir) => server::Client::Dir(dir.clone()),
        None if server::embedded_client_complete() => server::Client::Embedded,
        None => server::Client::Dir(PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../client/web"))),
    };
    if let server::Client::Dir(dir) = &client {
        if !dir.join("index.html").is_file() {
            warn!("no web client at {}; build it with scripts/build-client.sh", dir.display());
        }
    }
    // Take the port first, so a port in use fails before Chrome starts.
    let listener = tokio::net::TcpListener::bind(args.listen).await.map_err(|e| {
        anyhow::anyhow!(
            "can't listen on {}: {e}. If another program uses that port, choose another one: `rb-host --listen 127.0.0.1:8081 --save`",
            args.listen
        )
    })?;
    state::init(&state_path);
    if !args.hp2p {
        state::update(|s| s.pairing_off = true);
    }

    // Keep the browser (and its display) alive until we exit; dropping it stops them.
    let started = async {
        match &args.cdp {
            Some(url) => {
                let (cdp, events) = Cdp::connect(url).await?;
                Ok((None, cdp, events))
            }
            None => {
                let (r, cdp, events) = launch::launch(&launch::Launch {
                    browser: args.browser.clone(),
                    profile: args.profile.clone(),
                    display: args.display,
                    download: args.download,
                    width: 1280,
                    height: 800,
                })
                .await
                .context("the browser didn't start (`rb-host doctor` checks what it needs)")?;
                Ok::<_, anyhow::Error>((Some(r), cdp, events))
            }
        }
    }
    .await;
    let (running, cdp, events) = match started {
        Ok(x) => x,
        Err(e) => {
            state::stopped();
            return Err(e);
        }
    };
    let output = running.as_ref().and_then(|r| r.compositor());
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(256);
    let drive = driver::run(cdp, events, cmd_rx, driver::Options { jpeg_quality: args.quality, output, video: args.video });

    let token = args.token.clone().unwrap_or_else(random_token);
    let addr = listener.local_addr()?;
    if !addr.ip().is_loopback() {
        warn!("serving on {addr}, which other machines can reach. Traffic is not encrypted yet.");
    }
    let shown = if addr.ip().is_unspecified() { format!("127.0.0.1:{}", addr.port()) } else { addr.to_string() };
    let local = format!("http://{shown}/#t={token}");
    state::update(|s| s.local_url = Some(local.clone()));
    info!("on this machine, open {local}");
    let peer = {
        let cfg = hp2p::Config { worker: args.worker.clone(), site: args.site.clone(), dir: args.pairs.clone(), pair: args.pair };
        let cmds = cmd_tx.clone();
        let on = args.hp2p;
        async move {
            if on {
                hp2p::run(cfg, cmds).await
            } else {
                std::future::pending().await
            }
        }
    };
    let app = server::router(client, token, cmd_tx);
    let serve = axum::serve(listener, app);

    let result = tokio::select! {
        r = drive => r.context("browser driver stopped"),
        r = serve => r.context("server stopped"),
        r = peer => r.context("pairing stopped"),
        s = stop_signal() => {
            info!("{s}: stopping");
            Ok(())
        }
    };
    state::stopped();
    drop(running);
    result
}

#[cfg(test)]
mod tests {
    use super::words_of;

    #[test]
    fn saved_options_read_like_flags() {
        let w = words_of("# mine\nlisten 0.0.0.0:9000\n--no-video\nquality = 80\n\n  display=xvfb  \n");
        assert_eq!(w, ["--listen", "0.0.0.0:9000", "--no-video", "--quality", "80", "--display", "xvfb"]);
    }
}
