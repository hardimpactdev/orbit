use std::{
    convert::Infallible,
    future::Future,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context as _, Result};
use futures::TryStreamExt as _;
use http_body_util::{
    BodyExt as _, Full, LengthLimitError, Limited, StreamBody, combinators::UnsyncBoxBody,
};
use hyper::{
    HeaderMap, Request, Response, StatusCode,
    body::{Body as _, Bytes, Frame, Incoming},
    header::{self, HeaderValue},
    service::service_fn,
};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use orbit_http1_server::Limits;
use tokio::net::{TcpListener, TcpStream};

use crate::{
    CredentialDecision, CredentialVerifier, InstanceCredential, NODE_PROOF, PORT, Route, Router,
    Upstream, Upstreams, annotation_route, authorize,
    devices::{self, Caller, DeviceRoute, Devices, Refused},
    route,
    sccache::{SccacheCache, SccachePeer},
};

// Match Hub's screenshot limit and upload window.
const MAX_SCREENSHOT: usize = 8 * 1024 * 1024;
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_JSON: usize = 32 * 1024 * 1024;
/// Maximum time to read a client's JSON request body so a slow body cannot pin a connection slot.
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(30);
/// The bridge's connections: model responses stream for minutes, so only headers and request bodies have deadlines.
const LIMITS: Limits = Limits::new(512, Duration::from_secs(10));
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// A model can think for minutes before its first byte, so only a stalled router times out.
const MODEL_READ_TIMEOUT: Duration = Duration::from_secs(600);
/// A response from the Hub, the AI router or this forwarder. The clients' own error types become one.
pub(crate) type Body = UnsyncBoxBody<Bytes, std::io::Error>;
type AnnotationBody = UnsyncBoxBody<Bytes, Box<dyn std::error::Error + Send + Sync>>;

/// Conn and task runners pass these values to Claude, Codex, Grok, and Antigravity. The token is only a bridge
/// credential.
pub fn container_environment(gateway: std::net::Ipv4Addr, token: &str) -> String {
    model_environment(gateway, token, "")
}

/// Linux supplies the services line here so rendering the file needs no second copy
/// of the model credentials. Mac guests supply their own services address separately.
pub(crate) fn model_environment(
    gateway: std::net::Ipv4Addr,
    token: &str,
    services: &str,
) -> String {
    format!(
        concat!(
            "ANTHROPIC_BASE_URL=http://{gateway}:{port}\n",
            "ANTHROPIC_AUTH_TOKEN={token}\n",
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1\n",
            "DISABLE_TELEMETRY=1\n",
            "DISABLE_ERROR_REPORTING=1\n",
            "ORBIT_MODEL_KEY={token}\n",
            "GOOGLE_GEMINI_BASE_URL=http://{gateway}:{port}\n",
            "GROK_MODELS_BASE_URL=http://{gateway}:{port}/v1\n",
            "GROK_AUTH_PROVIDER_COMMAND='printf %s \"$ROUTER_TOKEN\"'\n",
            "ROUTER_TOKEN={token}\n",
            "{services}",
        ),
        gateway = gateway,
        port = PORT,
        token = token,
        services = services,
    )
}

/// The model protocol request headers we keep when replacing authentication.
fn request_headers(headers: &HeaderMap) -> HeaderMap {
    pick_headers(
        headers,
        &[
            "accept",
            "content-type",
            "anthropic-version",
            "anthropic-beta",
        ],
    )
}

/// The upstream response headers exposed to model clients.
fn response_headers(headers: &HeaderMap) -> HeaderMap {
    pick_headers(
        headers,
        &[
            "content-type",
            "cache-control",
            "retry-after",
            "x-request-id",
        ],
    )
}

