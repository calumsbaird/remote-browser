//! Starts a stand-in browser the way the real one is started: on each display this machine
//! can offer, over the DevTools pipe, then stops it and checks nothing is left running.
use std::path::PathBuf;
use std::time::Duration;

use rb_host::display::{find_on_path, Mode};
use rb_host::launch::{launch, Launch};
use serde_json::json;

/// A "browser" that answers every DevTools command on fd 3/4 with what it was started with.
const FAKE: &str = r#"#!/usr/bin/env python3
import json, os, sys
r, w = os.fdopen(3, 'rb', 0), os.fdopen(4, 'wb', 0)
info = {"args": sys.argv[1:], "session": os.environ.get("XDG_SESSION_TYPE"),
        "display": os.environ.get("DISPLAY"), "wayland": os.environ.get("WAYLAND_DISPLAY"),
        "pgid_is_own": os.getpgid(0) == os.getpid()}
buf = b""
while True:
    c = r.read(1)
    if not c: break
    if c != b"\0": buf += c; continue
    m = json.loads(buf); buf = b""
    w.write(json.dumps({"id": m["id"], "result": {"product": json.dumps(info)}}).encode() + b"\0")
"#;

fn fake_browser(dir: &std::path::Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join("fake-chrome");
    std::fs::write(&p, FAKE).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

fn alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).map(|s| !s.contains(") Z ")).unwrap_or(false)
}

async fn run(mode: Mode) -> serde_json::Value {
    let dir = std::env::temp_dir().join(format!("rb-launch-{mode:?}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (running, cdp, _ev) = launch(&Launch {
        browser: Some(fake_browser(&dir)),
        profile: dir.join("profile"),
        display: mode,
        download: false,
        width: 800,
        height: 600,
    })
    .await
    .unwrap();
    let v = cdp.call("Browser.getVersion", json!({}), None).await.unwrap();
    let info: serde_json::Value = serde_json::from_str(v["product"].as_str().unwrap()).unwrap();
    if let Some(c) = running.compositor() {
        c.set_size(640, 480, 1.5).await.unwrap();
    }
    let pids = running.pids();
    assert!(pids.iter().all(|&p| alive(p)));
    drop(running);
    for p in &pids {
        assert!(!alive(*p), "process {p} still running after stop");
    }
    std::fs::remove_dir_all(&dir).unwrap();
    info
}

fn has(info: &serde_json::Value, arg: &str) -> bool {
    info["args"].as_array().unwrap().iter().any(|a| a == arg)
}

#[tokio::test]
async fn headless() {
    let i = run(Mode::Headless).await;
    assert!(has(&i, "--headless=new") && has(&i, "--remote-debugging-pipe"));
    assert!(has(&i, "--disable-blink-features=AutomationControlled"));
    assert_eq!(i["pgid_is_own"], true);
}

#[tokio::test]
async fn xvfb() {
    if find_on_path("Xvfb").is_none() {
        eprintln!("skipped: no Xvfb");
        return;
    }
    let i = run(Mode::Xvfb).await;
    assert!(has(&i, "--ozone-platform=x11"));
    assert_eq!(i["session"], "x11");
    assert!(i["wayland"].is_null() && i["display"].as_str().unwrap().starts_with(':'));
}

#[tokio::test]
async fn wayland() {
    if find_on_path("sway").is_none() {
        eprintln!("skipped: no sway");
        return;
    }
    let i = run(Mode::Wayland).await;
    assert!(has(&i, "--ozone-platform=wayland"));
    assert_eq!(i["session"], "wayland");
    assert!(i["display"].is_null() && i["wayland"].as_str().unwrap().starts_with("wayland-"));
}

#[tokio::test]
async fn browser_that_dies_is_reported() {
    let dir = std::env::temp_dir().join(format!("rb-launch-dies-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let l = Launch { browser: Some("/bin/false".into()), profile: dir.join("p"), display: Mode::Headless, download: false, width: 800, height: 600 };
    let err = tokio::time::timeout(Duration::from_secs(10), launch(&l)).await.unwrap().err().unwrap();
    assert!(format!("{err:#}").contains("exited early"), "{err:#}");
    std::fs::remove_dir_all(&dir).unwrap();
}
