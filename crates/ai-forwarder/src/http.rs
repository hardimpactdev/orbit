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
    HeaderMap, Method, Request, Response, StatusCode, Uri,
    body::{Body as _, Bytes, Frame, Incoming},
    header::{self, HeaderValue},
    http::uri::PathAndQuery,
    service::service_fn,
};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use orbit_http1_server::Limits;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::watch,
};

use crate::{
    CredentialDecision, CredentialVerifier, InstanceCredential, NODE_PROOF, PORT, RELAY_PATH,
    Route, Router, Snapshot, TaskGuardClient, TaskGuardDecision, TaskGuards, Upstream, Upstreams,
    annotation_route, authenticate, authorize,
    devices::{self, Caller, DeviceRoute, Devices, Refused},
    route,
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
/// A model can think for minutes before its first byte, so only a stalled router times out. As the Hub's relay does.
const MODEL_READ_TIMEOUT: Duration = Duration::from_secs(600);
/// A response from the Hub, the AI router or this forwarder. The clients' own error types become one.
type Body = UnsyncBoxBody<Bytes, std::io::Error>;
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
pub fn request_headers(headers: &HeaderMap) -> HeaderMap {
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
pub fn response_headers(headers: &HeaderMap) -> HeaderMap {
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

fn full(body: Bytes) -> Body {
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

fn refusal(status: StatusCode, code: &'static str) -> Response<Body> {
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

/// The Instance a request's placeholder names, when its HMAC verifies and the node still holds that Instance.
fn admitted<'a>(
    seed: &str,
    live: Option<&IdentityCheck>,
    headers: &'a HeaderMap,
) -> Option<&'a str> {
    authorization(headers)
        .and_then(|token| authenticate(seed, token))
        .filter(|container| live.is_none_or(|live| live(container)))
}

/// How a forwarder tells which Instance a presented model key belongs to.
enum Authentication {
    /// A stateless placeholder, an HMAC of the container under the node's NATS seed.
    Seed(String),
    /// A random per-Instance credential the Hub issued and records, so the Hub alone admits or revokes it.
    Issued(Arc<dyn CredentialVerifier>),
}

/// The Instance an issued credential claims to belong to, before the Hub confirms it.
fn claimed(headers: &HeaderMap) -> Option<(InstanceCredential, String)> {
    let credential = InstanceCredential::new(authorization(headers)?.to_owned());
    let container = format!("instance-{}", credential.instance_id()?);
    Some((credential, container))
}

/// The `model` of a JSON inference request body.
///
/// The relay forwards the body as it came, and an upstream may match JSON keys case-insensitively (Go's
/// `encoding/json` takes the last key that case-folds to a field name). So the body must hold exactly one top-level
/// key that case-folds to `model`, spelled `model`; otherwise the guard could check one model while the upstream runs
/// another.
fn request_model(body: &[u8]) -> Option<String> {
    struct Model;
    impl<'de> serde::de::Visitor<'de> for Model {
        type Value = Option<String>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a JSON object")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut model = None;
            let mut ambiguous = false;
            while let Some(key) = map.next_key::<String>()? {
                if !key.chars().flat_map(char::to_lowercase).eq("model".chars()) {
                    map.next_value::<serde::de::IgnoredAny>()?;
                } else if key != "model" || model.is_some() {
                    ambiguous = true;
                    map.next_value::<serde::de::IgnoredAny>()?;
                } else {
                    model = Some(map.next_value::<String>()?);
                }
            }
            Ok(model.filter(|_| !ambiguous))
        }
    }
    let mut input = serde_json::Deserializer::from_slice(body);
    let model = serde::Deserializer::deserialize_map(&mut input, Model).ok()?;
    input.end().ok()?;
    model
}

/// The model lists the upstream answers: the `OpenAI` list `data[].id`, and Codex's catalogue `models[].slug` for
/// `?client_version=`.
const MODEL_LISTS: [(&str, &str); 2] = [("data", "id"), ("models", "slug")];

/// Keeps the entries of an upstream model list whose model `allowed` accepts, and every other field as it came. Refuses a
/// body that is not a JSON object with at least one list from [`MODEL_LISTS`], or whose list holds an entry without its
/// model name.
fn filter_models(body: &[u8], allowed: impl Fn(&str) -> bool) -> Option<Vec<u8>> {
    let mut list: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(body).ok()?;
    let mut found = false;
    for (field, name) in MODEL_LISTS {
        let Some(entries) = list.get_mut(field) else {
            continue;
        };
        let entries = entries.as_array_mut()?;
        let models = entries
            .iter()
            .map(|entry| {
                entry
                    .get(name)
                    .and_then(serde_json::Value::as_str)
                    .map(&allowed)
            })
            .collect::<Option<Vec<bool>>>()?;
        let mut keep = models.into_iter();
        entries.retain(|_| keep.next().unwrap_or(false));
        found = true;
    }
    found.then(|| serde_json::to_vec(&list).ok()).flatten()
}

/// Linux obtains these facts from the agent without access to the node's NATS key.
pub struct BridgeState {
    /// Model forwarding is independent of the annotation and device routes.
    pub models: bool,
    /// Absent on disconnect and when model forwarding is disabled.
    pub guards: Option<Snapshot>,
    /// Private Hub endpoint published with the internet policy.
    pub origin: Option<SocketAddr>,
    /// Agent-signed proof read from the protected proxy directory.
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

/// The bridge HTTP server. The published policy is withdrawn on NATS disconnect.
pub struct Forwarder {
    authentication: Authentication,
    proof: HeaderValue,
    snapshot: watch::Receiver<Option<Snapshot>>,
    task_guards: Arc<dyn TaskGuards>,
    relay: Client<HttpConnector, Full<Bytes>>,
    /// Absent on a door that sends every model request through the Hub's relay.
    direct: Option<Direct>,
    annotations: Client<HttpConnector, AnnotationBody>,
    body_read_timeout: Duration,
    live: Option<IdentityCheck>,
    peers: Option<PeerResolver>,
    bridge: Option<StateReader>,
    /// Absent on a door that serves no device routes.
    devices: Option<Devices>,
}

/// The way to the AI router that leaves the Hub out.
struct Direct {
    upstreams: Arc<dyn Upstreams>,
    client: reqwest::Client,
}

/// What a presented credential is for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    /// A model request, which the node can admit and send itself.
    Models,
    /// A request the Hub answers: annotations and devices.
    Hub,
}

/// Where an admitted model request goes next.
enum Hop<'a> {
    /// To the AI router with the node's own key, for this credential.
    Direct(&'a InstanceCredential),
    /// To the relay of the Hub at this address.
    Relay(SocketAddr),
}

/// A request whose credential was admitted.
struct Admitted {
    container: String,
    /// The Hub tagged the container as guarded.
    guarded: bool,
    /// The credential the node admitted itself, for a request that goes straight to the AI router. The Hub verified any
    /// other, and relays its model requests.
    direct: Option<InstanceCredential>,
}

/// Tells whether the Instance identity behind an authenticated placeholder still exists on this node.
type IdentityCheck = Arc<dyn Fn(&str) -> bool + Send + Sync>;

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

/// Refuses a request whose placeholder names a container other than the one that sent it.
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
    /// Constructs a node HTTP forwarder that admits seed placeholders ([`crate::placeholder`]).
    ///
    /// # Errors
    ///
    /// The node proof must be a valid HTTP header.
    pub fn new(
        seed: String,
        proof: &str,
        snapshot: watch::Receiver<Option<Snapshot>>,
        task_guards: TaskGuardClient,
    ) -> Result<Self> {
        Self::with(
            Authentication::Seed(seed),
            proof,
            snapshot,
            Arc::new(task_guards),
        )
    }

    /// Constructs a node's HTTP forwarder that admits only the Hub-issued per-Instance credentials the Hub
    /// confirms on each request, so a revoked credential is refused at once, also after the forwarder restarts or the
    /// node's NATS seed changes. The node's seed never admits a request.
    ///
    /// # Errors
    ///
    /// The node proof must be a valid HTTP header.
    pub fn issued(
        credentials: impl CredentialVerifier + 'static,
        proof: &str,
        snapshot: watch::Receiver<Option<Snapshot>>,
        task_guards: TaskGuardClient,
    ) -> Result<Self> {
        Self::with(
            Authentication::Issued(Arc::new(credentials)),
            proof,
            snapshot,
            Arc::new(task_guards),
        )
    }

    fn with(
        authentication: Authentication,
        proof: &str,
        snapshot: watch::Receiver<Option<Snapshot>>,
        task_guards: Arc<dyn TaskGuards>,
    ) -> Result<Self> {
        let mut proof = HeaderValue::from_str(proof).context("invalid model forwarder proof")?;
        proof.set_sensitive(true);
        let mut connector = HttpConnector::new();
        connector.set_connect_timeout(Some(CONNECT_TIMEOUT));
        let annotations = Client::builder(TokioExecutor::new()).build(connector.clone());
        let relay = Client::builder(TokioExecutor::new()).build(connector);
        Ok(Self {
            authentication,
            proof,
            snapshot,
            task_guards,
            relay,
            direct: None,
            annotations,
            body_read_timeout: BODY_READ_TIMEOUT,
            live: None,
            peers: None,
            bridge: None,
            devices: None,
        })
    }

    /// Construct the services door with per-request authorization through the
    /// local agent. No node secret is needed to bind or probe the listener.
    ///
    /// # Errors
    ///
    /// Returns an error if the proof header cannot be initialized.
    pub fn bridge(
        credentials: impl CredentialVerifier + 'static,
        tasks: impl TaskGuards + 'static,
        read: impl Fn() -> crate::Pending<'static, Option<BridgeState>> + Send + Sync + 'static,
    ) -> Result<Self> {
        let mut door = Self::with(
            Authentication::Issued(Arc::new(credentials)),
            "",
            watch::channel(None).1,
            Arc::new(tasks),
        )?;
        door.bridge = Some(Arc::new(read));
        Ok(door)
    }

    /// Refuses a placeholder whose Instance `live` no longer accepts, even though its HMAC is valid. A node that
    /// registers its Instances uses this to revoke a placeholder when the Instance is destroyed. An issued credential
    /// needs no such check: the Hub refuses it once the Instance is gone or revoked.
    #[must_use]
    pub fn with_identity_check(
        mut self,
        live: impl Fn(&str) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.live = Some(Arc::new(live));
        self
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

    /// Sends model requests straight to the AI router once `upstreams` answers with the node's router key. Until then the
    /// Hub verifies and relays them. Annotation and device requests always go to the Hub, which verifies them.
    ///
    /// # Errors
    ///
    /// Returns an error if the client for the AI router cannot be built, such as without system root certificates.
    pub fn with_direct(mut self, upstreams: impl Upstreams + 'static) -> Result<Self> {
        self.direct = Some(Direct {
            upstreams: Arc::new(upstreams),
            // As the Hub reaches the router: system roots, no host proxy and no redirect, so the key goes nowhere else.
            client: orbit_http::hardened_client(CONNECT_TIMEOUT, MODEL_READ_TIMEOUT)
                .build()
                .context("build the AI router client")?,
        });
        Ok(self)
    }

    /// Serves the device routes too: the Macs an Instance's agents may use, and typed operations on their devices.
    #[must_use]
    pub fn with_devices(mut self) -> Self {
        self.devices = Some(Devices::new());
        self
    }

    /// Serves the bridge listener, restricting clients to the actual Instance subnet. A refused client never takes one
    /// of the [`LIMITS`] connection slots. The admitted peer address goes with each of the connection's requests, so
    /// [`Forwarder::with_peer_identity`] can bind it to the placeholder's container.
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

    /// The container a request's key belongs to and whether the Hub tagged it as guarded. A key that names another
    /// container than the one holding the peer address is refused before its credential is checked (`#418`). A node with
    /// a router key admits model requests itself, and the Hub is never asked about one it refuses.
    async fn authenticate(
        &self,
        headers: &HeaderMap,
        peer: IpAddr,
        purpose: Purpose,
    ) -> Result<Admitted, Response<Body>> {
        let invalid = || refusal(StatusCode::UNAUTHORIZED, "invalid_model_key");
        let (container, credential) = match &self.authentication {
            Authentication::Seed(seed) => {
                let container = admitted(seed, self.live.as_ref(), headers).ok_or_else(invalid)?;
                (container.to_owned(), None)
            }
            Authentication::Issued(hub) => {
                let (credential, container) = claimed(headers).ok_or_else(invalid)?;
                (container, Some((hub, credential)))
            }
        };
        if let Some(resolve) = &self.peers
            && let Some(refused) = bind_peer(&container, peer, &resolve(peer).await)
        {
            return Err(refused);
        }
        let Some((hub, credential)) = credential else {
            return Ok(Admitted {
                container,
                guarded: false,
                direct: None,
            });
        };
        if purpose == Purpose::Models
            && let Some(direct) = &self.direct
        {
            match direct.upstreams.upstream(&credential).await {
                Upstream::Relay => {}
                Upstream::Direct { guarded, .. } => {
                    return Ok(Admitted {
                        container,
                        guarded,
                        direct: Some(credential),
                    });
                }
                Upstream::Refused(decision) => return Err(credential_refusal(&decision)),
            }
        }
        match hub.verify(&credential).await {
            CredentialDecision::Verified {
                instance_id,
                guarded,
            } if container == format!("instance-{instance_id}") => Ok(Admitted {
                container,
                guarded,
                direct: None,
            }),
            decision => Err(credential_refusal(&decision)),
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
                let body = match tokio::time::timeout(self.body_read_timeout, read).await {
                    Ok(Ok(body)) => body.to_bytes(),
                    Ok(Err(_)) => {
                        return refusal(StatusCode::BAD_REQUEST, "devices.request_invalid");
                    }
                    Err(_) => return refusal(StatusCode::REQUEST_TIMEOUT, "request_body_timeout"),
                };
                match devices.turn(&caller, &node, &body).await {
                    Ok(turn) => {
                        // The body and the turn can take a while. The credential must still hold now.
                        if let Err(refused) = self.authenticate(headers, peer, Purpose::Hub).await {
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
            (MAX_JSON, self.body_read_timeout)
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

    /// Sends the request through the Hub's relay, which adds the Hub's own router key.
    async fn relay_model(
        &self,
        method: Method,
        target: &str,
        mut headers: HeaderMap,
        body: Bytes,
        proof: HeaderValue,
    ) -> Result<Response<Body>, Response<Body>> {
        let mut upstream = Request::new(Full::new(body));
        *upstream.uri_mut() = target
            .parse()
            .map_err(|_| refusal(StatusCode::SERVICE_UNAVAILABLE, "model_relay_unavailable"))?;
        *upstream.method_mut() = method;
        headers.insert(NODE_PROOF, proof);
        *upstream.headers_mut() = headers;
        let response = self
            .relay
            .request(upstream)
            .await
            .map_err(|_| refusal(StatusCode::BAD_GATEWAY, "model_relay_unavailable"))?;
        Ok(response.map(|body| body.map_err(std::io::Error::other).boxed_unsync()))
    }

    /// Sends the request to the AI router with the node's key. `credential` was admitted before the body arrived and the
    /// guards answered, and either can take a while: it must still hold now, and the key must be the present one.
    async fn direct_model(
        &self,
        credential: &InstanceCredential,
        method: Method,
        path: &PathAndQuery,
        mut headers: HeaderMap,
        body: Bytes,
    ) -> Result<Response<Body>, Response<Body>> {
        let unavailable = || refusal(StatusCode::BAD_GATEWAY, "model_router_unavailable");
        let Some(direct) = &self.direct else {
            return Err(unavailable());
        };
        let router = match direct.upstreams.upstream(credential).await {
            Upstream::Direct { router, .. } => router,
            Upstream::Refused(decision) => return Err(credential_refusal(&decision)),
            // The node just lost its state with its connection, and with it the word on this credential.
            Upstream::Relay => return Err(credential_refusal(&CredentialDecision::Unavailable)),
        };
        let uri = Uri::from(path.clone());
        let Some(route) = route(&method, &uri) else {
            return Err(refusal(StatusCode::NOT_FOUND, "model_route_not_found"));
        };
        authorize(&mut headers, &route, &uri, router.key.expose()).map_err(|_| unavailable())?;
        let Router { url, .. } = &router;
        let mut request = direct
            .client
            .request(method, format!("{url}{path}"))
            .headers(headers);
        if route != Route::Models {
            request = request.body(body);
        }
        let response = request.send().await.map_err(|error| {
            tracing::warn!(error = %error.without_url(), "the AI router did not answer");
            unavailable()
        })?;
        let status = response.status();
        // The router refused the node's key, or sends it elsewhere. The Instance can do nothing about either.
        if status.is_redirection()
            || matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
        {
            tracing::warn!(%status, "the AI router refused the node");
            return Err(unavailable());
        }
        let headers = response.headers().clone();
        // The body keeps its known length, so a reply of a fixed length stays one and is not sent in chunks.
        let body = reqwest::Body::from(response)
            .map_err(|error| std::io::Error::other(error.without_url()))
            .boxed_unsync();
        let mut output = Response::new(body);
        *output.status_mut() = status;
        *output.headers_mut() = headers;
        Ok(output)
    }

    async fn forward(&self, request: Request<Incoming>, peer: IpAddr) -> Response<Body> {
        let (parts, body) = request.into_parts();
        let annotation = annotation_route(&parts.method, &parts.uri);
        let device = self.devices.as_ref().and_then(|devices| {
            devices::route(&parts.method, &parts.uri).map(|route| (devices, route))
        });
        // The routes the door forwards for one Instance, whatever model forwarding does.
        let vouched = annotation || device.is_some();
        let purpose = if vouched {
            Purpose::Hub
        } else {
            Purpose::Models
        };
        let mut proof = self.proof.clone();
        let state = if let Some(read) = &self.bridge {
            let Some(state) = read().await else {
                return refusal(StatusCode::SERVICE_UNAVAILABLE, "model_relay_unavailable");
            };
            if !vouched && !state.models {
                return refusal(StatusCode::NOT_FOUND, "model_route_not_found");
            }
            let Ok(value) = HeaderValue::from_str(&state.proof) else {
                return refusal(StatusCode::SERVICE_UNAVAILABLE, "model_relay_unavailable");
            };
            proof = value;
            proof.set_sensitive(true);
            Some(state)
        } else {
            None
        };
        let Admitted {
            container,
            guarded: verified_tag,
            direct,
        } = match self.authenticate(&parts.headers, peer, purpose).await {
            Ok(admitted) => admitted,
            Err(refused) => return refused,
        };
        let container = container.as_str();
        let guards = state.as_ref().and_then(|s| s.guards.as_ref());
        if vouched {
            let origin = guards
                .or(self.snapshot.borrow().as_ref())
                .map_or_else(|| state.as_ref().and_then(|s| s.origin), |s| s.origin);
            let Some(instance) = container
                .strip_prefix("instance-")
                .and_then(|id| id.parse::<i64>().ok())
                .filter(|&id| id > 0)
            else {
                return refusal(StatusCode::UNAUTHORIZED, "invalid_model_key");
            };
            let Some(origin) = origin else {
                return refusal(StatusCode::SERVICE_UNAVAILABLE, "model_relay_unavailable");
            };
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
        let Some(route) = route(&parts.method, &parts.uri) else {
            return refusal(StatusCode::NOT_FOUND, "model_route_not_found");
        };
        let body = if route == Route::Models {
            Bytes::new()
        } else {
            match read_request_body(body, self.body_read_timeout).await {
                Ok(body) => body,
                Err(response) => return response,
            }
        };
        let model = match route {
            Route::Models => None,
            Route::Gemini(model) => Some(model.to_owned()),
            Route::JsonModel => {
                let Some(model) = request_model(&body).filter(|model| !model.is_empty()) else {
                    return refusal(StatusCode::BAD_REQUEST, "model_required");
                };
                Some(model)
            }
        };
        let Some(path) = parts.uri.path_and_query() else {
            return refusal(StatusCode::NOT_FOUND, "model_route_not_found");
        };
        let (hop, guarded) = {
            let current = self.snapshot.borrow();
            let Some(snapshot) = guards.or(current.as_ref()) else {
                return refusal(StatusCode::SERVICE_UNAVAILABLE, "model_guards_unavailable");
            };
            let guarded = verified_tag || snapshot.guards.tagged(container);
            if model
                .as_ref()
                .is_some_and(|model| !snapshot.guards.allows(container, model))
            {
                return refusal(StatusCode::FORBIDDEN, "model_not_allowed");
            }
            let hop = match (&direct, snapshot.origin) {
                (Some(credential), _) => Hop::Direct(credential),
                (None, Some(origin)) => Hop::Relay(origin),
                (None, None) => {
                    return refusal(StatusCode::SERVICE_UNAVAILABLE, "model_relay_unavailable");
                }
            };
            (hop, guarded)
        };
        let task_models = match self.task_guards.check(container, model.as_deref()).await {
            // A guarded container never sees an unfiltered model list: its guard is missing, so nothing is known.
            TaskGuardDecision::Allow if guarded && route == Route::Models => {
                return refusal(StatusCode::SERVICE_UNAVAILABLE, "model_guards_unavailable");
            }
            TaskGuardDecision::Allow => None,
            TaskGuardDecision::Filter { models } if route == Route::Models => Some(models),
            TaskGuardDecision::ModelDenied => {
                return refusal(StatusCode::FORBIDDEN, "model_not_allowed");
            }
            TaskGuardDecision::QuotaExceeded => {
                return refusal(StatusCode::TOO_MANY_REQUESTS, "model_quota_exceeded");
            }
            TaskGuardDecision::InstanceDenied => {
                return refusal(StatusCode::FORBIDDEN, "model_instance_refused");
            }
            _ => return refusal(StatusCode::SERVICE_UNAVAILABLE, "model_guards_unavailable"),
        };
        // Only the protocol headers go along, so the Instance's own credential never does.
        let headers = request_headers(&parts.headers);
        let sent = match hop {
            Hop::Direct(credential) => {
                self.direct_model(credential, parts.method, path, headers, body)
                    .await
            }
            Hop::Relay(origin) => {
                let target = format!("http://{origin}{RELAY_PATH}{path}");
                self.relay_model(parts.method, &target, headers, body, proof)
                    .await
            }
        };
        let response = match sent {
            Ok(response) => response,
            Err(refused) => return refused,
        };
        let (mut output, body) = response.into_parts();
        output.headers = response_headers(&output.headers);
        if route != Route::Models || output.status != StatusCode::OK {
            return Response::from_parts(output, body);
        }
        let Ok(body) = Limited::new(body, MAX_JSON).collect().await else {
            return refusal(StatusCode::BAD_GATEWAY, "invalid_model_list");
        };
        let filtered = {
            let current = self.snapshot.borrow();
            let Some(snapshot) = guards.or(current.as_ref()) else {
                return refusal(StatusCode::SERVICE_UNAVAILABLE, "model_guards_unavailable");
            };
            filter_models(&body.to_bytes(), |model| {
                snapshot.guards.allows(container, model)
                    && task_models
                        .as_ref()
                        .is_none_or(|models| models.contains(model))
            })
        };
        match filtered {
            Some(body) => json(StatusCode::OK, body.into()),
            None => refusal(StatusCode::BAD_GATEWAY, "invalid_model_list"),
        }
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

    use serde_json::{Value, json as value};

    use super::{filter_models, json, read_request_body, request_model};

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
    fn a_placeholder_is_admitted_only_while_its_instance_is_live() {
        let token = crate::placeholder("seed", "instance-7");
        let mut headers = hyper::HeaderMap::new();
        headers.insert(
            hyper::header::AUTHORIZATION,
            format!("Bearer {token}").parse().expect("header"),
        );
        let live: super::IdentityCheck = std::sync::Arc::new(|id| id == "instance-7");
        let gone: super::IdentityCheck = std::sync::Arc::new(|_| false);
        assert_eq!(super::admitted("seed", None, &headers), Some("instance-7"));
        assert_eq!(
            super::admitted("seed", Some(&live), &headers),
            Some("instance-7")
        );
        assert_eq!(super::admitted("seed", Some(&gone), &headers), None);
        assert_eq!(super::admitted("other", Some(&live), &headers), None);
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

    /// Serves a forwarder on loopback whose peer address always resolves to `owner`, with no guard snapshot yet: a
    /// request that passes the identity binding stops at `model_guards_unavailable`, before any task guard or relay.
    async fn bound_forwarder(owner: Option<super::PeerIdentity>) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("local addr");
        // No NATS server: the client only exists, and no request here reaches the task guard.
        let client = async_nats::ConnectOptions::new()
            .retry_on_initial_connect()
            .connect("nats://127.0.0.1:1")
            .await
            .expect("client");
        let (_current, snapshot) = tokio::sync::watch::channel(None);
        let forwarder = super::Forwarder::new(
            "seed".into(),
            "proof",
            snapshot,
            crate::TaskGuardClient::new(client, "orbit", "node-1"),
        )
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
            "model_guards_unavailable",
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

    /// macOS sets no peer resolver: its placeholders stay governed by the identity check alone.
    #[tokio::test]
    async fn without_a_peer_resolver_a_placeholder_is_not_bound_to_an_address() {
        let address = bound_forwarder(None).await;
        refused(
            &ask(address, "instance-8").await,
            "HTTP/1.1 503",
            "model_guards_unavailable",
        );
    }

    #[test]
    fn request_model_reads_the_one_model_key() {
        assert_eq!(
            request_model(br#"{"model":"claude","messages":[{"model":"x"}],"stream":true}"#)
                .as_deref(),
            Some("claude")
        );
        assert_eq!(
            request_model(br#"{"mod\u0065l":"claude"}"#).as_deref(),
            Some("claude")
        );
    }

    #[test]
    fn request_model_refuses_keys_an_upstream_could_read_instead() {
        for body in [
            &br#"{"model":"allowed","MODEL":"denied"}"#[..],
            br#"{"Model":"denied","model":"allowed"}"#,
            br#"{"model":"allowed","model":"denied"}"#,
            br#"{"mOdEl":"denied"}"#,
            br#"{"model":"allowed","mod\u0045l":"denied"}"#,
        ] {
            assert_eq!(
                request_model(body),
                None,
                "{}",
                String::from_utf8_lossy(body)
            );
        }
    }

    #[test]
    fn request_model_needs_one_json_object_with_a_string_model() {
        for body in [
            &br#"{"model":7}"#[..],
            b"{}",
            br#"["model"]"#,
            br#"{"model":"a"} {"model":"b"}"#,
            b"",
        ] {
            assert_eq!(
                request_model(body),
                None,
                "{}",
                String::from_utf8_lossy(body)
            );
        }
    }

    fn filtered(body: &Value, allowed: &[&str]) -> Option<Value> {
        let body = serde_json::to_vec(body).expect("JSON");
        filter_models(&body, |model| allowed.contains(&model))
            .map(|kept| serde_json::from_slice(&kept).expect("filtered JSON"))
    }

    #[test]
    fn filter_models_keeps_allowed_openai_entries_with_their_fields() {
        let list = value!({"object": "list", "data": [
            {"id": "gpt-6.3-astra", "owned_by": "openai"},
            {"id": "claude-x", "owned_by": "anthropic"},
        ]});
        assert_eq!(
            filtered(&list, &["gpt-6.3-astra"]),
            Some(
                value!({"object": "list", "data": [{"id": "gpt-6.3-astra", "owned_by": "openai"}]})
            )
        );
    }

    #[test]
    fn filter_models_keeps_allowed_codex_catalogue_entries_by_slug() {
        let catalogue = value!({"models": [
            {"slug": "gpt-6.3-astra", "display_name": "GPT-6.3 Astra", "priority": 1},
            {"slug": "gpt-6.2-astra", "display_name": "GPT-6.2 Astra", "priority": 2},
        ]});
        assert_eq!(
            filtered(&catalogue, &["gpt-6.3-astra"]),
            Some(value!({"models": [
                {"slug": "gpt-6.3-astra", "display_name": "GPT-6.3 Astra", "priority": 1},
            ]}))
        );
        assert_eq!(filtered(&catalogue, &[]), Some(value!({"models": []})));
    }

    #[test]
    fn filter_models_refuses_bodies_that_name_no_model_list() {
        for body in [
            value!({"object": "list"}),
            value!({"data": {"id": "x"}}),
            value!({"models": [{"id": "x"}]}),
            value!({"data": [{"id": 7}]}),
            value!({"data": [{"id": "x"}, "y"]}),
            value!(["x"]),
        ] {
            assert_eq!(filtered(&body, &["x"]), None, "{body}");
        }
        assert_eq!(filter_models(b"not json", |_| true), None);
    }
}

#[cfg(test)]
#[path = "http_issued_tests.rs"]
mod issued_tests;

#[cfg(test)]
#[path = "http_direct_tests.rs"]
mod direct_tests;