fn pick_headers(headers: &HeaderMap, names: &[&'static str]) -> HeaderMap {
    let mut selected = HeaderMap::new();
    for &name in names {
        for value in headers.get_all(name) {
            selected.append(name, value.clone());
        }
    }
    selected
}

pub(crate) fn full(body: Bytes) -> Body {
    Full::new(body)
        .map_err(|error| match error {})
        .boxed_unsync()
}

fn json(status: StatusCode, body: Bytes) -> Response<Body> {
    let mut response = Response::new(full(body));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

pub(crate) fn refusal(status: StatusCode, code: &'static str) -> Response<Body> {
    json(
        status,
        Bytes::from(format!(r#"{{"error":{{"code":"{code}"}}}}"#)),
    )
}

/// The answer to a credential that admits nothing.
fn credential_refusal(decision: &CredentialDecision) -> Response<Body> {
    match decision {
        CredentialDecision::Revoked => refusal(StatusCode::UNAUTHORIZED, "model_key_revoked"),
        CredentialDecision::Unavailable => refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "model_credentials_unavailable",
        ),
        _ => refusal(StatusCode::UNAUTHORIZED, "invalid_model_key"),
    }
}

async fn read_request_body<B>(body: B, timeout: Duration) -> Result<Bytes, Response<Body>>
where
    B: hyper::body::Body<Data = Bytes>,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    match tokio::time::timeout(timeout, Limited::new(body, MAX_JSON).collect()).await {
        Ok(Ok(collected)) => Ok(collected.to_bytes()),
        Ok(Err(_)) => Err(refusal(StatusCode::BAD_REQUEST, "invalid_model_body")),
        Err(_) => {
            let mut response = refusal(StatusCode::REQUEST_TIMEOUT, "request_body_timeout");
            response
                .headers_mut()
                .insert(header::CONNECTION, HeaderValue::from_static("close"));
            Err(response)
        }
    }
}

fn authorization(headers: &HeaderMap) -> Option<&str> {
    if let Some(value) = headers.get(header::AUTHORIZATION) {
        let (scheme, key) = value.to_str().ok()?.split_once(' ')?;
        return scheme.eq_ignore_ascii_case("bearer").then_some(key);
    }
    headers
        .get("x-api-key")
        .or_else(|| headers.get("x-goog-api-key"))?
        .to_str()
        .ok()
}

/// The Instance a presented credential claims to belong to, before anyone confirms it.
fn claimed(headers: &HeaderMap) -> Option<(InstanceCredential, String)> {
    let credential = InstanceCredential::new(authorization(headers)?.to_owned());
    let container = format!("instance-{}", credential.instance_id()?);
    Some((credential, container))
}

/// What the door may do at the moment of a request. It holds no NATS key: the agent answers these facts.
pub struct BridgeState {
    /// Model forwarding is independent of the annotation and device routes.
    pub models: bool,
    /// The Hub's private endpoint, for the annotation and device routes.
    pub origin: Option<SocketAddr>,
    /// The agent-signed proof of the node, for the same routes.
    pub proof: String,
}

impl std::fmt::Debug for BridgeState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BridgeState")
            .field("models", &self.models)
            .finish_non_exhaustive()
    }
}

type StateReader = Arc<dyn Fn() -> crate::Pending<'static, Option<BridgeState>> + Send + Sync>;

/// The bridge HTTP server. It sends model requests straight to the AI router with the node's own key, and annotation and
/// device requests to the Hub.
pub struct Forwarder {
    /// The Hub's word on a credential, for the requests the Hub answers.
    credentials: Arc<dyn CredentialVerifier>,
    /// The node's own word on a credential, for model requests.
    upstreams: Arc<dyn Upstreams>,
    state: StateReader,
    models: reqwest::Client,
    annotations: Client<HttpConnector, AnnotationBody>,
    peers: Option<PeerResolver>,
    /// Absent on a door that serves no device routes.
    devices: Option<Devices>,
    /// The compiler cache and who may use it. Absent on a door that serves none.
    sccache: Option<(SccacheCache, SccacheResolver)>,
}

/// What a node knows about the container behind a bridge peer address, read from its live container state.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PeerIdentity {
    /// The one live container that holds the address.
    Container(String),
    /// No live container holds the address, or more than one claims it.
    Unknown,
    /// The node could not read its container state.
    Unavailable,
}

/// A boxed lookup of [`PeerIdentity`] for a bridge peer address.
pub type PeerLookup = Pin<Box<dyn Future<Output = PeerIdentity> + Send>>;

