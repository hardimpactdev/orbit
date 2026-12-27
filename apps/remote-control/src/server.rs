//! HTTP, WebSocket and optional UDP video on port 3780.
//!
//! - `GET /.well-known/remote-control` names the node or Instance and descriptor version.
//!   An invalid or missing identity returns `503`.
//! - `GET /screen/ws`: the screen stream. `Authorization: Bearer <Hub token>` opens it; see
//!   [`crate::auth`]. The socket carries the screen protocol ([`screen_transport`]).
//!
//! | Status | Body `error` | When |
//! | --- | --- | --- |
//! | `400` | | Not a WebSocket upgrade. |
//! | `401` | [`Refusal::code`] | No token, a token the gate refuses, or missing trust or host link. |
//! | `403` | `screen_disabled` | `config.json` has the screen view off. |
//! | `502` | `helper_unavailable` | The helper's socket did not accept. |
//!
//! An open socket closes with [`CLOSE_REPLACED`](screen_transport::CLOSE_REPLACED) when a newer
//! viewer takes over, [`CLOSE_REVOKED`] when trust or host access ends,
//! [`CLOSE_SCREEN_DISABLED`](screen_transport::CLOSE_SCREEN_DISABLED) when the screen view is
//! turned off, [`CLOSE_HELPER_GONE`](screen_transport::CLOSE_HELPER_GONE) when the helper goes
//! away and [`CLOSE_TOO_SLOW`](screen_transport::CLOSE_TOO_SLOW) when the viewer does not read, or
//! sent nothing for 45 seconds.
//!
//! The host checks its WireGuard subnet and a guest checks its gateway before reading any bytes.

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
use screen_transport::{
    CLOSE_REVOKED, CLOSE_REVOKED_REASON, CLOSE_TOO_SLOW, MAX_SCREEN_FRAME_BYTES, ViewerText,
};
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
    watch::Snapshot,
};

/// The shared TCP and UDP port.
pub const PORT: u16 = 3780;
/// The descriptor's `version`.
pub const DESCRIPTOR_VERSION: u32 = 1;
/// The largest viewer message: a 1 MiB clipboard text, JSON-escaped.
const MAX_CLIENT_MESSAGE_BYTES: usize = 8 * 1024 * 1024;
/// What may wait in the WebSocket's send buffer, about two large keyframes.
const SEND_HIGH_WATER_BYTES: usize = 4 * 1024 * 1024;
/// How long a viewer may send nothing before it counts as gone. Conn pings every 15 s, also while
/// parked. A viewer that drops off the network never closes its socket, and on a still desktop
/// nothing is sent that would fail: without this it would hold the helper, and the Mac's display
/// awake, for good.
const VIEWER_SILENCE: Duration = Duration::from_secs(45);
/// How long a close frame may take to send.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// What every request needs.
#[derive(Debug)]
pub struct Service {
    pub hub: Arc<Hub>,
    pub gate: Gate,
    pub host: Option<crate::host::Access>,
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
    let socket = tokio::net::UdpSocket::bind(listener.local_addr()?)
        .await
        .inspect_err(|error| {
            crate::log!("remote-control: UDP unavailable, using WebSocket: {error}")
        })
        .ok();
    serve_bound(listener, filter, service, socket).await
}

pub(crate) async fn serve_bound(
    listener: TcpListener,
    filter: PeerFilter,
    service: Arc<Service>,
    socket: Option<tokio::net::UdpSocket>,
) -> std::io::Result<()> {
    let filter = Arc::new(filter);
    let mut app = router(service);
    if let Some(socket) = socket {
        if let Err(error) = udp::raise_send_buffer(&socket) {
            crate::log!("remote-control: cannot raise the UDP send buffer: {error}");
        }
        app = app.layer(Extension(Arc::new(Endpoint {
            socket,
            filter: filter.clone(),
        })));
    }
    let listener = Filtered {
        inner: listener,
        filter,
    };
    axum::serve(listener, app.into_make_service_with_connect_info::<Peer>()).await
}

#[derive(Clone, Copy)]
struct Peer(std::net::IpAddr);

