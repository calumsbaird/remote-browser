//! Page mirroring on the host: runs `capture.js` in an isolated world of the active
//! tab and forwards what it reports to the viewer. See `rb_proto::mirror`.
//!
//! Only CDP calls a page cannot observe are used: an isolated world for the script,
//! `Runtime.evaluate` into it (no `Runtime.enable`, no bindings), and
//! `Page.getResourceContent` for images and stylesheets the page has already loaded,
//! so the viewer never fetches anything from the site itself.
use std::sync::{Arc, Mutex};

use anyhow::{bail, Context, Result};
use base64::Engine;
use rb_proto::mirror::{Batch, Mirror as Msg, NodeId};
use rb_proto::ToClient;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, info};

use crate::cdp::Cdp;

pub const CAPTURE_JS: &str = include_str!("capture.js");

/// The isolated world's name. Pages cannot see it; DevTools shows it.
const WORLD: &str = "remote-browser";

/// Largest resource sent to the viewer.
const MAX_RESOURCE: usize = 8 << 20;

#[derive(Clone, Debug)]
struct Ctx {
    context: i64,
    frame: String,
}

/// A node's box in the viewport, in CSS pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

#[derive(Default)]
pub struct Mirror {
    /// The viewer asked for mirroring.
    pub on: bool,
    ctx: Arc<Mutex<Option<Ctx>>>,
    docs: Arc<Mutex<u32>>,
    pump: Option<JoinHandle<()>>,
}

impl Mirror {
    /// (Re)start capture in the given tab, sending to `tx`. A new document starts
    /// with a snapshot, so this is also how the viewer gets a fresh one.
    pub fn start(&mut self, cdp: &Cdp, session: &str, tx: mpsc::Sender<ToClient>) {
        self.stop(cdp, session);
        let (cdp, session, ctx, docs) = (cdp.clone(), session.to_string(), self.ctx.clone(), self.docs.clone());
        self.pump = Some(tokio::spawn(async move {
            if let Err(e) = pump(&cdp, &session, &ctx, &docs, &tx).await {
                debug!("mirror stopped: {e:#}");
                let _ = tx.send(ToClient::Mirror(Msg::Stopped { reason: format!("{e:#}") })).await;
            }
        }));
    }

    /// Stop capture, and the script in the page if it is still there.
    pub fn stop(&mut self, cdp: &Cdp, session: &str) {
        if let Some(p) = self.pump.take() {
            p.abort();
        }
        if let Some(c) = self.ctx.lock().unwrap().take() {
            cdp.fire("Runtime.evaluate", eval_params("globalThis.__rbMirror && __rbMirror.stop()", c.context, false), Some(session));
        }
    }

    fn ctx(&self) -> Option<Ctx> {
        self.ctx.lock().unwrap().clone()
    }

    /// Where a node is now, scrolling it into view first if it is out of view.
    pub async fn rect(&self, cdp: &Cdp, session: &str, node: NodeId) -> Result<Option<Rect>> {
        let Some(c) = self.ctx() else { return Ok(None) };
        let v = eval(cdp, session, c.context, &format!("__rbMirror.rect({node})"), false).await?;
        let f = |k: &str| v[k].as_f64().filter(|x| x.is_finite());
        Ok(match (f("x"), f("y"), f("w"), f("h")) {
            (Some(x), Some(y), Some(w), Some(h)) => Some(Rect { x, y, w, h }),
            _ => None,
        })
    }

    pub fn scroll(&self, cdp: &Cdp, session: &str, node: NodeId, x: f32, y: f32) {
        let Some(c) = self.ctx() else { return };
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        cdp.fire("Runtime.evaluate", eval_params(&format!("__rbMirror.scrollTo({node}, {x}, {y})"), c.context, false), Some(session));
    }

