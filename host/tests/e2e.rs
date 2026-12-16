//! End to end over the local port, with a mock browser standing in for Chrome's DevTools.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use futures::{SinkExt, StreamExt};
use rb_host::{cdp::Cdp, driver, server};
use rb_proto::{Button, Key, Mouse, MouseKind, ToClient, ToHost};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

type Log = Arc<Mutex<Vec<Value>>>;

const JPEG: &[u8] = include_bytes!("frame.jpg");

/// A fake browser: answers the commands the driver sends, streams frames, and opens a second tab on request.
async fn mock_browser(log: Log) -> String {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        let (tcp, _) = l.accept().await.unwrap();
        let ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let (mut tx, mut rx) = ws.split();
        let mut frame_no = 0;
        while let Some(Ok(Message::Text(t))) = rx.next().await {
            let v: Value = serde_json::from_str(&t).unwrap();
            log.lock().unwrap().push(v.clone());
            let id = v["id"].clone();
            let session = v["sessionId"].as_str().map(str::to_string);
            let method = v["method"].as_str().unwrap().to_string();
            let result = match method.as_str() {
                "Target.getTargets" => json!({ "targetInfos": [{ "type": "page", "targetId": "T1", "url": "https://example.com/", "title": "Example" }] }),
                "Target.attachToTarget" => json!({ "sessionId": v["params"]["targetId"].as_str().unwrap().replace('T', "S") }),
                "Target.createTarget" => json!({ "targetId": "T3" }),
                "Target.getTargetInfo" => json!({ "targetInfo": { "targetId": v["params"]["targetId"], "url": "https://example.com/", "title": "Example" } }),
                "Page.getNavigationHistory" => json!({ "currentIndex": 1, "entries": [{ "id": 10 }, { "id": 11 }] }),
                _ => json!({}),
            };
            tx.send(Message::text(json!({ "id": id, "result": result }).to_string())).await.unwrap();
            let frame = |s: &str, n: i64| {
                json!({ "method": "Page.screencastFrame", "sessionId": s, "params": {
                    "sessionId": n, "data": base64::engine::general_purpose::STANDARD.encode(JPEG),
                    "metadata": { "deviceWidth": 800, "deviceHeight": 600 } } })
                .to_string()
            };
            if method == "Page.startScreencast" || method == "Page.screencastFrameAck" {
                frame_no += 1;
                tx.send(Message::text(frame(session.as_deref().unwrap(), frame_no))).await.unwrap();
            }
            // The page opens a new tab when the viewer navigates to "newtab.test".
            if method == "Page.navigate" && v["params"]["url"].as_str().unwrap().contains("newtab.test") {
                let ev = json!({ "method": "Target.targetCreated", "params": { "targetInfo": { "type": "page", "targetId": "T2", "url": "about:blank", "title": "" } } });
                tx.send(Message::text(ev.to_string())).await.unwrap();
            }
        }
    });
    format!("ws://{addr}/devtools/browser/mock")
}

fn calls(log: &Log, method: &str) -> Vec<Value> {
    log.lock().unwrap().iter().filter(|v| v["method"] == method).cloned().collect()
}

async fn next_msg(ws: &mut (impl StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin)) -> ToClient {
    loop {
        let m = tokio::time::timeout(Duration::from_secs(5), ws.next()).await.expect("timed out waiting for the host").unwrap().unwrap();
        if let Message::Binary(b) = m {
            return rb_proto::decode(&b).unwrap();
        }
    }
}

