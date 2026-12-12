//! The HTTP surface: list devices, and attach one over a WebSocket.

use std::sync::Arc;
use std::time::Duration;

use api::{ApiError, AttachEvent, DeviceList, ErrorCode};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::auth::{Computer, Computers};
use crate::backend::{Backend, OpenError};

pub struct App<B: Backend> {
    pub backend: B,
    pub computers: Computers,
    /// WebSocket pings keep proxies (Cloudflare closes idle sockets after 100 s) and the
    /// connection-loss detection going while the device is quiet.
    pub ping_every: Duration,
}

pub fn router<B: Backend>(app: Arc<App<B>>) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/v1/devices", get(list::<B>))
        .route("/v1/devices/{name}/attach", get(attach::<B>))
        .with_state(app)
}

fn error(status: StatusCode, code: ErrorCode, message: impl Into<String>) -> Response {
    (
        status,
        Json(ApiError {
            error: message.into(),
            code,
        }),
    )
        .into_response()
}

fn authenticate<B: Backend>(app: &App<B>, headers: &HeaderMap) -> Result<Computer, Response> {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix(api::AUTH_SCHEME))
        .map(str::trim)
        .filter(|t| !t.is_empty());
    token.and_then(|t| app.computers.authenticate(t)).ok_or_else(|| {
        error(
            StatusCode::UNAUTHORIZED,
            ErrorCode::Unauthorized,
            "missing or unknown token",
        )
    })
}

async fn list<B: Backend>(State(app): State<Arc<App<B>>>, headers: HeaderMap) -> Response {
    let computer = match authenticate(&app, &headers) {
        Ok(c) => c,
        Err(r) => return r,
    };
    match app.backend.devices().await {
        Ok(devices) => Json(DeviceList {
            devices: devices.into_iter().filter(|d| computer.may_use(&d.name)).collect(),
        })
        .into_response(),
        Err(err) => {
            warn!("listing devices: {err:#}");
            error(
                StatusCode::BAD_GATEWAY,
                ErrorCode::Internal,
                format!("listing devices: {err}"),
            )
        }
    }
}

#[derive(Deserialize)]
struct AttachParams {
    /// Give up after this many seconds of waiting for the device; absent or 0 waits until the
    /// agent hangs up.
    #[serde(default)]
    wait: u64,
}

async fn attach<B: Backend>(
    State(app): State<Arc<App<B>>>,
    Path(name): Path<String>,
    Query(params): Query<AttachParams>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let computer = match authenticate(&app, &headers) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !computer.may_use(&name) {
        return error(
            StatusCode::FORBIDDEN,
            ErrorCode::Forbidden,
            format!("{} may not attach {name}", computer.name),
        );
    }
    let wait = (params.wait > 0).then(|| Duration::from_secs(params.wait));
    upgrade
        .max_message_size(1 << 24)
        .on_upgrade(move |socket| async move { session(app, socket, name, computer.name, wait).await })
}

async fn send_event(socket: &mut WebSocket, event: &AttachEvent) -> bool {
    let text = serde_json::to_string(event).expect("events serialize");
    socket.send(Message::Text(text.into())).await.is_ok()
}

async fn session<B: Backend>(
    app: Arc<App<B>>,
    mut socket: WebSocket,
    name: String,
    computer: String,
    wait: Option<Duration>,
) {
    let (progress_tx, mut progress_rx) = mpsc::unbounded_channel();
    let opened = {
        let open = app.backend.open(&name, &computer, wait, &progress_tx);
        tokio::pin!(open);
        loop {
            tokio::select! {
                opened = &mut open => break opened,
                Some(message) = progress_rx.recv() => {
                    if !send_event(&mut socket, &AttachEvent::Waiting { message }).await {
                        return;
                    }
                }
                // The agent hung up while we waited; dropping `open` deletes the claim.
                _ = socket.recv() => return,
            }
        }
    };
    let session = match opened {
        Ok(session) => session,
        Err(err) => {
            let message = match &err {
                OpenError::Busy(_) | OpenError::Unavailable(_) => format!("gave up waiting: {err}"),
                _ => err.to_string(),
            };
            let _ = send_event(
                &mut socket,
                &AttachEvent::Failed {
                    code: err.code(),
                    error: message,
                },
            )
            .await;
            let _ = socket.close().await;
            return;
        }
    };

    let node = session.device.node.clone();
    if !send_event(
        &mut socket,
        &AttachEvent::Attached {
            device: Box::new(session.device.clone()),
            node: node.clone(),
        },
    )
    .await
    {
        return;
    }
    info!(device = %name, %computer, node = node.as_deref().unwrap_or("?"), "attached");
    let outcome = splice(socket, session.stream, app.ping_every).await;
    info!(device = %name, %computer, %outcome, "detached");
    drop(session._release);
}

/// Copies binary WebSocket frames to the usbredir stream and back until either side ends.
async fn splice(socket: WebSocket, stream: Box<dyn crate::backend::Duplex>, ping_every: Duration) -> String {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (mut rd, mut wr) = tokio::io::split(stream);
    let (mut to_device, mut to_computer) = (0u64, 0u64);
    let mut buf = vec![0u8; 64 * 1024];
    let mut ping = tokio::time::interval(ping_every);
    ping.reset();
    loop {
        tokio::select! {
            frame = ws_rx.next() => match frame {
                Some(Ok(Message::Binary(data))) => {
                    to_device += data.len() as u64;
                    if let Err(err) = wr.write_all(&data).await {
                        return format!("writing to the device: {err}");
                    }
                }
                Some(Ok(Message::Close(_))) | None => return format!("computer hung up ({to_device} bytes to the device, {to_computer} back)"),
                Some(Ok(_)) => {}
                Some(Err(err)) => return format!("computer connection: {err}"),
            },
            read = rd.read(&mut buf) => match read {
                Ok(0) => {
                    let _ = ws_tx.send(Message::Close(None)).await;
                    return format!("device stream ended ({to_device} bytes to the device, {to_computer} back)");
                }
                Ok(n) => {
                    to_computer += n as u64;
                    if let Err(err) = ws_tx.send(Message::Binary(buf[..n].to_vec().into())).await {
                        return format!("sending to the computer: {err}");
                    }
                }
                Err(err) => return format!("reading from the device: {err}"),
            },
            _ = ping.tick() => {
                if ws_tx.send(Message::Ping(Vec::new().into())).await.is_err() {
                    return "computer connection lost".into();
                }
            }
        }
    }
}
