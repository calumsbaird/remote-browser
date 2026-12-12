use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use rb_host::{cdp::Cdp, display::Mode, driver, hp2p, launch, server};
use tracing::{info, warn};

const HELP: &str = "\
rb-host: run a browser on this machine and use it from a web page.

USAGE: rb-host [OPTIONS]

OPTIONS:
  --listen ADDR      Address to serve on [default: 127.0.0.1:8080]
  --browser PATH     Chrome or Chromium to run [default: the one installed, else
                     Chrome for Testing, downloaded into ~/.cache/remote-browser]
  --no-download      Never download Chrome; fail if none is installed
  --profile DIR      Browser profile folder [default: ~/.local/share/remote-browser/profile]
  --display MODE     Where the browser draws: auto, wayland, xvfb or headless [default: auto]
                     auto picks the built-in Wayland display, then Xvfb, then headless
  --headless         Same as --display headless
  --cdp URL          Use a browser that is already running (its ws://... DevTools URL)
  --client DIR       Web client folder [default: the client/web folder next to the host]
  --quality N        JPEG quality, 1-100 [default: 70]
  --no-video         Send JPEG frames even where H.264 video of the display is possible
  --token TOKEN      Access token for viewers [default: random]
  -h, --help         Show this help

PAIRING (HP2P: reach this host from any device, peer to peer):
  --worker URL       HP2P connection manager [default: https://hp2p.csbaird.com]
  --site URL         Web client that pairing links open [default: https://browser.csbaird.com]
  --no-pair          Show no pairing code; only devices paired earlier can connect
  --no-hp2p          Local port only: no pairing, no peer to peer sessions
  --pairs DIR        Where pairings are kept [default: ~/.local/share/remote-browser/pairs]
  --unpair           Forget every paired device, then exit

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

struct Args {
    listen: SocketAddr,
    browser: Option<PathBuf>,
    profile: PathBuf,
    display: Mode,
    cdp: Option<String>,
    client: PathBuf,
    quality: u8,
    video: bool,
    download: bool,
    token: Option<String>,
    worker: String,
    site: String,
    pair: bool,
    hp2p: bool,
    pairs: PathBuf,
    unpair: bool,
}

fn parse() -> Result<Args> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| ".".into());
    let data = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".local/share"));
    let mut a = Args {
        listen: "127.0.0.1:8080".parse()?,
        browser: None,
        profile: data.join("remote-browser/profile"),
        display: Mode::Auto,
        cdp: None,
        client: PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../client/web")),
        quality: 70,
        video: true,
        download: true,
        token: None,
        worker: hp2p::DEFAULT_WORKER.into(),
        site: hp2p::DEFAULT_SITE.into(),
        pair: true,
        hp2p: true,
        pairs: data.join("remote-browser/pairs"),
        unpair: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut val = || it.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--listen" => a.listen = val()?.parse().context("--listen")?,
            "--browser" => a.browser = Some(val()?.into()),
            "--profile" => a.profile = val()?.into(),
            "--headless" => a.display = Mode::Headless,
            "--display" => a.display = val()?.parse()?,
            "--cdp" => a.cdp = Some(val()?),
            "--client" => a.client = val()?.into(),
            "--quality" => a.quality = val()?.parse::<u8>().context("--quality")?.clamp(1, 100),
            "--token" => a.token = Some(val()?),
            "--no-video" => a.video = false,
            "--no-download" => a.download = false,
            "--worker" => a.worker = val()?,
            "--site" => a.site = val()?,
            "--no-pair" => a.pair = false,
            "--no-hp2p" => a.hp2p = false,
            "--pairs" => a.pairs = val()?.into(),
            "--unpair" => a.unpair = true,
            "-h" | "--help" => {
                print!("{HELP}");
                std::process::exit(0);
            }
            other => bail!("unknown option {other}\n\n{HELP}"),
        }
    }
    Ok(a)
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

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "rb_host=info".into()))
        .init();
    let args = parse()?;
    if args.unpair {
        let n = hp2p::forget_all(&args.pairs)?;
        println!("Forgot {n} paired device(s).");
        return Ok(());
    }
    if !args.client.join("index.html").is_file() {
        warn!("no web client at {}; build it with scripts/build-client.sh", args.client.display());
    }

    // Keep the browser (and its display) alive until we exit; dropping it stops them.
    let (running, cdp, events) = match &args.cdp {
        Some(url) => {
            let (cdp, events) = Cdp::connect(url).await?;
            (None, cdp, events)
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
            .await?;
            (Some(r), cdp, events)
        }
    };
    let output = running.as_ref().and_then(|r| r.compositor());
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(256);
    let drive = driver::run(cdp, events, cmd_rx, driver::Options { jpeg_quality: args.quality, output, video: args.video });

    let token = args.token.clone().unwrap_or_else(random_token);
    let listener = tokio::net::TcpListener::bind(args.listen).await.with_context(|| format!("listening on {}", args.listen))?;
    let addr = listener.local_addr()?;
    if !addr.ip().is_loopback() {
        warn!("serving on {addr}, which other machines can reach. Traffic is not encrypted yet.");
    }
    let shown = if addr.ip().is_unspecified() { format!("127.0.0.1:{}", addr.port()) } else { addr.to_string() };
    info!("open http://{shown}/#t={token}");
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
    let app = server::router(args.client.clone(), token, cmd_tx);
    let serve = axum::serve(listener, app);

    tokio::select! {
        r = drive => r.context("browser driver stopped")?,
        r = serve => r.context("server stopped")?,
        r = peer => r.context("pairing stopped")?,
        s = stop_signal() => info!("{s}: stopping"),
    }
    drop(running);
    Ok(())
}
