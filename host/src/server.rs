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

pub fn router(client_dir: PathBuf, token: String, cmds: mpsc::Sender<Cmd>) -> Router {
    let state = AppState { token: Arc::new(token), cmds, next_id: Arc::new(AtomicU64::new(1)) };
    Router::new().route("/ws", get(ws)).fallback_service(ServeDir::new(client_dir)).with_state(state)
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