/// Answers which container holds a bridge peer address, at the time of the request.
type PeerResolver = Arc<dyn Fn(IpAddr) -> PeerLookup + Send + Sync>;

/// A boxed lookup of [`SccachePeer`] for a bridge peer address.
pub type SccacheLookup = Pin<Box<dyn Future<Output = SccachePeer> + Send>>;

/// Answers whether a bridge peer address may use the compiler cache, at the time of the request.
type SccacheResolver = Arc<dyn Fn(IpAddr) -> SccacheLookup + Send + Sync>;

/// Refuses a request whose credential names a container other than the one that sent it.
fn bind_peer(container: &str, address: IpAddr, peer: &PeerIdentity) -> Option<Response<Body>> {
    let (status, reason) = match peer {
        PeerIdentity::Container(owner) if owner == container => return None,
        PeerIdentity::Container(_) => (StatusCode::FORBIDDEN, "model_key_mismatch"),
        PeerIdentity::Unknown => (StatusCode::FORBIDDEN, "model_peer_unknown"),
        PeerIdentity::Unavailable => (StatusCode::SERVICE_UNAVAILABLE, "model_peer_unavailable"),
    };
    tracing::warn!(peer = %address, claimed_instance = container, reason, "model peer refused");
    Some(refusal(status, reason))
}

impl std::fmt::Debug for Forwarder {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Forwarder").finish_non_exhaustive()
    }
}

impl Forwarder {
    /// Constructs the services door. `upstreams` admits a model request and names the AI router for it, `credentials` admits
    /// a request the Hub answers, and `state` tells what the door may do now. The door needs no secret of its own.
    ///
    /// # Errors
    ///
    /// Returns an error if the client for the AI router cannot be built, such as without system root certificates.
    pub fn new(
        credentials: impl CredentialVerifier + 'static,
        upstreams: impl Upstreams + 'static,
        state: impl Fn() -> crate::Pending<'static, Option<BridgeState>> + Send + Sync + 'static,
    ) -> Result<Self> {
        let mut connector = HttpConnector::new();
        connector.set_connect_timeout(Some(CONNECT_TIMEOUT));
        Ok(Self {
            credentials: Arc::new(credentials),
            upstreams: Arc::new(upstreams),
            state: Arc::new(state),
            // System roots, no host proxy and no redirect, so the node's key goes nowhere else.
            models: orbit_http::hardened_client(CONNECT_TIMEOUT, MODEL_READ_TIMEOUT)
                .build()
                .context("build the AI router client")?,
            annotations: Client::builder(TokioExecutor::new()).build(connector),
            peers: None,
            devices: None,
            sccache: None,
        })
    }

    /// Binds every request to the container that holds its bridge peer address: `resolve` answers that container from
    /// live state, and a request is admitted only when its key names that same container.
    #[must_use]
    pub fn with_peer_identity(
        mut self,
        resolve: impl Fn(IpAddr) -> PeerLookup + Send + Sync + 'static,
    ) -> Self {
        self.peers = Some(Arc::new(resolve));
        self
    }

    /// Serves the device routes too: the Macs an Instance's agents may use, and typed operations on their devices.
    #[must_use]
    pub fn with_devices(mut self) -> Self {
        self.devices = Some(Devices::new());
        self
    }

    /// Serves the node's compiler cache at `/sccache/<key>` to the peers `resolve` allows, each in the bucket it names.
    /// `sccache` sends no credential, so the bridge address decides alone. The route needs neither the agent nor model forwarding.
    #[must_use]
    pub fn with_sccache(
        mut self,
        cache: SccacheCache,
        resolve: impl Fn(IpAddr) -> SccacheLookup + Send + Sync + 'static,
    ) -> Self {
        self.sccache = Some((cache, Arc::new(resolve)));
        self
    }

    /// Serves the bridge listener, restricting clients to the actual Instance subnet. A refused client never takes one
    /// of the [`LIMITS`] connection slots. The admitted peer address goes with each of the connection's requests, so
    /// [`Forwarder::with_peer_identity`] can bind it to the credential's container.
    ///
    /// # Errors
    ///
    /// Returns an error if the listener can no longer accept connections; transient `accept` errors back off.
    pub async fn serve(
        self,
        listener: TcpListener,
        allowed: impl Fn(IpAddr) -> bool,
    ) -> std::io::Result<()> {
        self.serve_until(listener, allowed, None, std::future::pending())
            .await
    }

