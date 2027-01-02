//! The device relay ([`orbit_proto::device_relay`]): the one way from another node to this Mac's device tools.
//!
//! It listens on the Mac's WireGuard address only, and only while Simulators are on. Each connection carries one request
//! or stream with a Hub token of its own ([`admission`]). People reach the engine's allow-listed streams of one named
//! device ([`vendor`]); people and agents send the typed operations ([`typed`]). Nothing a client sends chooses an
//! address, a command or a path, and no credential crosses the relay in either direction.
//!
//! Nobody new gets in while the tunnel that the address is on does not lead to where the agent reaches its Hub now, which
//! changes while the relay listens: the agent goes from NATS to the message bus, and the bus goes elsewhere. So each
//! request asks for itself, once its token counts.
//!
//! A connection ends the moment the grant it was admitted under does: the Hub drops its viewer, Simulators or agents go
//! off, the Mac gets another identity, or the tools stop, as they do at logout. It is cut at the socket, so a client that
//! stopped reading cannot hold it open.
mod admission;
mod tools;
mod typed;
mod vendor;

use std::{
    collections::HashMap,
    convert::Infallible,
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
    task::{Context, Poll},
    time::Duration,
};

use http_body_util::{BodyExt as _, Full, combinators::BoxBody};
use hyper::{
    HeaderMap, Method, Request, Response, StatusCode,
    body::{Bytes, Incoming},
    header::{self, HeaderValue},
    service::service_fn,
};
use orbit_http1_server::{Accept, Limits, Slot, serve_with_slot};
use orbit_proto::{
    device_relay::{self, DevicePlatform},
    host_link::Identity,
    state::DevicePlatformStatus,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
};
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

use super::{super::host_remote_control, Supervisor};
pub(super) use admission::Need;

/// How often the relay looks again for an address it cannot listen on yet.
const LISTEN_RETRY: Duration = Duration::from_secs(5);
/// Streams included. Each connection holds its place until it ends.
const MAX_CONNECTIONS: usize = 256;
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);

type BoxError = Box<dyn std::error::Error + Send + Sync>;
type Body = BoxBody<Bytes, BoxError>;

/// Whether an address belongs to this Mac's Orbit tunnel now, and the tunnel leads to the Hub. It may block.
type Tunnel = Arc<dyn Fn(Ipv4Addr) -> Result<(), String> + Send + Sync>;

/// Asks `tunnel` for `ip`.
async fn on_tunnel(tunnel: &Tunnel, ip: Ipv4Addr) -> Result<(), String> {
    let tunnel = Arc::clone(tunnel);
    tokio::task::spawn_blocking(move || tunnel(ip))
        .await
        .unwrap_or_else(|err| Err(err.to_string()))
}

/// Why the relay refuses a request: a status and a stable code. Neither says more about a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Refused(StatusCode, &'static str);

const INVALID: Refused = Refused(StatusCode::BAD_REQUEST, "devices.request_invalid");
const TOKEN: Refused = Refused(StatusCode::UNAUTHORIZED, "devices.token_refused");
const SCOPE: Refused = Refused(StatusCode::FORBIDDEN, "devices.scope_required");
const AGENTS: Refused = Refused(StatusCode::FORBIDDEN, "devices.agents_not_allowed");
const NOT_FOUND: Refused = Refused(StatusCode::NOT_FOUND, "devices.route_not_found");
const METHOD: Refused = Refused(StatusCode::METHOD_NOT_ALLOWED, "devices.method_not_allowed");
const ENGINE: Refused = Refused(StatusCode::BAD_GATEWAY, "devices.engine_unavailable");
const UNAVAILABLE: Refused = Refused(StatusCode::SERVICE_UNAVAILABLE, "devices.unavailable");

impl Refused {
    fn response(self) -> Response<Body> {
        let body = serde_json::json!({"error": {"code": self.1}}).to_string();
        let mut response = Response::new(whole(body));
        *response.status_mut() = self.0;
        let headers = response.headers_mut();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        response
    }
}

fn whole(body: impl Into<Bytes>) -> Body {
    Full::new(body.into())
        .map_err(|never: Infallible| match never {})
        .boxed()
}

