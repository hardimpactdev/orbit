//! HTTP, WebSocket and optional UDP video on guest port 3780.
//!
//! - `GET /.well-known/remote-control`: `{"instance_id": n, "version": 1}`, `503` while
//!   `instance.json` is missing or invalid.
//! - `GET /screen/ws`: the screen stream. `Authorization: Bearer <Hub token>` opens it; see
//!   [`crate::auth`]. The socket carries the screen protocol ([`crate::protocol`]) as Factory's
//!   `/api/screen/ws` does.
//!
//! | Status | Body `error` | When |
//! | --- | --- | --- |
//! | `400` | | Not a WebSocket upgrade. |
//! | `401` | [`Refusal::code`] | No token, a token the gate refuses, or no valid `hub.pub` and `instance.json`. |
//! | `403` | `screen_disabled` | `screen.json` has the screen view off. |
//! | `502` | `helper_unavailable` | The helper's socket did not accept. |
//!
//! An open socket closes with [`CLOSE_REPLACED`](crate::hub::CLOSE_REPLACED) when a newer viewer
//! takes over, `4401` when `hub.pub` or `instance.json` change from what admitted it, `4403` when
//! the screen view is turned off, `1011` when the helper goes away and `1008` when the viewer does
//! not read.
//!
//! Connections from any address other than the VM's default gateway are closed before a byte is
//! read ([`crate::gateway`]).

mod udp;

use std::{net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    Extension, Json, Router,
    extract::{
        State, WebSocketUpgrade,
        ws::{CloseFrame, Message, WebSocket, rejection::WebSocketUpgradeRejection},
    },
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use futures_util::{SinkExt as _, StreamExt as _};
use screen_transport::Feedback;
use serde_json::json;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{mpsc, watch},
};
use udp::Endpoint;

use crate::{
    auth::{self, Gate, Refusal},
    gateway::PeerFilter,
    hub::{Hub, JoinError, Outbound, ViewerHandle, error_text},
    protocol::MAX_SCREEN_FRAME_BYTES,
    watch::Snapshot,
};

/// The shared TCP and UDP port.
pub const PORT: u16 = 3780;
/// The descriptor's `version`.
pub const DESCRIPTOR_VERSION: u32 = 1;
/// A viewer's session was admitted by a key or Instance that is no longer current.
pub const CLOSE_REVOKED: u16 = 4401;
const CLOSE_REVOKED_REASON: &str = "access revoked";
/// The largest viewer message: a 1 MiB clipboard text, JSON-escaped.
const MAX_CLIENT_MESSAGE_BYTES: usize = 8 * 1024 * 1024;
/// What may wait in the WebSocket's send buffer, about two large keyframes.
const SEND_HIGH_WATER_BYTES: usize = 4 * 1024 * 1024;
/// How long a close frame may take to send.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// What every request needs.
#[derive(Debug)]
pub struct Service {
    pub hub: Arc<Hub>,
    pub gate: Gate,
    pub snapshot: watch::Receiver<Snapshot>,
}

/// The routes.
pub fn router(service: Arc<Service>) -> Router {
    Router::new()
        .route("/.well-known/remote-control", get(descriptor))
        .route("/screen/ws", get(screen_ws))
        .with_state(service)
}

/// Serves `service` on `listener`, to the peers `filter` allows, until the process ends.
///
/// # Errors
/// The server stopped.
pub async fn serve(
    listener: TcpListener,
    filter: PeerFilter,
    service: Arc<Service>,
) -> std::io::Result<()> {
    let filter = Arc::new(filter);
    let mut app = router(service);
    match tokio::net::UdpSocket::bind(listener.local_addr()?).await {
        Ok(socket) => {
            app = app.layer(Extension(Arc::new(Endpoint {
                socket,
                filter: filter.clone(),
            })))
        }
        Err(error) => eprintln!("remote-control: UDP unavailable, using WebSocket: {error}"),
    }
    let listener = Filtered {
        inner: listener,
        filter,
    };
    axum::serve(listener, app).await
}

/// A listener that closes every connection `filter` does not allow before reading from it.
struct Filtered {
    inner: TcpListener,
    filter: Arc<PeerFilter>,
}