    /// The bridge gateway itself may only probe readiness. Other clients still
    /// pass the subnet check before taking a slot and authenticate per request.
    ///
    /// # Errors
    ///
    /// Returns a fatal accept error if the listener becomes unusable.
    pub async fn serve_until(
        self,
        listener: TcpListener,
        allowed: impl Fn(IpAddr) -> bool,
        gateway: Option<IpAddr>,
        shutdown: impl Future<Output = ()>,
    ) -> std::io::Result<()> {
        if let Some((cache, _)) = &self.sccache {
            let cache = cache.clone();
            // Requests wait for the count, readiness does not.
            tokio::task::spawn_blocking(move || cache.reconcile());
        }
        let forwarder = Arc::new(self);
        orbit_http1_server::serve(
            listener,
            LIMITS.drain_on_replacement(),
            |_: &TcpStream, peer: &SocketAddr| {
                let peer = peer.ip();
                (Some(peer) == gateway || allowed(peer)).then_some(peer)
            },
            |peer| {
                let forwarder = Arc::clone(&forwarder);
                service_fn(move |request: Request<Incoming>| {
                    let forwarder = Arc::clone(&forwarder);
                    async move {
                        let response = if Some(peer) == gateway {
                            if request.method() == hyper::Method::GET
                                && request.uri() == "/_orbit/ready"
                            {
                                Response::new(full(Bytes::from(format!(
                                    "orbit-proxy {}",
                                    std::process::id()
                                ))))
                            } else {
                                refusal(StatusCode::NOT_FOUND, "model_route_not_found")
                            }
                        } else {
                            forwarder.forward(request, peer).await
                        };
                        Ok::<_, Infallible>(response)
                    }
                })
            },
            shutdown,
        )
        .await
    }

    /// The credential a request presents, and the container it names. One that names another container than the one holding
    /// the peer address is refused before it is checked (`#418`).
    async fn claimant(
        &self,
        headers: &HeaderMap,
        peer: IpAddr,
    ) -> Result<(InstanceCredential, String), Response<Body>> {
        let (credential, container) = claimed(headers)
            .ok_or_else(|| refusal(StatusCode::UNAUTHORIZED, "invalid_model_key"))?;
        if let Some(resolve) = &self.peers
            && let Some(refused) = bind_peer(&container, peer, &resolve(peer).await)
        {
            return Err(refused);
        }
        Ok((credential, container))
    }

    /// The Instance behind a request the Hub answers, once the Hub verified its credential.
    async fn vouched(&self, headers: &HeaderMap, peer: IpAddr) -> Result<i64, Response<Body>> {
        let (credential, container) = self.claimant(headers, peer).await?;
        match self.credentials.verify(&credential).await {
            CredentialDecision::Verified { instance_id, .. }
                if container == format!("instance-{instance_id}") =>
            {
                Ok(instance_id)
            }
            decision => Err(credential_refusal(&decision)),
        }
    }

    /// The AI router for a model request, while the node admits its credential.
    async fn router(&self, credential: &InstanceCredential) -> Result<Router, Response<Body>> {
        match self.upstreams.upstream(credential).await {
            Upstream::Direct(router) => Ok(router),
            Upstream::Unrouted => Err(refusal(
                StatusCode::SERVICE_UNAVAILABLE,
                "model_router_unavailable",
            )),
            Upstream::Refused(decision) => Err(credential_refusal(&decision)),
        }
    }

