use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use rb_host::{cdp::Cdp, display::Mode, driver, launch, server};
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
                     auto picks a private Wayland display on the GPU, then Xvfb,
                     then Wayland in software, then headless
  --headless         Same as --display headless
  --cdp URL          Use a browser that is already running (its ws://... DevTools URL)
  --client DIR       Web client folder [default: the client/web folder next to the host]
  --quality N        JPEG quality, 1-100 [default: 70]
  --no-video         Send JPEG frames even where H.264 video of the display is possible
  --token TOKEN      Access token for viewers [default: random]
  -h, --help         Show this help

NEEDS:
  sway for a Wayland display (with a GPU under /dev/dri for hardware rendering),
  or Xvfb for an X display. Either keeps the browser off your desktop.
  wf-recorder to stream the Wayland display as H.264 video (VAAPI on a GPU,
  otherwise x264). Without it, or on Xvfb, the page is sent as JPEG frames.

ENVIRONMENT:
  RB_NO_SANDBOX=1    Pass --no-sandbox to the browser (only where the sandbox cannot run)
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
    let app = server::router(args.client.clone(), token, cmd_tx);
    let serve = axum::serve(listener, app);

    tokio::select! {
        r = drive => r.context("browser driver stopped")?,
        r = serve => r.context("server stopped")?,
        s = stop_signal() => info!("{s}: stopping"),
    }
    drop(running);
    Ok(())
}
