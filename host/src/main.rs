use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use rb_host::{cdp::Cdp, driver, launch, server};
use tracing::{info, warn};

const HELP: &str = "\
rb-host: run a browser on this machine and use it from a web page.

USAGE: rb-host [OPTIONS]

OPTIONS:
  --listen ADDR      Address to serve on [default: 127.0.0.1:8080]
  --browser PATH     Chrome or Chromium to run [default: first found on PATH]
  --profile DIR      Browser profile folder [default: ~/.local/share/remote-browser/profile]
  --headless         Run the browser headless instead of on its own display
  --cdp URL          Use a browser that is already running (its ws://... DevTools URL)
  --client DIR       Web client folder [default: the client/web folder next to the host]
  --quality N        JPEG quality, 1-100 [default: 70]
  --token TOKEN      Access token for viewers [default: random]
  -h, --help         Show this help

ENVIRONMENT:
  RB_NO_SANDBOX=1    Pass --no-sandbox to the browser (only where the sandbox cannot run)
  RUST_LOG           Log level, e.g. rb_host=debug
";

struct Args {
    listen: SocketAddr,
    browser: Option<PathBuf>,
    profile: PathBuf,
    headless: bool,
    cdp: Option<String>,
    client: PathBuf,
    quality: u8,
    token: Option<String>,
}

fn parse() -> Result<Args> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| ".".into());
    let data = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".local/share"));
    let mut a = Args {
        listen: "127.0.0.1:8080".parse()?,
        browser: None,
        profile: data.join("remote-browser/profile"),
        headless: false,
        cdp: None,
        client: PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../client/web")),
        quality: 70,
        token: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut val = || it.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--listen" => a.listen = val()?.parse().context("--listen")?,
            "--browser" => a.browser = Some(val()?.into()),
            "--profile" => a.profile = val()?.into(),
            "--headless" => a.headless = true,
            "--cdp" => a.cdp = Some(val()?),
            "--client" => a.client = val()?.into(),
            "--quality" => a.quality = val()?.parse::<u8>().context("--quality")?.clamp(1, 100),
            "--token" => a.token = Some(val()?),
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

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "rb_host=info".into()))
        .init();
    let args = parse()?;
    if !args.client.join("index.html").is_file() {
        warn!("no web client at {}; build it with scripts/build-client.sh", args.client.display());
    }

    // Keep the browser (and its display) alive until we exit.
    let (devtools, _running) = match &args.cdp {
        Some(url) => (url.clone(), None),
        None => {
            let r = launch::launch(&launch::Launch {
                browser: args.browser.clone(),
                profile: args.profile.clone(),
                headless: args.headless,
                width: 1920,
                height: 1080,
            })
            .await?;
            (r.devtools_url.clone(), Some(r))
        }
    };
    let (cdp, events) = Cdp::connect(&devtools).await?;
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(256);
    let drive = driver::run(cdp, events, cmd_rx, driver::Options { jpeg_quality: args.quality });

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
        _ = tokio::signal::ctrl_c() => info!("stopping"),
    }
    Ok(())
}