    async fn forward_device(
        &self,
        devices: &Devices,
        route: DeviceRoute,
        headers: &HeaderMap,
        peer: IpAddr,
        body: Incoming,
        caller: Caller,
    ) -> Response<Body> {
        let answer = match route {
            DeviceRoute::Nodes => devices.nodes(&caller).await,
            DeviceRoute::Operate(node) => {
                let read = Limited::new(body, devices::MAX_REQUEST).collect();
                let body = match tokio::time::timeout(BODY_READ_TIMEOUT, read).await {
                    Ok(Ok(body)) => body.to_bytes(),
                    Ok(Err(_)) => {
                        return refusal(StatusCode::BAD_REQUEST, "devices.request_invalid");
                    }
                    Err(_) => return refusal(StatusCode::REQUEST_TIMEOUT, "request_body_timeout"),
                };
                match devices.turn(&caller, &node, &body).await {
                    Ok(turn) => {
                        // The body and the turn can take a while. The credential must still hold now.
                        if let Err(refused) = self.vouched(headers, peer).await {
                            return refused;
                        }
                        devices.run(&caller, &node, turn).await
                    }
                    Err(refused) => Err(refused),
                }
            }
        };
        match answer {
            Ok(body) => json(StatusCode::OK, body.into()),
            Err(Refused(status, code)) => refusal(status, code),
        }
    }

