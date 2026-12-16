//! Profiles: a browser for each, started when a tab is opened in it, and streaming at the same
//! time as the others. Stand-in browsers are started the way the real one is (over the DevTools
//! pipe), headless.
use std::path::{Path, PathBuf};
use std::time::Duration;

use rb_host::display::Mode;
use rb_host::driver::Cmd;
use rb_host::hub::{Config, Hub};
use rb_host::profiles::Profiles;
use rb_proto::{ToClient, ToHost};
use tokio::sync::mpsc;

/// A "browser" with one tab, at https://<its profile folder's name>.test/, that sends a
/// screencast frame when the screencast starts and after each ack.
const FAKE: &str = r#"#!/usr/bin/env python3
import json, os, sys, base64
r, w = os.fdopen(3, 'rb', 0), os.fdopen(4, 'wb', 0)
prof = [a.split("=", 1)[1] for a in sys.argv if a.startswith("--user-data-dir=")][0]
url = "https://%s.test/" % os.path.basename(prof)
n = 0
def send(m): w.write(json.dumps(m).encode() + b"\0")
buf = b""
while True:
    c = r.read(1)
    if not c: break
    if c != b"\0": buf += c; continue
    m = json.loads(buf); buf = b""
    meth, p, s = m["method"], m.get("params", {}), m.get("sessionId")
    res = {}
    if meth == "Browser.getVersion": res = {"product": "fake"}
    elif meth == "Target.getTargets": res = {"targetInfos": [{"type": "page", "targetId": "T-" + os.path.basename(prof), "url": url, "title": "t"}]}
    elif meth == "Target.attachToTarget": res = {"sessionId": "S" + p["targetId"]}
    elif meth == "Target.getTargetInfo": res = {"targetInfo": {"targetId": p["targetId"], "url": url, "title": "t"}}
    elif meth == "Page.getNavigationHistory": res = {"currentIndex": 0, "entries": [{"id": 1, "url": url}]}
    send({"id": m["id"], "result": res})
    if meth in ("Page.startScreencast", "Page.screencastFrameAck"):
        n += 1
        send({"method": "Page.screencastFrame", "sessionId": s, "params": {"sessionId": n,
              "data": base64.b64encode(b"jpeg").decode(), "metadata": {"deviceWidth": 800, "deviceHeight": 600}}})
"#;

fn fake_browser(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join("fake-chrome");
    std::fs::write(&p, FAKE).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

struct Viewer {
    rx: mpsc::Receiver<ToClient>,
}

impl Viewer {
    async fn connect(cmds: &mpsc::Sender<Cmd>, id: u64) -> Viewer {
        let (tx, rx) = mpsc::channel(64);
        cmds.send(Cmd::Connect { id, tx }).await.unwrap();
        Viewer { rx }
    }

    /// The next message that `f` picks, skipping others.
    async fn wait<T>(&mut self, what: &str, mut f: impl FnMut(&ToClient) -> Option<T>) -> T {
        let until = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let m = tokio::time::timeout_at(until, self.rx.recv()).await.unwrap_or_else(|_| panic!("timed out waiting for {what}")).expect("viewer closed");
            if let Some(t) = f(&m) {
                return t;
            }
        }
    }

    async fn frame(&mut self) -> u32 {
        self.wait("a frame", |m| match m {
            ToClient::Frame { seq, .. } => Some(*seq),
            _ => None,
        })
        .await
    }
}

fn msg(id: u64, msg: ToHost) -> Cmd {
    Cmd::Msg { id, msg }
}

fn hello() -> ToHost {
    ToHost::Hello { version: rb_proto::VERSION, width: 800, height: 600, scale: 1.0, video: false }
}