impl axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, Filtered>> for Peer {
    fn connect_info(stream: axum::serve::IncomingStream<'_, Filtered>) -> Self {
        Self(stream.remote_addr().ip().to_canonical())
    }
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
                    crate::log!(
                        "remote-control: refused a connection from {peer}: outside allowed network"
                    );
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
                        crate::log!("remote-control: accept failed: {error}");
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
    let snapshot = service.snapshot.borrow();
    if let Some(node) = &snapshot.node {
        return match node {
            Ok(node) => {
                Json(json!({"node":node.node,"version":DESCRIPTOR_VERSION})).into_response()
            }
            Err(_) => error(StatusCode::SERVICE_UNAVAILABLE, "not_configured"),
        };
    }
    let instance = snapshot.instance.clone();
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
    axum::extract::ConnectInfo(Peer(peer)): axum::extract::ConnectInfo<Peer>,
    endpoint: Option<Extension<Arc<Endpoint>>>,
    headers: HeaderMap,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    let Ok(upgrade) = upgrade else {
        return (StatusCode::BAD_REQUEST, "Bad Request").into_response();
    };
    let snapshot = service.snapshot.borrow().clone();
    let Some(snapshot) = snapshot.current_for_admission().await else {
        return error(StatusCode::UNAUTHORIZED, "not_configured");
    };
    let trust = snapshot.trust();
    let header = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let admitted = match auth::bearer(header) {
        None => Err(Refusal::Missing),
        Some(token) => match &service.host {
            Some(host) => snapshot
                .identity()
                .ok_or(Refusal::NotConfigured)
                .and_then(|id| {
                    host.admit(&service.gate, token, &id, peer, now_ms())
                        .map(|(node, admission)| (node, Some(admission)))
                }),
            None => service
                .gate
                .admit(token, trust.as_ref(), now_ms())
                .map(|claims| (claims.node, None)),
        },
    };
    let (viewer, admission) = match admitted {
        Ok(claims) => claims,
        Err(refusal) => {
            crate::log!("remote-control: refused a viewer: {}", refusal.code());
            return error(StatusCode::UNAUTHORIZED, refusal.code());
        }
    };
    if !snapshot.enabled() {
        return error(StatusCode::FORBIDDEN, "screen_disabled");
    }
    let mut files = service.snapshot.clone();
    let identity = snapshot.identity();
    let generation = admission.as_ref().map(|a| a.generation);
    let viewer_ip = admission.as_ref().map(|a| a.peer.into());
    let mut revoked = Box::pin(async move {
        let link = async {
            match admission {
                Some(admission) => admission.revoked().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = files.wait_for(|s| s.trust() != trust || s.identity() != identity) => {}
            () = link => {}
        }
        (CLOSE_REVOKED, CLOSE_REVOKED_REASON)
    });
    let path = snapshot.socket();
    let joined = tokio::select! {
        biased;
        _ = &mut revoked => return error(StatusCode::UNAUTHORIZED, "access_revoked"),
        result = service.hub.join(&path) => result,
    };
    let handle = match joined {
        Ok(handle) => handle,
        Err(JoinError::Dial(error_)) => {
            crate::log!("remote-control: the helper is unreachable: {error_}");
            return error(StatusCode::BAD_GATEWAY, "helper_unavailable");
        }
    };
    crate::log!("remote-control: viewer from node {viewer} connected");
    upgrade
        .max_message_size(MAX_CLIENT_MESSAGE_BYTES)
        .max_write_buffer_size(SEND_HIGH_WATER_BYTES + MAX_SCREEN_FRAME_BYTES)
        .write_buffer_size(0)
        .on_upgrade(move |socket| async move {
            let _viewer = service
                .host
                .as_ref()
                .zip(generation)
                .map(|(host, generation)| host.viewing(generation, handle.id(), &viewer));
            pump(socket, &handle, revoked, endpoint.map(|e| e.0), viewer_ip).await;
            // Leaves the hub: after the last viewer, the helper link goes.
            drop(handle);
            crate::log!("remote-control: viewer from node {viewer} left");
        })
}

/// Relays the viewer until it leaves, its queue closes or `stop` names a close code.
async fn pump(
    socket: WebSocket,
    handle: &ViewerHandle,
    stop: impl Future<Output = (u16, &'static str)>,
    endpoint: Option<Arc<Endpoint>>,
    viewer_ip: Option<std::net::IpAddr>,
) {
    let (mut client_tx, mut client_rx) = socket.split();
    let close = {
        let (reports, feedback) = mpsc::channel(64);
        let down = udp::send(&mut client_tx, handle, endpoint, feedback, viewer_ip);
        let up = async {
            loop {
                let message = match tokio::time::timeout(VIEWER_SILENCE, client_rx.next()).await {
                    Ok(Some(Ok(message))) => message,
                    Ok(_) => return None,
                    Err(_) => {
                        crate::log!("remote-control: the viewer went quiet; closing it");
                        return Some((CLOSE_TOO_SLOW, "the viewer went quiet"));
                    }
                };
                match message {
                    Message::Text(text) => match ViewerText::parse(text.as_str()) {
                        Some(ViewerText::Client(message)) => handle.on_client(message),
                        Some(ViewerText::Feedback(feedback)) => {
                            let _ = reports.try_send(feedback);
                        }
                        None => handle
                            .reply(error_text("invalid_message", "not a screen client message")),
                    },
                    Message::Binary(_) => {
                        handle.reply(error_text(
                            "invalid_message",
                            "clients send JSON text messages",
                        ));
                    }
                    Message::Close(_) => return None,
                    Message::Ping(_) | Message::Pong(_) => {}
                }
            }
        };
        tokio::select! {
            biased;
            close = stop => Some(close),
            close = handle.closed() => Some(close),
            close = up => close,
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