    /// Send the viewer a resource the page loaded. Only what the page itself has
    /// loaded is available, so the viewer cannot make the host fetch anything new.
    pub fn fetch(&self, cdp: &Cdp, session: &str, url: String, tx: mpsc::Sender<ToClient>) {
        let Some(c) = self.ctx() else { return };
        let (cdp, session) = (cdp.clone(), session.to_string());
        tokio::spawn(async move {
            let msg = match resource(&cdp, &session, &c.frame, &url).await {
                Ok(bytes) => Msg::Resource { mime: rb_proto::mirror::sniff_mime(&bytes).to_string(), url, bytes },
                Err(e) => {
                    debug!(%url, "resource not available: {e:#}");
                    Msg::Missing { url }
                }
            };
            let _ = tx.send(ToClient::Mirror(msg)).await;
        });
    }
}

async fn resource(cdp: &Cdp, session: &str, frame: &str, url: &str) -> Result<Vec<u8>> {
    let lower = url.to_ascii_lowercase();
    if !(lower.starts_with("https://") || lower.starts_with("http://")) {
        bail!("not a web URL");
    }
    let r = cdp.call("Page.getResourceContent", json!({ "frameId": frame, "url": url }), Some(session)).await?;
    let content = r["content"].as_str().unwrap_or_default();
    let bytes = if r["base64Encoded"].as_bool().unwrap_or(false) {
        base64::engine::general_purpose::STANDARD.decode(content).context("resource was not base64")?
    } else {
        content.as_bytes().to_vec()
    };
    if bytes.len() > MAX_RESOURCE {
        bail!("{} bytes is too large to mirror", bytes.len());
    }
    Ok(bytes)
}

fn eval_params(expr: &str, context: i64, await_promise: bool) -> Value {
    json!({ "expression": expr, "contextId": context, "returnByValue": true, "awaitPromise": await_promise, "silent": true })
}

async fn eval(cdp: &Cdp, session: &str, context: i64, expr: &str, await_promise: bool) -> Result<Value> {
    let r = cdp.call("Runtime.evaluate", eval_params(expr, context, await_promise), Some(session)).await?;
    if let Some(e) = r.get("exceptionDetails") {
        let msg = e["exception"]["description"].as_str().or(e["text"].as_str()).unwrap_or("script error");
        bail!("{msg}");
    }
    Ok(r["result"]["value"].clone())
}

async fn pump(cdp: &Cdp, session: &str, slot: &Mutex<Option<Ctx>>, docs: &Mutex<u32>, tx: &mpsc::Sender<ToClient>) -> Result<()> {
    let tree = cdp.call("Page.getFrameTree", json!({}), Some(session)).await?;
    let frame = tree["frameTree"]["frame"]["id"].as_str().context("no main frame")?.to_string();
    let world = cdp
        .call("Page.createIsolatedWorld", json!({ "frameId": frame, "worldName": WORLD, "grantUniveralAccess": false }), Some(session))
        .await?;
    let context = world["executionContextId"].as_i64().context("no isolated world")?;
    eval(cdp, session, context, CAPTURE_JS, false).await.context("starting the capture script")?;
    *slot.lock().unwrap() = Some(Ctx { context, frame });
    info!("mirroring the page");
    let mut doc = *docs.lock().unwrap();
    loop {
        let v = eval(cdp, session, context, "globalThis.__rbMirror.next()", true).await?;
        let batch: Batch = serde_json::from_value(v).context("capture sent something unexpected")?;
        if batch.snapshot.is_none() && batch.ops.is_empty() {
            bail!("capture stopped");
        }
        if let Some(s) = batch.snapshot {
            doc = {
                let mut d = docs.lock().unwrap();
                *d = d.wrapping_add(1);
                *d
            };
            send(tx, Msg::Snapshot { doc, url: s.url, root: s.root }).await?;
        }
        if !batch.ops.is_empty() {
            send(tx, Msg::Ops { doc, ops: batch.ops }).await?;
        }
    }
}

async fn send(tx: &mpsc::Sender<ToClient>, m: Msg) -> Result<()> {
    tx.send(ToClient::Mirror(m)).await.map_err(|_| anyhow::anyhow!("viewer left"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn capture_script_is_embedded() {
        assert!(super::CAPTURE_JS.contains("__rbMirror"));
    }
}
