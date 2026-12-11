//! A small Chrome DevTools Protocol client: commands with replies, and events.
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Context, Result};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

#[derive(Debug, Clone)]
pub struct Event {
    pub method: String,
    pub params: Value,
    pub session: Option<String>,
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>>;

#[derive(Clone)]
pub struct Cdp {
    out: mpsc::UnboundedSender<String>,
    pending: Pending,
    next: Arc<AtomicU64>,
}

impl Cdp {
    /// Connect to a browser's DevTools WebSocket (`ws://127.0.0.1:PORT/devtools/browser/...`).
    pub async fn connect(url: &str) -> Result<(Cdp, mpsc::UnboundedReceiver<Event>)> {
        let mut cfg = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default();
        cfg.max_message_size = Some(256 << 20);
        cfg.max_frame_size = Some(256 << 20);
        let (ws, _) = tokio_tungstenite::connect_async_with_config(url, Some(cfg), false)
            .await
            .with_context(|| format!("connecting to DevTools at {url}"))?;
        let (mut sink, mut stream) = ws.split();
        let (out, mut out_rx) = mpsc::unbounded_channel::<String>();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let pending: Pending = Default::default();

        tokio::spawn(async move {
            while let Some(s) = out_rx.recv().await {
                if sink.send(Message::text(s)).await.is_err() {
                    break;
                }
            }
        });
        let p = pending.clone();
        tokio::spawn(async move {
            while let Some(Ok(msg)) = stream.next().await {
                let text = match msg {
                    Message::Text(t) => t.to_string(),
                    Message::Binary(b) => String::from_utf8_lossy(&b).into_owned(),
                    Message::Close(_) => break,
                    _ => continue,
                };
                let Ok(v) = serde_json::from_str::<Value>(&text) else { continue };
                if let Some(id) = v.get("id").and_then(Value::as_u64) {
                    if let Some(tx) = p.lock().unwrap().remove(&id) {
                        let r = match v.get("error") {
                            Some(e) => Err(anyhow!("{}", e.get("message").and_then(Value::as_str).unwrap_or("CDP error"))),
                            None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
                        };
                        let _ = tx.send(r);
                    }
                } else if let Some(m) = v.get("method").and_then(Value::as_str) {
                    let ev = Event {
                        method: m.to_string(),
                        params: v.get("params").cloned().unwrap_or(Value::Null),
                        session: v.get("sessionId").and_then(Value::as_str).map(str::to_string),
                    };
                    if ev_tx.send(ev).is_err() {
                        break;
                    }
                }
            }
            // Fail anything still waiting, and close the event stream.
            for (_, tx) in p.lock().unwrap().drain() {
                let _ = tx.send(Err(anyhow!("DevTools connection closed")));
            }
        });
        Ok((Cdp { out, pending, next: Arc::new(AtomicU64::new(1)) }, ev_rx))
    }

    /// Send a command and wait for its reply.
    pub async fn call(&self, method: &str, params: Value, session: Option<&str>) -> Result<Value> {
        let rx = self.send(method, params, session)?;
        rx.await.map_err(|_| anyhow!("DevTools connection closed"))?.with_context(|| method.to_string())
    }

    /// Send a command without waiting for its reply (input events, acks).
    pub fn fire(&self, method: &str, params: Value, session: Option<&str>) {
        let _ = self.send(method, params, session);
    }

    fn send(&self, method: &str, params: Value, session: Option<&str>) -> Result<oneshot::Receiver<Result<Value>>> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        self.out.send(msg.to_string()).map_err(|_| anyhow!("DevTools connection closed"))?;
        Ok(rx)
    }
}
