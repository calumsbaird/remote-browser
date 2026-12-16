//! Page mirroring through the driver, with a mock browser standing in for Chrome's
//! DevTools and for the capture script inside the page.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use futures::{SinkExt, StreamExt};
use rb_host::driver::{self, Cmd};
use rb_host::cdp::Cdp;
use rb_proto::mirror::{Mirror, MNode, Op};
use rb_proto::{Button, Mouse, MouseKind, ToClient, ToHost};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

type Log = Arc<Mutex<Vec<Value>>>;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nrest";

fn snapshot(text: &str) -> Value {
    json!({ "snapshot": { "url": "https://example.com/", "root": { "Element": { "id": 1, "tag": "html", "ns": "Html", "attrs": [], "shadow": null,
        "children": [{ "Element": { "id": 2, "tag": "body", "ns": "Html", "attrs": [], "shadow": null, "children": [{ "Text": { "id": 3, "text": text } }] } }] } } },
        "ops": [{ "Scroll": { "id": 0, "x": 0, "y": 0 } }] })
}

async fn mock_browser(log: Log) -> String {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        let (tcp, _) = l.accept().await.unwrap();
        let ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let (mut tx, mut rx) = ws.split();
        let mut nexts = 0;
        let mut world = 0;
        while let Some(Ok(Message::Text(t))) = rx.next().await {
            let v: Value = serde_json::from_str(&t).unwrap();
            log.lock().unwrap().push(v.clone());
            let id = v["id"].clone();
            let method = v["method"].as_str().unwrap().to_string();
            let expr = v["params"]["expression"].as_str().unwrap_or_default().to_string();
            let result = match method.as_str() {
                "Target.getTargets" => json!({ "targetInfos": [{ "type": "page", "targetId": "T1", "url": "https://example.com/", "title": "Example" }] }),
                "Target.attachToTarget" => json!({ "sessionId": "S1" }),
                "Target.getTargetInfo" => json!({ "targetInfo": { "targetId": "T1", "url": "https://example.com/", "title": "Example" } }),
                "Page.getFrameTree" => json!({ "frameTree": { "frame": { "id": "F1" } } }),
                "Page.createIsolatedWorld" => {
                    world += 1;
                    json!({ "executionContextId": 100 + world })
                }
                "Page.getResourceContent" if v["params"]["url"] == "https://example.com/a.png" => {
                    json!({ "content": base64::engine::general_purpose::STANDARD.encode(PNG), "base64Encoded": true })
                }
                "Page.getResourceContent" => {
                    tx.send(Message::text(json!({ "id": id, "error": { "message": "No resource with given URL found" } }).to_string())).await.unwrap();
                    continue;
                }
                "Runtime.evaluate" if expr == "globalThis.__rbMirror.next()" => {
                    nexts += 1;
                    match nexts {
                        1 => json!({ "result": { "type": "object", "value": snapshot("first") } }),
                        2 => json!({ "result": { "type": "object", "value": { "snapshot": null, "ops": [{ "Text": { "id": 3, "text": "changed" } }] } } }),
                        // Then the page is quiet: no reply until it navigates.
                        4 => json!({ "result": { "type": "object", "value": snapshot("second page") } }),
                        _ => continue,
                    }
                }
                "Runtime.evaluate" if expr.starts_with("__rbMirror.rect(") => json!({ "result": { "type": "object", "value": { "x": 10.0, "y": 20.0, "w": 100.0, "h": 50.0 } } }),
                "Runtime.evaluate" => json!({ "result": { "type": "undefined" } }),
                _ => json!({}),
            };
            tx.send(Message::text(json!({ "id": id, "result": result }).to_string())).await.unwrap();
            if method == "Page.navigate" {
                let ev = json!({ "method": "Page.frameNavigated", "sessionId": "S1", "params": { "frame": { "id": "F1", "url": "https://example.com/2" } } });
                tx.send(Message::text(ev.to_string())).await.unwrap();
            }
        }
    });
    format!("ws://{addr}/devtools/browser/mock")
}

fn calls(log: &Log, method: &str) -> Vec<Value> {
    log.lock().unwrap().iter().filter(|v| v["method"] == method).cloned().collect()
}

/// The next mirror message, skipping frames and page info.
async fn next_mirror(rx: &mut mpsc::Receiver<ToClient>) -> Mirror {
    loop {
        match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.expect("timed out waiting for the host").unwrap() {
            ToClient::Mirror(m) => return m,
            _ => continue,
        }
    }
}

