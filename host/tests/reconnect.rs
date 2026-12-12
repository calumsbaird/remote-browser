//! A paired device reconnects with no code after either end restarts.
//!
//! Needs an HP2P connection manager: run the hp2p Worker with `npm run dev` in its `worker`
//! folder and set RB_TEST_WORKER=http://127.0.0.1:8787 (CI does this). Without it the test
//! is skipped.
//!
//! The host side is `rb_host::hp2p::run`, as `rb-host` runs it, on a runtime of its own, so
//! dropping that runtime stops it the way a restart would. The device side is a native HP2P
//! client that opens a stream and says hello, as the web client does.
use std::time::Duration;

use rb_host::driver::Cmd;
use rb_host::{hp2p, state};
use rb_proto::ToHost;
use tokio::sync::mpsc;

const WAIT: Duration = Duration::from_secs(45);

struct Host {
    rt: Option<tokio::runtime::Runtime>,
}

impl Host {
    fn start(worker: &str, dir: &std::path::Path, cmds: mpsc::Sender<Cmd>) -> Host {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let cfg = hp2p::Config { worker: worker.into(), site: "http://site.invalid".into(), dir: dir.into(), pair: true };
        rt.spawn(async move {
            if let Err(e) = hp2p::run(cfg, cmds).await {
                panic!("host stopped: {e:#}");
            }
        });
        Host { rt: Some(rt) }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        // Stops every task the host started, as the process ending would.
        self.rt.take().unwrap().shutdown_background();
    }
}

/// Wait for the host to hand the driver a new viewer that says hello.
async fn hello(rx: &mut mpsc::Receiver<Cmd>) -> u64 {
    let deadline = tokio::time::Instant::now() + WAIT;
    let mut connected = None;
    loop {
        let cmd = tokio::time::timeout_at(deadline, rx.recv()).await.expect("no viewer reached the host in time").expect("host gone");
        match cmd {
            Cmd::Connect { id, .. } => connected = Some(id),
            Cmd::Msg { id, msg: ToHost::Hello { .. } } if Some(id) == connected => return id,
            _ => {}
        }
    }
}

/// Open the viewer's stream on a session and say hello on it.
async fn say_hello(s: &::hp2p::Session) -> (iroh::endpoint::SendStream, iroh::endpoint::RecvStream) {
    let (mut send, recv) = s.open().await.expect("open a stream");
    let hello = ToHost::Hello { version: rb_proto::VERSION, width: 640, height: 480, scale: 1.0, video: false };
    send.write_all(&rb_proto::frame(&hello)).await.expect("send hello");
    (send, recv)
}

async fn close(s: ::hp2p::Session) {
    s.conn.close(0u32.into(), b"restart");
    s.endpoint.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn device_reconnects_after_either_end_restarts() {
    let _ = tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::from_default_env()).try_init();
    let Ok(worker) = std::env::var("RB_TEST_WORKER") else {
        eprintln!("skipped: set RB_TEST_WORKER to an HP2P Worker, e.g. http://127.0.0.1:8787 from `npm run dev`");
        return;
    };
    let dir = std::env::temp_dir().join(format!("rb-reconnect-{}", std::process::id()));
    let (tx, mut rx) = mpsc::channel(64);
    let host = Host::start(&worker, &dir, tx.clone());

    // Pair with the code the host offers, as a new device does.
    let code = tokio::time::timeout(WAIT, async {
        loop {
            if let Some(p) = state::get().pairing {
                return p.code;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the host offered no pairing code");
    let s = tokio::time::timeout(WAIT, ::hp2p::join(::hp2p::Options::new(worker.clone()), &code)).await.expect("pairing timed out").expect("pair");
    let record = s.pair_record();
    let _streams = say_hello(&s).await;
    let first = hello(&mut rx).await;
    assert_eq!(hp2p::load(&dir).len(), 1, "the host saved the pairing");

    // 1. The device restarts (a page reload, a phone waking up): it comes back with no code.
    close(s).await;
    let s = tokio::time::timeout(WAIT, ::hp2p::reconnect(::hp2p::Options::new(""), &record)).await.expect("reconnect timed out").expect("reconnect");
    let _streams = say_hello(&s).await;
    let second = hello(&mut rx).await;
    assert_ne!(first, second);

    // 2. The device comes back while its old session still looks open to the host.
    let s2 = tokio::time::timeout(WAIT, ::hp2p::reconnect(::hp2p::Options::new(""), &record)).await.expect("reconnect timed out").expect("reconnect");
    let _streams2 = say_hello(&s2).await;
    let third = hello(&mut rx).await;
    assert_ne!(second, third);
    drop(_streams);
    close(s).await;

    // 3. The host restarts: it reads the saved pairing and the device reconnects to it.
    drop(host);
    close(s2).await;
    let host = Host::start(&worker, &dir, tx.clone());
    let s = tokio::time::timeout(WAIT, ::hp2p::reconnect(::hp2p::Options::new(""), &record)).await.expect("reconnect timed out").expect("reconnect");
    let _streams = say_hello(&s).await;
    hello(&mut rx).await;

    // 4. Forgetting the device stops the host waiting for it.
    let short = hp2p::short_id(&record_peer_of_host(&dir));
    assert_eq!(hp2p::forget_all(&dir).unwrap(), 1);
    tokio::time::timeout(Duration::from_secs(10), async {
        while state::get().devices.contains_key(&short) {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("the host kept serving a device that was forgotten");

    close(s).await;
    drop(host);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The device's id as the host knows it.
fn record_peer_of_host(dir: &std::path::Path) -> String {
    hp2p::load(dir).pop().expect("a saved pairing").1.peer
}