#[tokio::test]
async fn viewer_sees_frames_and_drives_the_browser() {
    let log: Log = Default::default();
    let url = mock_browser(log.clone()).await;
    let (cdp, events) = Cdp::connect(&url).await.unwrap();
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(64);
    tokio::spawn(driver::run(cdp, events, cmd_rx, driver::Options { jpeg_quality: 70, output: None, video: false, listing: None }));

    let client_dir = std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../client/web"));
    let app = server::router(server::Client::Dir(client_dir), "tok".into(), cmd_tx);
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });

    // The page is served.
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").await.unwrap();
    let mut body = String::new();
    s.read_to_string(&mut body).await.unwrap();
    assert!(body.starts_with("HTTP/1.1 200"), "{body}");
    assert!(body.contains("rb_client.js"));

    // A wrong token is refused.
    assert!(tokio_tungstenite::connect_async(format!("ws://{addr}/ws?t=nope")).await.is_err());

    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws?t=tok")).await.unwrap();
    let send = |m: ToHost| Message::Binary(rb_proto::encode(&m).into());
    ws.send(send(ToHost::Hello { version: rb_proto::VERSION, width: 800, height: 600, scale: 2.0, video: false })).await.unwrap();

    assert_eq!(next_msg(&mut ws).await, ToClient::Hello { version: rb_proto::VERSION });
    assert!(matches!(next_msg(&mut ws).await, ToClient::Page { url, title, tabs: 1 } if url == "https://example.com/" && title == "Example"));
    let seq = loop {
        if let ToClient::Frame { seq, width, height, jpeg } = next_msg(&mut ws).await {
            assert_eq!((width, height), (800, 600));
            assert_eq!(jpeg, JPEG);
            break seq;
        }
    };
    let metrics = calls(&log, "Emulation.setDeviceMetricsOverride");
    assert_eq!(metrics.last().unwrap()["params"], json!({ "width": 800, "height": 600, "deviceScaleFactor": 2.0, "mobile": false }));
    let cast = calls(&log, "Page.startScreencast");
    assert_eq!(cast.last().unwrap()["params"]["maxWidth"], 1600);

    // No more frames until the viewer acks; then the next one comes.
    ws.send(send(ToHost::FrameAck { seq })).await.unwrap();
    assert!(matches!(next_msg(&mut ws).await, ToClient::Frame { seq: s, .. } if s == seq + 1));

    ws.send(send(ToHost::Mouse(Mouse { kind: MouseKind::Down, x: 10.0, y: 20.0, button: Button::Left, buttons: 1, clicks: 1, mods: 0, dx: 0.0, dy: 0.0 }))).await.unwrap();
    ws.send(send(ToHost::Key(Key { down: true, key: "a".into(), code: "KeyA".into(), key_code: 65, mods: 0, repeat: false, text: Some("a".into()) }))).await.unwrap();
    ws.send(send(ToHost::Text { text: "pasted".into() })).await.unwrap();
    ws.send(send(ToHost::Go(rb_proto::NavAction::Back))).await.unwrap();
    ws.send(send(ToHost::Navigate { url: "example.org".into() })).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;

    let m = &calls(&log, "Input.dispatchMouseEvent")[0]["params"];
    assert_eq!((m["type"].as_str(), m["x"].as_f64(), m["button"].as_str()), (Some("mousePressed"), Some(10.0), Some("left")));
    let k = &calls(&log, "Input.dispatchKeyEvent")[0]["params"];
    assert_eq!((k["type"].as_str(), k["text"].as_str()), (Some("keyDown"), Some("a")));
    assert_eq!(calls(&log, "Input.insertText")[0]["params"]["text"], "pasted");
    assert_eq!(calls(&log, "Page.navigateToHistoryEntry")[0]["params"]["entryId"], 10);
    assert_eq!(calls(&log, "Page.navigate")[0]["params"]["url"], "https://example.org");
    assert!(calls(&log, "Page.screencastFrameAck").iter().all(|v| v["sessionId"] == "S1"));

    // A new tab opens: the viewer follows it.
    ws.send(send(ToHost::Navigate { url: "newtab.test".into() })).await.unwrap();
    loop {
        if let ToClient::Page { tabs: 2, .. } = next_msg(&mut ws).await {
            break;
        }
    }
    loop {
        if let ToClient::Frame { .. } = next_msg(&mut ws).await {
            break;
        }
    }
    assert_eq!(calls(&log, "Page.startScreencast").last().unwrap()["sessionId"], "S2");

    // A second viewer takes over once it says hello, and the first is told.
    let (mut ws2, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws?t=tok")).await.unwrap();
    ws2.send(send(ToHost::Hello { version: rb_proto::VERSION, width: 800, height: 600, scale: 1.0, video: false })).await.unwrap();
    loop {
        if let ToClient::Error { message } = next_msg(&mut ws).await {
            assert!(message.contains("took over"));
            break;
        }
    }
    assert_eq!(next_msg(&mut ws2).await, ToClient::Hello { version: rb_proto::VERSION });
}