pub(in crate::macos) struct Relay {
    devices: Arc<Supervisor>,
    /// Whose screen and devices the Hub revoked. One drop covers both.
    peers: Arc<host_remote_control::Supervisor>,
    port: u16,
    spent: Mutex<admission::Spent>,
    /// Where each device's typed actions wait for their turn.
    lines: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

/// One admitted connection, as its handler sees it.
struct Admitted {
    relay: Arc<Relay>,
    permit: admission::Grant,
    /// Done once the grant ended or the client left.
    cut: CancellationToken,
    slot: Slot,
}

impl Relay {
    pub(in crate::macos) fn new(
        devices: Arc<Supervisor>,
        peers: Arc<host_remote_control::Supervisor>,
    ) -> Arc<Self> {
        Self::at(devices, peers, device_relay::PORT)
    }

    pub(super) fn at(
        devices: Arc<Supervisor>,
        peers: Arc<host_remote_control::Supervisor>,
        port: u16,
    ) -> Arc<Self> {
        Arc::new(Self {
            devices,
            peers,
            port,
            spent: Mutex::default(),
            lines: Mutex::default(),
        })
    }

    /// Serves until dropped, while the Hub's order names where: without its identity the relay listens nowhere. `admits`
    /// says whether an address belongs to this Mac's Orbit tunnel now, and may block. It is asked before the relay listens
    /// and again for each request.
    pub(in crate::macos) async fn run(
        self: Arc<Self>,
        admits: impl Fn(Ipv4Addr) -> Result<(), String> + Send + Sync + 'static,
    ) {
        let tunnel: Tunnel = Arc::new(admits);
        let mut access = self.devices.access();
        loop {
            let Ok(identity) = access
                .wait_for(Option::is_some)
                .await
                .map(|access| access.as_ref().map(|access| access.identity.clone()))
            else {
                return;
            };
            let Some(identity) = identity else { continue };
            let moved = {
                let mut access = access.clone();
                let identity = identity.clone();
                async move {
                    let same = |now: &Option<super::Access>| {
                        now.as_ref().is_some_and(|now| now.identity == identity)
                    };
                    let _ = access.wait_for(|now| !same(now)).await;
                }
            };
            tokio::pin!(moved);
            let listener = tokio::select! {
                () = &mut moved => continue,
                listener = self.listen(&identity, &tunnel) => listener,
            };
            tracing::info!("the device relay listens on the Mac's WireGuard address");
            let on = (Arc::clone(&tunnel), identity.target.wireguard_ip);
            if let Err(err) = Arc::clone(&self).serve(listener, on, moved).await {
                tracing::warn!(%err, "the device relay stopped listening; trying again");
            }
        }
    }

    /// Listens once the address is there. The tunnel can come up after the order, or move.
    async fn listen(&self, identity: &Identity, tunnel: &Tunnel) -> TcpListener {
        let ip = identity.target.wireguard_ip;
        let mut waiting = false;
        loop {
            let listener = match on_tunnel(tunnel, ip).await {
                Ok(()) => TcpListener::bind((ip, self.port))
                    .await
                    .map_err(|err| err.to_string()),
                Err(why) => Err(why),
            };
            match listener {
                Ok(listener) => return listener,
                Err(why) if !waiting => {
                    tracing::info!(%why, "the device relay waits for the Mac's WireGuard address");
                    waiting = true;
                }
                Err(_) => {}
            }
            tokio::time::sleep(LISTEN_RETRY).await;
        }
    }

    async fn serve(
        self: Arc<Self>,
        listener: TcpListener,
        on: (Tunnel, Ipv4Addr),
        shutdown: impl Future<Output = ()>,
    ) -> io::Result<()> {
        let limits = Limits::new(MAX_CONNECTIONS, HEADER_TIMEOUT)
            .one_request_per_connection()
            .with_upgrades();
        serve_with_slot(
            Listener(listener),
            limits,
            |stream: &Cut, peer: &SocketAddr| match peer.ip() {
                IpAddr::V4(peer) => Some((peer, stream.cut.clone())),
                IpAddr::V6(_) => None,
            },
            move |(peer, cut), slot| {
                let (relay, on) = (Arc::clone(&self), on.clone());
                service_fn(move |request| {
                    let (relay, on, cut) = (Arc::clone(&relay), on.clone(), cut.clone());
                    let slot = slot.clone();
                    async move {
                        let answer = tokio::select! {
                            biased;
                            () = cut.cancelled() => Err(UNAVAILABLE),
                            answer = relay.answer(request, peer, &on, &cut, slot) => answer,
                        };
                        Ok::<_, Infallible>(answer.unwrap_or_else(Refused::response))
                    }
                })
            },
            shutdown,
        )
        .await
    }