#[tokio::test]
async fn mirrors_the_page_and_maps_input_back() {
    let log: Log = Default::default();
    let url = mock_browser(log.clone()).await;
    let (cdp, events) = Cdp::connect(&url).await.unwrap();
    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    tokio::spawn(driver::run(cdp, events, cmd_rx, driver::Options { jpeg_quality: 70, output: None, video: false, listing: None }));
    let (tx, mut rx) = mpsc::channel(64);
    cmd_tx.send(Cmd::Connect { id: 1, tx }).await.unwrap();
    let msg = |msg| Cmd::Msg { id: 1, msg };
    // A viewer gets the pictures, and the mirror, once it says hello.
    cmd_tx.send(msg(ToHost::Hello { version: rb_proto::VERSION, width: 800, height: 600, scale: 1.0, video: false })).await.unwrap();

    // Nothing is captured until the viewer asks.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(calls(&log, "Page.createIsolatedWorld").is_empty());

    cmd_tx.send(msg(ToHost::Mirror { on: true })).await.unwrap();
    let m = next_mirror(&mut rx).await;
    let Mirror::Snapshot { doc, url, root } = m else { panic!("expected a snapshot, got {m:?}") };
    assert_eq!((doc, url.as_str()), (1, "https://example.com/"));
    assert!(matches!(root, MNode::Element { ref tag, .. } if tag == "html"));
    assert!(matches!(next_mirror(&mut rx).await, Mirror::Ops { doc: 1, ref ops } if matches!(ops[0], Op::Scroll { .. })));
    assert!(matches!(next_mirror(&mut rx).await, Mirror::Ops { doc: 1, ref ops } if matches!(&ops[0], Op::Text { id: 3, text } if text == "changed")));

    // The script went into an isolated world of the main frame, without Runtime.enable.
    let world = &calls(&log, "Page.createIsolatedWorld")[0];
    assert_eq!((world["params"]["frameId"].as_str(), world["sessionId"].as_str()), (Some("F1"), Some("S1")));
    let first_eval = &calls(&log, "Runtime.evaluate")[0]["params"];
    assert!(first_eval["expression"].as_str().unwrap().contains("isolated world"));
    assert_eq!(first_eval["contextId"], 101);
    assert!(calls(&log, "Runtime.enable").is_empty());
    assert!(calls(&log, "Runtime.addBinding").is_empty());

    // A click on a mirrored node lands at the same spot of that node on the real page.
    let down = Mouse { kind: MouseKind::Down, x: 0.0, y: 0.0, button: Button::Left, buttons: 1, clicks: 1, mods: 0, dx: 0.0, dy: 0.0 };
    cmd_tx.send(msg(ToHost::MirrorMouse { node: 3, ox: 5.0, oy: 7.0, mouse: down.clone() })).await.unwrap();
    // An offset outside the node (a slightly different layout on the viewer) is kept inside it.
    cmd_tx.send(msg(ToHost::MirrorMouse { node: 3, ox: 500.0, oy: -3.0, mouse: down })).await.unwrap();
    cmd_tx.send(msg(ToHost::MirrorScroll { node: 0, x: 0.0, y: 240.0 })).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let clicks = calls(&log, "Input.dispatchMouseEvent");
    let at = |i: usize| (clicks[i]["params"]["x"].as_f64().unwrap(), clicks[i]["params"]["y"].as_f64().unwrap());
    assert_eq!(at(0), (15.0, 27.0));
    assert_eq!(at(1), (109.0, 20.0));
    assert_eq!(clicks[0]["params"]["type"], "mousePressed");
    assert!(calls(&log, "Runtime.evaluate").iter().any(|c| c["params"]["expression"] == "__rbMirror.scrollTo(0, 0, 240)"));

    // Resources come from what the page loaded, never from a new fetch.
    cmd_tx.send(msg(ToHost::MirrorFetch { url: "https://example.com/a.png".into() })).await.unwrap();
    assert_eq!(
        next_mirror(&mut rx).await,
        Mirror::Resource { url: "https://example.com/a.png".into(), mime: "image/png".into(), bytes: PNG.to_vec() }
    );
    cmd_tx.send(msg(ToHost::MirrorFetch { url: "https://example.com/nope.png".into() })).await.unwrap();
    assert_eq!(next_mirror(&mut rx).await, Mirror::Missing { url: "https://example.com/nope.png".into() });
    cmd_tx.send(msg(ToHost::MirrorFetch { url: "file:///etc/passwd".into() })).await.unwrap();
    assert_eq!(next_mirror(&mut rx).await, Mirror::Missing { url: "file:///etc/passwd".into() });

    // A new document: capture starts again in a new world, and the viewer gets a new snapshot.
    cmd_tx.send(msg(ToHost::Navigate { url: "example.com/2".into() })).await.unwrap();
    loop {
        if let Mirror::Snapshot { doc, root, .. } = next_mirror(&mut rx).await {
            assert_eq!(doc, 2);
            assert!(format!("{root:?}").contains("second page"));
            break;
        }
    }
    assert_eq!(calls(&log, "Page.createIsolatedWorld").len(), 2);

    // Turning it off stops the script in the page.
    cmd_tx.send(msg(ToHost::Mirror { on: false })).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(calls(&log, "Runtime.evaluate").iter().any(|c| c["params"]["expression"].as_str().unwrap().contains("__rbMirror.stop()")));
}
