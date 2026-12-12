//! The local transport: serves the web client and a WebSocket on a local port.
//! HP2P will be a second transport feeding the same [`Cmd`] channel.
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use futures::{SinkExt, StreamExt};
use rb_proto::{ToClient, ToHost};
use serde::Deserialize;
use tokio::sync::mpsc;
use tower_http::services::ServeDir;
use tracing::warn;

use crate::driver::Cmd;

#[derive(Clone)]
struct AppState {
    token: Arc<String>,
    cmds: mpsc::Sender<Cmd>,
    next_id: Arc<AtomicU64>,
}

#[derive(Deserialize)]
struct WsQuery {
    t: Option<String>,
}

/// Where the web client comes from.
#[derive(Clone, Debug)]
pub enum Client {
    /// A folder, e.g. client/web in a checkout.
    Dir(PathBuf),
    /// The copy built into this binary.
    Embedded,
}

mod embedded {
    include!(concat!(env!("OUT_DIR"), "/client.rs"));
}

/// Whether the built-in copy of the client is whole (its WebAssembly was built before the host).
pub fn embedded_client_complete() -> bool {
    embedded::FILES.iter().any(|(n, _)| *n == "index.html") && embedded::FILES.iter().any(|(n, _)| n.ends_with(".wasm"))
}

pub fn router(client: Client, token: String, cmds: mpsc::Sender<Cmd>) -> Router {
    let state = AppState { token: Arc::new(token), cmds, next_id: Arc::new(AtomicU64::new(1)) };
    let r = Router::new().route("/ws", get(ws));
    let r = match client {
        Client::Dir(dir) => r.fallback_service(ServeDir::new(dir)),
        Client::Embedded => r.fallback(serve_embedded),
    };
    r.with_state(state)
}

async fn serve_embedded(uri: axum::http::Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    let path = if path.is_empty() || path.ends_with('/') { format!("{path}index.html") } else { path.to_string() };
    let Some((_, body)) = embedded::FILES.iter().find(|(n, _)| *n == path && !n.starts_with('_')) else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    let kind = match path.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "wasm" => "application/wasm",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        _ => "application/octet-stream",
    };
    (
        [
            (axum::http::header::CONTENT_TYPE, kind),
            (axum::http::header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (axum::http::header::REFERRER_POLICY, "no-referrer"),
            (axum::http::header::CONTENT_SECURITY_POLICY, "frame-ancestors 'none'"),
        ],
        *body,
    )
        .into_response()
}

async fn ws(ws: WebSocketUpgrade, Query(q): Query<WsQuery>, State(st): State<AppState>) -> Response {
    if !constant_time_eq(q.t.as_deref().unwrap_or("").as_bytes(), st.token.as_bytes()) {
        return (StatusCode::FORBIDDEN, "wrong or missing token").into_response();
    }
    ws.max_message_size(1 << 20).on_upgrade(move |socket| session(socket, st))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn session(socket: WebSocket, st: AppState) {
    let id = st.next_id.fetch_add(1, Ordering::Relaxed);
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::channel::<ToClient>(16);
    if st.cmds.send(Cmd::Connect { id, tx }).await.is_err() {
        return;
    }
    let send = async {
        while let Some(m) = rx.recv().await {
            if sink.send(Message::Binary(rb_proto::encode(&m).into())).await.is_err() {
                break;
            }
        }
    };
    let recv = async {
        while let Some(Ok(m)) = stream.next().await {
            match m {
                Message::Binary(b) => match rb_proto::decode::<ToHost>(&b) {
                    Ok(msg) => {
                        if st.cmds.send(Cmd::Msg { id, msg }).await.is_err() {
                            break;
                        }
                    }
                    Err(e) => warn!("bad message from viewer: {e}"),
                },
                Message::Close(_) => break,
                _ => {}
            }
        }
    };
    tokio::select! { _ = send => {}, _ = recv => {} }
    let _ = st.cmds.send(Cmd::Disconnect { id }).await;
}