impl axum::serve::Listener for Filtered {
    type Io = TcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (TcpStream, SocketAddr) {
        loop {
            match self.inner.accept().await {
                Ok((stream, peer)) => {
                    if self.filter.allows(peer.ip()).await {
                        let _ = stream.set_nodelay(true);
                        return (stream, peer);
                    }
                    eprintln!("remote-control: refused a connection from {peer}: not the gateway");
                    drop(stream);
                }
                Err(error) => {
                    // A connection that failed before accept is the peer's problem; anything else
                    // (such as too many open files) gets a pause before the next try.
                    if !matches!(
                        error.kind(),
                        std::io::ErrorKind::ConnectionRefused
                            | std::io::ErrorKind::ConnectionAborted
                            | std::io::ErrorKind::ConnectionReset
                    ) {
                        eprintln!("remote-control: accept failed: {error}");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.inner.local_addr()
    }
}

/// Unix milliseconds now.
#[must_use]
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or_default()
}

fn error(status: StatusCode, code: &str) -> Response {
    (status, Json(json!({ "error": code }))).into_response()
}

/// `GET /.well-known/remote-control`.
async fn descriptor(State(service): State<Arc<Service>>) -> Response {
    let instance = service.snapshot.borrow().instance.clone();
    match instance {
        Ok(instance_id) => {
            Json(json!({ "instance_id": instance_id, "version": DESCRIPTOR_VERSION }))
                .into_response()
        }
        Err(_) => error(StatusCode::SERVICE_UNAVAILABLE, "not_configured"),
    }
}

/// `GET /screen/ws`.
async fn screen_ws(
    State(service): State<Arc<Service>>,
    endpoint: Option<Extension<Arc<Endpoint>>>,
    headers: HeaderMap,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    let Ok(upgrade) = upgrade else {
        return (StatusCode::BAD_REQUEST, "Bad Request").into_response();
    };
    let snapshot = service.snapshot.borrow().clone();
    let trust = snapshot.trust();
    let header = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let admitted = match auth::bearer(header) {
        None => Err(Refusal::Missing),
        Some(token) => service.gate.admit(token, trust.as_ref(), now_ms()),
    };
    let claims = match admitted {
        Ok(claims) => claims,
        Err(refusal) => {
            eprintln!("remote-control: refused a viewer: {}", refusal.code());
            return error(StatusCode::UNAUTHORIZED, refusal.code());
        }
    };
    if !snapshot.enabled() {
        return error(StatusCode::FORBIDDEN, "screen_disabled");
    }
    let handle = match service.hub.join(&snapshot.socket()).await {
        Ok(handle) => handle,
        Err(JoinError::Dial(error_)) => {
            eprintln!("remote-control: the helper is unreachable: {error_}");
            return error(StatusCode::BAD_GATEWAY, "helper_unavailable");
        }
    };
    eprintln!(
        "remote-control: viewer from node {} ({}) connected",
        claims.node, claims.wireguard_ip
    );
    let mut files = service.snapshot.clone();
    upgrade
        .max_message_size(MAX_CLIENT_MESSAGE_BYTES)
        .max_write_buffer_size(SEND_HIGH_WATER_BYTES + MAX_SCREEN_FRAME_BYTES)
        .write_buffer_size(0)
        .on_upgrade(move |socket| async move {
            let stop = async move {
                // The key or Instance that admitted this viewer changed or became invalid.
                if files.wait_for(|s| s.trust() != trust).await.is_err() {
                    std::future::pending::<()>().await;
                }
                (CLOSE_REVOKED, CLOSE_REVOKED_REASON)
            };
            pump(socket, &handle, stop, endpoint.map(|e| e.0)).await;
            // Leaves the hub: after the last viewer, the helper link goes.
            drop(handle);
            eprintln!("remote-control: viewer from node {} left", claims.node);
        })
}

/// Relays the viewer until it leaves, its queue closes or `stop` names a close code.
async fn pump(
    socket: WebSocket,
    handle: &ViewerHandle,
    stop: impl Future<Output = (u16, &'static str)>,
    endpoint: Option<Arc<Endpoint>>,
) {
    let (mut client_tx, mut client_rx) = socket.split();
    let close = {
        let (reports, feedback) = mpsc::channel(64);
        let down = udp::send(&mut client_tx, handle, endpoint, feedback);
        let up = async {
            while let Some(Ok(message)) = client_rx.next().await {
                match message {
                    Message::Text(text) => {
                        if let Ok(message) = serde_json::from_str(text.as_str()) {
                            handle.on_client(message);
                        } else if let Ok(feedback) = serde_json::from_str::<Feedback>(text.as_str())
                        {
                            let _ = reports.try_send(feedback);
                        } else {
                            handle.reply(error_text(
                                "invalid_message",
                                "not a screen client message",
                            ));
                        }
                    }
                    Message::Binary(_) => {
                        handle.reply(error_text(
                            "invalid_message",
                            "clients send JSON text messages",
                        ));
                    }
                    Message::Close(_) => break,
                    Message::Ping(_) | Message::Pong(_) => {}
                }
            }
        };
        tokio::select! {
            biased;
            close = stop => Some(close),
            close = handle.closed() => Some(close),
            () = up => None,
            close = down => close,
        }
    };
    if let Some((code, reason)) = close {
        let _ = tokio::time::timeout(
            CLOSE_TIMEOUT,
            client_tx.send(Message::Close(Some(CloseFrame {
                code,
                reason: reason.into(),
            }))),
        )
        .await;
    }
}

#[cfg(test)]
#[path = "server_tests.rs"]
mod tests;