    async fn answer(
        self: Arc<Self>,
        request: Request<Incoming>,
        peer: Ipv4Addr,
        (tunnel, ip): &(Tunnel, Ipv4Addr),
        cut: &CancellationToken,
        slot: Slot,
    ) -> Result<Response<Body>, Refused> {
        let upgrade = websocket(request.headers());
        let vendor = match request.uri().path() {
            device_relay::PATH => None,
            _ => Some(vendor::route(request.method(), request.uri(), upgrade)?),
        };
        let need = vendor.as_ref().map_or(Need::Typed, |route| route.need);
        let token = bearer(request.headers());
        // Only who may come in makes this Mac look at its tunnel, and a token that is refused for the tunnel stays good.
        self.would_admit(token, peer, need)?;
        on_tunnel(tunnel, *ip).await.map_err(|why| {
            tracing::warn!(%peer, %why, "the device relay admits nobody now");
            UNAVAILABLE
        })?;
        let permit = self.admit(token, peer, need)?;
        let admitted = Admitted {
            relay: self,
            permit: permit.grant(),
            cut: cut.clone(),
            slot,
        };
        // Watches the grant for as long as the connection lasts, whatever the connection waits for.
        let cut = cut.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = cut.cancelled() => {}
                () = permit.ended() => cut.cancel(),
            }
        });
        match vendor {
            Some(route) => admitted.forward(route, request).await,
            None => admitted.open_typed(request),
        }
    }

    /// Whether `platform`'s SDK and the tools are ready.
    fn ready(&self, platform: DevicePlatform) -> bool {
        let platforms = self.devices.platforms().unwrap_or_default();
        let status = match platform {
            DevicePlatform::Ios => platforms.ios,
            DevicePlatform::Android => platforms.android,
        };
        status == Some(DevicePlatformStatus::Ready)
    }

    fn line(&self, device: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut lines = self.lines.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(lines.entry(device.into()).or_default())
    }
}

fn websocket(headers: &HeaderMap) -> bool {
    headers
        .get(header::UPGRADE)
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"websocket"))
}

/// The one bearer of a request. A second `Authorization` header makes it unusable.
fn bearer(headers: &HeaderMap) -> Option<&str> {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let value = values.next().filter(|_| values.next().is_none())?;
    let (scheme, token) = value.to_str().ok()?.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then_some(token)
}

/// What a WebSocket client must send, and its key.
fn handshake(method: &Method, headers: &HeaderMap) -> Result<HeaderValue, Refused> {
    let version = headers.get(header::SEC_WEBSOCKET_VERSION);
    headers
        .get(header::SEC_WEBSOCKET_KEY)
        .filter(|_| {
            method == Method::GET && websocket(headers) && version.is_some_and(|v| v == "13")
        })
        .cloned()
        .ok_or(INVALID)
}

fn switching(accept: HeaderValue) -> Response<Body> {
    let mut response = Response::new(whole(Bytes::new()));
    *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    let headers = response.headers_mut();
    headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
    headers.insert(header::SEC_WEBSOCKET_ACCEPT, accept);
    response
}

/// Accepts connections that can be cut.
struct Listener(TcpListener);

impl Accept for Listener {
    type Stream = Cut;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> io::Result<(Cut, SocketAddr)> {
        let (stream, peer) = self.0.accept().await?;
        // Input and small frames must not wait for more.
        stream.set_nodelay(true)?;
        Ok((Cut::new(stream), peer))
    }
}

/// A client's socket. It fails every read and write once `cut` is done, and is done itself when it closes.
struct Cut {
    stream: TcpStream,
    cut: CancellationToken,
    ended: Pin<Box<WaitForCancellationFutureOwned>>,
}

impl Cut {
    fn new(stream: TcpStream) -> Self {
        let cut = CancellationToken::new();
        Self {
            stream,
            ended: Box::pin(cut.clone().cancelled_owned()),
            cut,
        }
    }

    fn poll_ended(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        match self.ended.as_mut().poll(cx) {
            Poll::Ready(()) => Err(io::ErrorKind::ConnectionAborted.into()),
            Poll::Pending => Ok(()),
        }
    }
}

impl Drop for Cut {
    fn drop(&mut self) {
        self.cut.cancel();
    }
}

impl AsyncRead for Cut {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.poll_ended(cx)?;
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Cut {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.poll_ended(cx)?;
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_ended(cx)?;
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}