    async fn forward_annotation(
        &self,
        parts: hyper::http::request::Parts,
        body: Incoming,
        caller: Caller,
    ) -> Response<Body> {
        let Caller {
            instance: id,
            origin,
            proof,
        } = caller;
        let Some(path) = parts.uri.path_and_query() else {
            return refusal(StatusCode::NOT_FOUND, "model_route_not_found");
        };
        let upload = parts.method == hyper::Method::PUT;
        let (limit, deadline) = if upload {
            (MAX_SCREENSHOT, UPLOAD_TIMEOUT)
        } else {
            (MAX_JSON, BODY_READ_TIMEOUT)
        };
        let too_large = || {
            refusal(
                StatusCode::PAYLOAD_TOO_LARGE,
                if upload {
                    "annotation_asset.too_large"
                } else {
                    "invalid_model_body"
                },
            )
        };
        // Incoming knows the exact length for fixed-length requests.
        if usize::try_from(body.size_hint().lower()).unwrap_or(usize::MAX) > limit {
            return too_large();
        }

        // Hyper drives the body on its connection task. Track a local limit failure
        // separately from a broken Hub connection, and never relay guest trailers.
        let exceeded = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&exceeded);
        let data = Limited::new(body, limit)
            .into_data_stream()
            .inspect_err(move |err| flag.store(err.is::<LengthLimitError>(), Ordering::Relaxed))
            .map_ok(Frame::data);
        let mut upstream = Request::new(StreamBody::new(data).boxed_unsync());
        let Ok(uri) = format!("http://{origin}{path}").parse() else {
            return refusal(StatusCode::SERVICE_UNAVAILABLE, "model_relay_unavailable");
        };
        *upstream.uri_mut() = uri;
        *upstream.method_mut() = parts.method;
        let headers = upstream.headers_mut();
        *headers = pick_headers(
            &parts.headers,
            &[
                "content-type",
                "content-length",
                "transfer-encoding",
                "accept",
                "idempotency-key",
            ],
        );
        headers.insert(NODE_PROOF, proof);
        headers.insert("x-orbit-instance", HeaderValue::from(id));
        let response =
            match tokio::time::timeout(deadline, self.annotations.request(upstream)).await {
                Ok(Ok(response)) => response,
                Ok(Err(_)) if exceeded.load(Ordering::Relaxed) => return too_large(),
                Ok(Err(_)) => return refusal(StatusCode::BAD_GATEWAY, "model_relay_unavailable"),
                Err(_) => return refusal(StatusCode::REQUEST_TIMEOUT, "request_body_timeout"),
            };
        let (mut output, body) = response.into_parts();
        output.headers = pick_headers(
            &output.headers,
            &[
                "content-type",
                "content-length",
                "cache-control",
                "retry-after",
                "x-request-id",
            ],
        );
        Response::from_parts(output, body.map_err(std::io::Error::other).boxed_unsync())
    }

    /// Sends the request to the AI router with the node's key in place of the Instance's credential, and streams the answer
    /// back.
    async fn forward_model(
        &self,
        parts: hyper::http::request::Parts,
        body: Bytes,
        route: Route,
        router: &Router,
    ) -> Response<Body> {
        let unavailable = || refusal(StatusCode::BAD_GATEWAY, "model_router_unavailable");
        let Some(path) = parts.uri.path_and_query() else {
            return refusal(StatusCode::NOT_FOUND, "model_route_not_found");
        };
        // Only the protocol headers go along, so the Instance's own credential never does.
        let mut headers = request_headers(&parts.headers);
        if authorize(&mut headers, route, &parts.uri, router.key.expose()).is_err() {
            return unavailable();
        }
        let mut request = self
            .models
            .request(parts.method, format!("{}{path}", router.url))
            .headers(headers);
        if route != Route::Models {
            request = request.body(body);
        }
        let response = match request.send().await {
            Ok(response) => response,
            Err(error) => {
                tracing::warn!(error = %error.without_url(), "the AI router did not answer");
                return unavailable();
            }
        };
        let status = response.status();
        // The router refused the node's key, or sends it elsewhere. The Instance can do nothing about either.
        if status.is_redirection()
            || matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
        {
            tracing::warn!(%status, "the AI router refused the node");
            return unavailable();
        }
        let headers = response_headers(response.headers());
        // The body keeps its known length, so a reply of a fixed length stays one and is not sent in chunks.
        let body = reqwest::Body::from(response)
            .map_err(|error| std::io::Error::other(error.without_url()))
            .boxed_unsync();
        let mut output = Response::new(body);
        *output.status_mut() = status;
        *output.headers_mut() = headers;
        output
    }

    async fn sccache(
        &self,
        parts: &hyper::http::request::Parts,
        key: &str,
        body: Incoming,
        peer: IpAddr,
    ) -> Response<Body> {
        let Some((cache, resolve)) = &self.sccache else {
            return refusal(StatusCode::NOT_FOUND, "sccache_not_configured");
        };
        match resolve(peer).await {
            SccachePeer::Allowed(bucket) if parts.uri.query().is_none() => {
                cache.serve(bucket, &parts.method, key, body).await
            }
            SccachePeer::Allowed(_) => refusal(StatusCode::BAD_REQUEST, "invalid_sccache_key"),
            SccachePeer::Denied => {
                tracing::warn!(%peer, "compiler cache peer refused");
                refusal(StatusCode::FORBIDDEN, "sccache_peer_refused")
            }
            SccachePeer::Unavailable => {
                refusal(StatusCode::SERVICE_UNAVAILABLE, "sccache_peer_unavailable")
            }
        }
    }

    async fn forward(&self, request: Request<Incoming>, peer: IpAddr) -> Response<Body> {
        let (parts, body) = request.into_parts();
        // Before the agent is asked for anything: a build goes on while it restarts.
        if let Some(key) = parts.uri.path().strip_prefix("/sccache/") {
            return self.sccache(&parts, key, body, peer).await;
        }
        let device = self.devices.as_ref().and_then(|devices| {
            devices::route(&parts.method, &parts.uri).map(|route| (devices, route))
        });
        // The routes the door forwards to the Hub for one Instance, whatever model forwarding does.
        let vouched = device.is_some() || annotation_route(&parts.method, &parts.uri);
        let Some(state) = (self.state)().await else {
            return refusal(StatusCode::SERVICE_UNAVAILABLE, "model_relay_unavailable");
        };
        if vouched {
            let instance = match self.vouched(&parts.headers, peer).await {
                Ok(instance) => instance,
                Err(refused) => return refused,
            };
            let (Some(origin), Ok(mut proof)) = (state.origin, HeaderValue::from_str(&state.proof))
            else {
                return refusal(StatusCode::SERVICE_UNAVAILABLE, "model_relay_unavailable");
            };
            proof.set_sensitive(true);
            let caller = Caller {
                instance,
                origin,
                proof,
            };
            return match device {
                Some((devices, route)) => {
                    self.forward_device(devices, route, &parts.headers, peer, body, caller)
                        .await
                }
                None => self.forward_annotation(parts, body, caller).await,
            };
        }
        if !state.models {
            return refusal(StatusCode::NOT_FOUND, "model_route_not_found");
        }
        self.model(parts, body, peer)
            .await
            .unwrap_or_else(|refused| refused)
    }

    async fn model(
        &self,
        parts: hyper::http::request::Parts,
        body: Incoming,
        peer: IpAddr,
    ) -> Result<Response<Body>, Response<Body>> {
        let (credential, _) = self.claimant(&parts.headers, peer).await?;
        self.router(&credential).await?;
        let route = route(&parts.method, &parts.uri)
            .ok_or_else(|| refusal(StatusCode::NOT_FOUND, "model_route_not_found"))?;
        let body = if route == Route::Models {
            Bytes::new()
        } else {
            read_request_body(body, BODY_READ_TIMEOUT).await?
        };
        // The body can take a while. The credential must still hold now, and the key must be the present one.
        let router = self.router(&credential).await?;
        Ok(self.forward_model(parts, body, route, &router).await)
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::io;
    use std::time::Duration;

    use hyper::{Request, StatusCode, body::Incoming, service::service_fn};
    use orbit_http1_server::Limits;
    use tokio::net::{TcpListener, TcpStream};

    use super::{json, read_request_body};

    async fn write_all_raw(stream: &TcpStream, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            stream.writable().await.expect("writable");
            match stream.try_write(bytes) {
                Ok(n) => bytes = &bytes[n..],
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                Err(err) => panic!("write failed: {err}"),
            }
        }
    }

    async fn read_to_end_raw(stream: &TcpStream) -> String {
        let mut out = Vec::new();
        let mut buf = [0_u8; 1024];
        loop {
            stream.readable().await.expect("readable");
            match stream.try_read(&mut buf) {
                Ok(0) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                Err(err) => panic!("read failed: {err}"),
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    #[tokio::test]
    async fn slow_request_body_returns_408_and_releases_connection_slot() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("local addr");
        let body_timeout = Duration::from_millis(200);
        tokio::spawn(orbit_http1_server::serve(
            listener,
            Limits::new(1, Duration::from_secs(5)),
            |_: &TcpStream, _: &_| Some(()),
            move |()| {
                service_fn(move |request: Request<Incoming>| async move {
                    let response = match read_request_body(request.into_body(), body_timeout).await
                    {
                        Ok(body) => json(StatusCode::OK, body),
                        Err(response) => response,
                    };
                    Ok::<_, Infallible>(response)
                })
            },
            std::future::pending(),
        ));

        // Client 1 sends valid headers promising a 100-byte body and stalls mid-body.
        let slow = TcpStream::connect(address).await.expect("connect slow");
        write_all_raw(
            &slow,
            b"POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nContent-Length: 100\r\n\r\n{\"model\":\"",
        )
        .await;

        let response = tokio::time::timeout(Duration::from_secs(5), read_to_end_raw(&slow))
            .await
            .expect("slow request body did not time out");
        assert!(
            response.starts_with("HTTP/1.1 408 Request Timeout"),
            "{response}"
        );
        assert!(
            response.to_ascii_lowercase().contains("connection: close"),
            "{response}"
        );
        assert!(
            response.contains(r#"{"error":{"code":"request_body_timeout"}}"#),
            "{response}"
        );
        drop(slow);

        // Once the slow client timed out and closed, the single slot is free for the next client.
        let fast = TcpStream::connect(address).await.expect("connect fast");
        write_all_raw(
            &fast,
            b"POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
        )
        .await;
        let fast_response = tokio::time::timeout(Duration::from_secs(5), read_to_end_raw(&fast))
            .await
            .expect("fast client timed out waiting for freed slot");
        assert!(
            fast_response.starts_with("HTTP/1.1 200 OK"),
            "{fast_response}"
        );
        assert!(fast_response.ends_with("{}"), "{fast_response}");
    }

    #[test]
    fn a_placeholder_is_bound_to_the_container_that_holds_the_peer_address() {
        use super::{PeerIdentity, bind_peer};
        let address = "10.1.0.4".parse().unwrap();
        let status =
            |peer: &PeerIdentity| bind_peer("instance-7", address, peer).map(|r| r.status());
        assert_eq!(status(&PeerIdentity::Container("instance-7".into())), None);
        assert_eq!(
            status(&PeerIdentity::Container("instance-8".into())),
            Some(StatusCode::FORBIDDEN)
        );
        assert_eq!(status(&PeerIdentity::Unknown), Some(StatusCode::FORBIDDEN));
        assert_eq!(
            status(&PeerIdentity::Unavailable),
            Some(StatusCode::SERVICE_UNAVAILABLE)
        );
    }

    /// Serves a forwarder on loopback whose peer address always resolves to `owner`, for a node that holds no access state
    /// yet: a request that passes the identity binding stops at `model_credentials_unavailable`.
    async fn bound_forwarder(owner: Option<super::PeerIdentity>) -> std::net::SocketAddr {
        struct Hub;
        impl crate::CredentialVerifier for Hub {
            fn verify<'a>(
                &'a self,
                _: &'a crate::InstanceCredential,
            ) -> crate::Pending<'a, crate::CredentialDecision> {
                panic!("a model request never asks the Hub")
            }
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("local addr");
        let access = std::sync::Arc::<crate::Access>::default();
        let forwarder = super::Forwarder::new(Hub, access, || {
            Box::pin(std::future::ready(Some(super::BridgeState {
                models: true,
                origin: None,
                proof: "proof".into(),
            })))
        })
        .expect("forwarder");
        let forwarder = match owner {
            None => forwarder,
            Some(owner) => forwarder.with_peer_identity(move |peer| {
                assert!(peer.is_loopback(), "{peer}");
                let owner = owner.clone();
                Box::pin(async move { owner })
            }),
        };
        tokio::spawn(forwarder.serve(listener, |_| true));
        address
    }

    async fn ask(address: std::net::SocketAddr, container: &str) -> String {
        let token = crate::placeholder("seed", container);
        let stream = TcpStream::connect(address).await.expect("connect");
        let body = r#"{"model":"claude-x"}"#;
        let request = format!(
            "POST /v1/messages HTTP/1.1\r\nHost: bridge\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        write_all_raw(&stream, request.as_bytes()).await;
        tokio::time::timeout(Duration::from_secs(5), read_to_end_raw(&stream))
            .await
            .expect("answer")
    }

    fn refused(response: &str, status: &str, code: &str) {
        assert!(response.starts_with(status), "{response}");
        assert!(
            response.ends_with(&format!(r#"{{"error":{{"code":"{code}"}}}}"#)),
            "{response}"
        );
    }

    #[tokio::test]
    async fn a_container_presenting_its_own_placeholder_passes_the_peer_binding() {
        let owner = super::PeerIdentity::Container("instance-7".into());
        let address = bound_forwarder(Some(owner)).await;
        refused(
            &ask(address, "instance-7").await,
            "HTTP/1.1 503",
            "model_credentials_unavailable",
        );
    }

    #[tokio::test]
    async fn a_container_presenting_another_containers_placeholder_is_refused() {
        let owner = super::PeerIdentity::Container("instance-8".into());
        let address = bound_forwarder(Some(owner)).await;
        refused(
            &ask(address, "instance-7").await,
            "HTTP/1.1 403",
            "model_key_mismatch",
        );
    }

    #[tokio::test]
    async fn a_peer_address_no_live_container_holds_is_refused() {
        let address = bound_forwarder(Some(super::PeerIdentity::Unknown)).await;
        refused(
            &ask(address, "instance-7").await,
            "HTTP/1.1 403",
            "model_peer_unknown",
        );
        let address = bound_forwarder(Some(super::PeerIdentity::Unavailable)).await;
        refused(
            &ask(address, "instance-7").await,
            "HTTP/1.1 503",
            "model_peer_unavailable",
        );
    }

    #[tokio::test]
    async fn without_a_peer_resolver_a_placeholder_is_not_bound_to_an_address() {
        let address = bound_forwarder(None).await;
        refused(
            &ask(address, "instance-8").await,
            "HTTP/1.1 503",
            "model_credentials_unavailable",
        );
    }
}

#[cfg(test)]
#[path = "http_issued_tests.rs"]
mod issued_tests;

#[cfg(test)]
#[path = "http_direct_tests.rs"]
mod direct_tests;