/// Native tabs: each viewer shows its own remote tab, the one on screen gets the pictures, and a
/// tab the page opens is offered to the native tab that shows the page.
#[tokio::test]
async fn native_tabs_each_show_their_own_tab() {
    let log: Log = Default::default();
    let url = mock_browser(log.clone()).await;
    let (cdp, events) = Cdp::connect(&url).await.unwrap();
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(64);
    tokio::spawn(driver::run(cdp, events, cmd_rx, driver::Options { jpeg_quality: 70, output: None, video: false, listing: None }));
    let client_dir = std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../client/web"));
    let app = server::router(server::Client::Dir(client_dir), "tok".into(), cmd_tx);
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let send = |m: ToHost| Message::Binary(rb_proto::encode(&m).into());
    let hello = || ToHost::Hello { version: rb_proto::VERSION, width: 800, height: 600, scale: 1.0, video: false };
    async fn tab_of(ws: &mut (impl StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin)) -> (String, String) {
        loop {
            if let ToClient::Tab { id, url, .. } = next_msg(ws).await {
                return (id, url);
            }
        }
    }
    async fn frame(ws: &mut (impl StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin)) -> u32 {
        loop {
            if let ToClient::Frame { seq, .. } = next_msg(ws).await {
                return seq;
            }
        }
    }

    // The first native tab, with no tab of its own yet, gets the tab that was open.
    let (mut a, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws?t=tok")).await.unwrap();
    a.send(send(ToHost::Tab { id: None, url: None, visible: true })).await.unwrap();
    a.send(send(hello())).await.unwrap();
    assert_eq!(tab_of(&mut a).await.0, "T1");
    frame(&mut a).await;

    // A second one opened at an address gets a new tab there, and the pictures.
    let (mut b, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws?t=tok")).await.unwrap();
    b.send(send(ToHost::Tab { id: None, url: Some("example.org".into()), visible: true })).await.unwrap();
    b.send(send(hello())).await.unwrap();
    assert_eq!(tab_of(&mut b).await.0, "T3");
    assert_eq!(calls(&log, "Target.createTarget").last().unwrap()["params"]["url"], "https://example.org");
    frame(&mut b).await;
    loop {
        if next_msg(&mut a).await == ToClient::Idle {
            break;
        }
    }
    assert_eq!(calls(&log, "Target.activateTarget").last().unwrap()["params"]["targetId"], "T3");

    // Showing the first again switches the window back to its tab.
    b.send(send(ToHost::Visible { on: false })).await.unwrap();
    a.send(send(ToHost::Visible { on: true })).await.unwrap();
    frame(&mut a).await;
    assert_eq!(calls(&log, "Target.activateTarget").last().unwrap()["params"]["targetId"], "T1");

    // Navigating from a native tab in the background moves its own tab, not the one shown.
    b.send(send(ToHost::Navigate { url: "example.net".into() })).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(calls(&log, "Page.navigate").last().unwrap()["sessionId"], "S3");

    // The native back button: an entry of the tab's history.
    a.send(send(ToHost::History { index: 0 })).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let h = calls(&log, "Page.navigateToHistoryEntry");
    assert_eq!((h.last().unwrap()["params"]["entryId"].as_i64(), h.last().unwrap()["sessionId"].as_str()), (Some(10), Some("S1")));

    // The page opens a tab: the native tab showing it is told, and keeps its own tab in the window.
    a.send(send(ToHost::Navigate { url: "newtab.test".into() })).await.unwrap();
    loop {
        if let ToClient::Opened { id, .. } = next_msg(&mut a).await {
            assert_eq!(id, "T2");
            break;
        }
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(calls(&log, "Target.activateTarget").last().unwrap()["params"]["targetId"], "T1");

    // A reload of the second native tab comes back to its tab.
    drop(b);
    let (mut b2, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws?t=tok")).await.unwrap();
    b2.send(send(ToHost::Tab { id: Some("T3".into()), url: None, visible: false })).await.unwrap();
    b2.send(send(hello())).await.unwrap();
    assert_eq!(tab_of(&mut b2).await.0, "T3");
}
