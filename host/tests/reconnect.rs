//! A paired device reconnects with no code after either end restarts.
//!
//! Needs an HP2P connection manager: run the hp2p Worker with `npm run dev` in its `worker`
//! folder and set RB_TEST_WORKER=http://127.0.0.1:8787 (CI does this). Without it the test
//! is skipped.
//!
//! The host side is `rb_host::hp2p::run`, as `rb-host` runs it, in a child process (this test
//! binary run again with RB_TEST_HOST_DIR set), so killing the child is a real restart. It
//! reports what the host sees as lines on stdout. The device side is a native HP2P client in
//! this process that opens a stream and says hello, as the web client does.
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use rb_host::driver::Cmd;
use rb_host::{hp2p, state};
use rb_proto::ToHost;
use tokio::sync::mpsc;

const WAIT: Duration = Duration::from_secs(45);
const MARK: &str = "RBTEST ";

/// The host, running in a child process.
struct Host {
    child: Child,
    lines: mpsc::UnboundedReceiver<String>,
}

impl Host {
    fn start(worker: &str, dir: &Path) -> Host {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["host_process", "--exact", "--nocapture", "--test-threads=1"])
            .env("RB_TEST_HOST_DIR", dir)
            .env("RB_TEST_WORKER", worker)
            .stdout(Stdio::piped())
            .spawn()
            .expect("start the host process");
        let out = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::unbounded_channel();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if let Some(rest) = line.strip_prefix(MARK) {
                    let _ = tx.send(rest.to_string());
                }
            }
        });
        Host { child, lines }
    }

    /// The rest of the next line from the host that starts with `what`.
    async fn next(&mut self, what: &str, wait: Duration) -> String {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let line = tokio::time::timeout_at(deadline, self.lines.recv())
                .await
                .unwrap_or_else(|_| panic!("the host said no {what} in time"))
                .expect("the host process ended");
            if let Some(rest) = line.strip_prefix(what) {
                return rest.trim().to_string();
            }
        }
    }

    /// Wait for the host to hand its driver a new viewer that says hello.
    async fn hello(&mut self) -> String {
        self.next("HELLO", WAIT).await
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        // Killed, as a crash or a reboot would stop it.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The host process: run the host and report what it sees. Does nothing in a normal run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_process() {
    let Ok(dir) = std::env::var("RB_TEST_HOST_DIR") else { return };
    let _ = tracing_subscriber::fmt().with_writer(std::io::stderr).with_env_filter(tracing_subscriber::EnvFilter::from_default_env()).try_init();
    let worker = std::env::var("RB_TEST_WORKER").unwrap();
    let (tx, mut rx) = mpsc::channel(64);
    let cfg = hp2p::Config { worker, site: "http://site.invalid".into(), dir: dir.into(), pair: true };
    tokio::spawn(async move {
        if let Err(e) = hp2p::run(cfg, tx).await {
            panic!("host stopped: {e:#}");
        }
    });
    // Report the pairing code and the devices the host is serving whenever they change.
    tokio::spawn(async move {
        let (mut code, mut devices) = (None, None);
        loop {
            let st = state::get();
            let c = st.pairing.map(|p| p.code);
            if c.is_some() && c != code {
                println!("{MARK}CODE {}", c.clone().unwrap());
                code = c;
            }
            let d: Vec<String> = st.devices.keys().cloned().collect();
            if Some(&d) != devices.as_ref() {
                println!("{MARK}DEVICES {}", d.join(","));
                devices = Some(d);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
    // Stand in for the driver: keep each viewer's channel open, as the driver does, and
    // report each hello.
    let mut viewers = Vec::new();
    while let Some(cmd) = rx.recv().await {
        match cmd {
            Cmd::Connect { id, tx } => viewers.push((id, tx)),
            Cmd::Msg { id, msg: ToHost::Hello { .. } } => println!("{MARK}HELLO {id}"),
            Cmd::Disconnect { id } => viewers.retain(|(v, _)| *v != id),
            _ => {}
        }
    }
}

type Streams = (iroh::endpoint::SendStream, iroh::endpoint::RecvStream);

/// Open the viewer's stream on a session and say hello on it.
async fn say_hello(s: &::hp2p::Session) -> anyhow::Result<Streams> {
    let (mut send, recv) = s.open().await?;
    let hello = ToHost::Hello { version: rb_proto::VERSION, width: 640, height: 480, scale: 1.0, video: false };
    send.write_all(&rb_proto::frame(&hello)).await?;
    Ok((send, recv))
}

async fn close(s: ::hp2p::Session) {
    s.conn.close(0u32.into(), b"restart");
    s.endpoint.close().await;
}

/// Come back with no code, as the web client does: reconnect, say hello, and start again
/// if the attempt fails or the host closes the session (it asks a device to retry when the
/// device's old session is still open). Returns once the host has the hello.
async fn come_back(record: &::hp2p::PairRecord, host: &mut Host) -> (::hp2p::Session, Streams, String) {
    let deadline = tokio::time::Instant::now() + WAIT;
    while tokio::time::Instant::now() < deadline {
        let s = match ::hp2p::reconnect(::hp2p::Options::new(""), record).await {
            Ok(s) => s,
            Err(e) => {
                eprintln!("device: couldn't reach the host: {e:#}");
                tokio::time::sleep(Duration::from_millis(500)).await;
                continue;
            }
        };
        let Ok(streams) = say_hello(&s).await else {
            close(s).await;
            continue;
        };
        let id = tokio::select! {
            id = host.hello() => Some(id),
            _ = s.conn.closed() => None,
        };
        match id {
            Some(id) => return (s, streams, id),
            None => {
                eprintln!("device: the host closed the session; reconnecting");
                close(s).await;
            }
        }
    }
    panic!("the device didn't get back to the host in time");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn device_reconnects_after_either_end_restarts() {
    if std::env::var("RB_TEST_HOST_DIR").is_ok() {
        return;
    }
    let _ = tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::from_default_env()).try_init();
    let Ok(worker) = std::env::var("RB_TEST_WORKER") else {
        eprintln!("skipped: set RB_TEST_WORKER to an HP2P Worker, e.g. http://127.0.0.1:8787 from `npm run dev`");
        return;
    };
    let dir = std::env::temp_dir().join(format!("rb-reconnect-{}", std::process::id()));
    let mut host = Host::start(&worker, &dir);

    // Pair with the code the host offers, as a new device does.
    let code = host.next("CODE", WAIT).await;
    let s = tokio::time::timeout(WAIT, ::hp2p::join(::hp2p::Options::new(worker.clone()), &code)).await.expect("pairing timed out").expect("pair");
    let record = s.pair_record();
    let _first_streams = say_hello(&s).await.expect("say hello");
    let first = host.hello().await;
    assert_eq!(hp2p::load(&dir).len(), 1, "the host saved the pairing");

    // 1. The device restarts (a page reload, a phone waking up): it comes back with no code.
    close(s).await;
    let (s, streams, second) = come_back(&record, &mut host).await;
    assert_ne!(first, second);

    // 2. The device comes back while its old session still looks open to the host.
    let (s2, streams2, third) = come_back(&record, &mut host).await;
    assert_ne!(second, third);
    drop((streams, streams2));
    close(s).await;
    close(s2).await;

    // 3. The host restarts: it reads the saved pairing and the device reconnects to it.
    drop(host);
    let mut host = Host::start(&worker, &dir);
    let (s, _streams, _) = come_back(&record, &mut host).await;

    // 4. Forgetting the device stops the host waiting for it.
    let short = hp2p::short_id(&hp2p::load(&dir).pop().expect("a saved pairing").1.peer);
    assert_eq!(hp2p::forget_all(&dir).unwrap(), 1);
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let d = host.next("DEVICES", Duration::from_secs(10)).await;
            if !d.split(',').any(|x| x == short) {
                return;
            }
        }
    })
    .await
    .expect("the host kept serving a device that was forgotten");

    close(s).await;
    drop(host);
    let _ = std::fs::remove_dir_all(&dir);
}