#[tokio::test]
async fn profiles_run_side_by_side() {
    let dir = std::env::temp_dir().join(format!("rb-hub-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = fake_browser(&dir);
    let cfg = Config {
        profiles: Profiles::in_memory(dir.join("profiles"), dir.join("default")),
        browser: Some(fake.clone()),
        display: Mode::Headless,
        download: false,
        cdp: None,
        quality: 70,
        video: false,
        width: 800,
        height: 600,
    };
    let hub = Hub::start(cfg).await.unwrap();
    let (cmds, rx) = mpsc::channel(64);
    tokio::spawn(hub.run(rx));

    // A client hears that the host knows profiles as soon as it connects.
    let mut a = Viewer::connect(&cmds, 1).await;
    let b = a.wait("the profiles", |m| if let ToClient::Browsers(b) = m { Some(b.clone()) } else { None }).await;
    assert_eq!(b.default, "Default");
    assert_eq!(b.profiles.len(), 1);
    assert!(b.profiles[0].running);
    // Its tabs, once its driver has looked.
    let tabs = loop {
        cmds.send(msg(1, ToHost::Browsers)).await.unwrap();
        let b = a.wait("the profiles", |m| if let ToClient::Browsers(b) = m { Some(b.clone()) } else { None }).await;
        if !b.tabs.is_empty() {
            break b.tabs;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(tabs[0].url, "https://default.test/");

    // A new profile, in another browser (here the same stand-in, by its path).
    cmds.send(msg(1, ToHost::NewProfile { name: "Work".into(), browser: fake.to_string_lossy().into() })).await.unwrap();
    a.wait("the new profile", |m| matches!(m, ToClient::Browsers(b) if b.profiles.len() == 2).then_some(())).await;

    // A shows the default profile's tab.
    cmds.send(msg(1, ToHost::Open { profile: None, id: None, url: None, visible: true })).await.unwrap();
    cmds.send(msg(1, hello())).await.unwrap();
    a.wait("bound to Default", |m| matches!(m, ToClient::Bound { profile: Some(p), .. } if p == "Default").then_some(())).await;
    let seq_a = a.frame().await;

    // B opens a tab in Work: its browser starts, and both stream at once.
    let mut b = Viewer::connect(&cmds, 2).await;
    cmds.send(msg(2, ToHost::Open { profile: Some("work".into()), id: None, url: None, visible: true })).await.unwrap();
    cmds.send(msg(2, hello())).await.unwrap();
    b.wait("the browser starting", |m| matches!(m, ToClient::Status { message } if message.contains("Starting")).then_some(())).await;
    b.wait("bound to Work", |m| matches!(m, ToClient::Bound { profile: Some(p), default } if p == "Work" && default == "Default").then_some(())).await;
    let work_tab = b.wait("Work's tab", |m| if let ToClient::Tab { id, url, .. } = m { Some((id.clone(), url.clone())) } else { None }).await;
    assert_eq!(work_tab.1, "https://work.test/");
    let seq_b = b.frame().await;
    cmds.send(msg(1, ToHost::FrameAck { seq: seq_a })).await.unwrap();
    cmds.send(msg(2, ToHost::FrameAck { seq: seq_b })).await.unwrap();
    a.frame().await;
    b.frame().await;

    // Both browsers' tabs are listed.
    cmds.send(msg(2, ToHost::Browsers)).await.unwrap();
    let list = b.wait("the list", |m| if let ToClient::Browsers(b) = m { Some(b.clone()) } else { None }).await;
    assert!(list.profiles.iter().all(|p| p.running));
    let mut urls: Vec<_> = list.tabs.iter().map(|t| (t.profile.clone(), t.url.clone(), t.shown)).collect();
    urls.sort();
    assert_eq!(urls, [("Default".into(), "https://default.test/".into(), true), ("Work".into(), "https://work.test/".into(), true)]);

    // A client that predates profiles, with a tab id from Work, is found in Work.
    let mut c = Viewer::connect(&cmds, 3).await;
    cmds.send(msg(3, ToHost::Tab { id: Some(work_tab.0.clone()), url: None, visible: false })).await.unwrap();
    c.wait("bound to Work", |m| matches!(m, ToClient::Bound { profile: Some(p), .. } if p == "Work").then_some(())).await;
    cmds.send(Cmd::Disconnect { id: 3 }).await.unwrap();

    // A moves to Work: Work's browser now shows A, and B is told it is in the background.
    cmds.send(msg(1, ToHost::Open { profile: Some("Work".into()), id: None, url: None, visible: true })).await.unwrap();
    a.wait("bound to Work", |m| matches!(m, ToClient::Bound { profile: Some(p), .. } if p == "Work").then_some(())).await;
    a.frame().await;
    b.wait("idle", |m| matches!(m, ToClient::Idle).then_some(())).await;

    // Make Work the default, then quit it: its viewers go back to the start page.
    cmds.send(msg(2, ToHost::SetDefault { profile: "Work".into() })).await.unwrap();
    b.wait("the new default", |m| matches!(m, ToClient::Browsers(l) if l.default == "Work").then_some(())).await;
    cmds.send(msg(2, ToHost::Quit { profile: "Work".into() })).await.unwrap();
    a.wait("unbound", |m| matches!(m, ToClient::Bound { profile: None, .. }).then_some(())).await;
    b.wait("unbound", |m| matches!(m, ToClient::Bound { profile: None, .. }).then_some(())).await;
    let list = b.wait("the list", |m| if let ToClient::Browsers(b) = m { Some(b.clone()) } else { None }).await;
    assert!(!list.profiles.iter().find(|p| p.name == "Work").unwrap().running);

    // A profile that does not exist.
    cmds.send(msg(2, ToHost::Open { profile: Some("Nope".into()), id: None, url: None, visible: true })).await.unwrap();
    b.wait("an error", |m| matches!(m, ToClient::Error { message } if message.contains("no profile called Nope")).then_some(())).await;

    drop(cmds);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let _ = std::fs::remove_dir_all(&dir);
}
