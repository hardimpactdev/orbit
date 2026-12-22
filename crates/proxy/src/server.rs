//! HTTP/1.1 forward and `CONNECT` tunneling server for [`crate`].

use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http::header::{self, HeaderName};
use http::{HeaderMap, Method, Request, Response, StatusCode, Uri};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt as _, Empty, Full};
use hyper::body::{Body, Frame, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use orbit_http1_server::{Limits, Slot};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

use crate::policy::{
    CheckedHost, DenyReason, DomainMode, DomainPolicy, Ipv4Cidr, PolicyMap, UpstreamProxy,
    check_target_host, filter_resolved_addrs, normalize_host,
};

/// Default timeout for opening an upstream TCP connection or parent `CONNECT` handshake.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum time to wait for a client's HTTP request headers on a connection.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Default cap on concurrently served client connections (each `CONNECT` tunnel holds one).
pub const DEFAULT_MAX_CONNECTIONS: usize = 1024;

/// Resolves hostnames and opens TCP connections to validated socket addresses.
///
/// Production callers use [`SystemDialer`]. Tests may provide a custom implementation to route
/// validated global IPv4 addresses to local loopback listeners while exercising the full
/// validation pipeline.
pub trait Dialer: Send + Sync + 'static {
    /// Resolves `host:port` to candidate socket addresses. Called at most once per request.
    fn resolve(
        &self,
        host: String,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send + '_>>;

    /// Connects directly to an already-validated socket address.
    fn connect(
        &self,
        addr: SocketAddr,
    ) -> Pin<Box<dyn Future<Output = io::Result<TcpStream>> + Send + '_>>;
}

/// Default production [`Dialer`] backed by Tokio's resolver and `TcpStream::connect`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemDialer;

impl Dialer for SystemDialer {
    fn resolve(
        &self,
        host: String,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send + '_>> {
        Box::pin(async move {
            let addrs = tokio::net::lookup_host((host.as_str(), port)).await?;
            Ok(addrs.collect())
        })
    }

    fn connect(
        &self,
        addr: SocketAddr,
    ) -> Pin<Box<dyn Future<Output = io::Result<TcpStream>> + Send + '_>> {
        Box::pin(TcpStream::connect(addr))
    }
}

/// Runtime configuration for the proxy server.
#[derive(Debug, Clone)]
pub struct Config {
    /// Local socket address to bind (typically `<bridge-gw>:3128`).
    pub listen: SocketAddr,
    /// Only clients whose source IP falls inside this IPv4 subnet are accepted.
    pub client_cidr: Ipv4Cidr,
    /// Optional upstream plain HTTP parent proxy for nested nodes without direct WAN access.
    pub upstream_proxy: Option<UpstreamProxy>,
    /// Private TLDs rejected before DNS resolution.
    pub private_tlds: Vec<String>,
    /// Root-managed directory containing the owner list and its revision.
    pub owner_dir: std::path::PathBuf,
    /// Persistent, root-managed directory containing the last accepted policy.
    pub policy_dir: std::path::PathBuf,
    /// Extensible in-memory per-Instance domain policy map.
    pub policies: PolicyMap,
    /// Domain allow-list mismatches are refused by default.
    pub domain_mode: DomainMode,
    /// Timeout applied to upstream TCP connections and parent `CONNECT` handshakes.
    pub connect_timeout: Duration,
    /// How many client connections are served at once; further clients wait in the listen backlog.
    pub max_connections: usize,
}

impl Config {
    /// Builds a configuration with Orbit's default private TLDs, an empty [`PolicyMap`],
    /// [`DEFAULT_CONNECT_TIMEOUT`] and [`DEFAULT_MAX_CONNECTIONS`].
    pub fn new(listen: SocketAddr, client_cidr: Ipv4Cidr) -> Self {
        Self {
            listen,
            client_cidr,
            upstream_proxy: None,
            private_tlds: crate::policy::DEFAULT_PRIVATE_TLDS
                .iter()
                .map(|tld| (*tld).to_owned())
                .collect(),
            owner_dir: "/run/orbit-proxy".into(),
            policy_dir: "/var/lib/orbit-proxy".into(),
            policies: crate::policy::empty_policy_map(),
            domain_mode: DomainMode::Enforce,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            max_connections: DEFAULT_MAX_CONNECTIONS,
        }
    }
}

struct SharedState {
    client_cidr: Ipv4Cidr,
    upstream_proxy: Option<UpstreamProxy>,
    private_tlds: Vec<String>,
    owner_dir: std::path::PathBuf,
    policy_dir: std::path::PathBuf,
    policies: PolicyMap,
    domain_mode: DomainMode,
    snapshot: std::sync::Mutex<crate::policy::Loaded>,
    connect_timeout: Duration,
    dialer: Arc<dyn Dialer>,
}

impl SharedState {
    fn log_target(&self, uri: &Uri) -> String {
        match self.domain_mode {
            DomainMode::Enforce => uri.to_string(),
            // The Mac job records hosts only. URLs can contain signed paths or query strings.
            DomainMode::LogOnly => uri.host().unwrap_or("-").to_owned(),
        }
    }
}

/// Runs the proxy until `shutdown` resolves, serving connections accepted from `listener`.
///
/// # Errors
///
/// Log-only mode needs direct address validation and cannot use a parent proxy.
/// Returns the `accept` error once the listener can no longer accept connections. Transient
/// `accept` errors (file descriptor exhaustion, aborted connections) back off and keep serving.
pub async fn serve_listener(
    listener: TcpListener,
    config: Config,
    dialer: Arc<dyn Dialer>,
    shutdown: impl Future<Output = ()>,
) -> io::Result<()> {
    if config.domain_mode == DomainMode::LogOnly && config.upstream_proxy.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "log-only egress requires direct dialing",
        ));
    }
    let mut snapshot = crate::policy::Loaded::default();
    snapshot.refresh(&config.policy_dir, &config.policies)?;
    let state = Arc::new(SharedState {
        client_cidr: config.client_cidr,
        upstream_proxy: config.upstream_proxy,
        private_tlds: config.private_tlds,
        owner_dir: config.owner_dir,
        policy_dir: config.policy_dir,
        policies: config.policies,
        domain_mode: config.domain_mode,
        snapshot: std::sync::Mutex::new(snapshot),
        connect_timeout: config.connect_timeout,
        dialer,
    });

    let limits = Limits::new(config.max_connections, HEADER_READ_TIMEOUT)
        .with_upgrades()
        .drain_on_replacement();
    let admit = |_: &TcpStream, peer: &SocketAddr| {
        if state.client_cidr.contains(peer.ip()) {
            Some(peer.ip())
        } else {
            log_deny(peer.ip(), "-", "-", DenyReason::ClientNotInCidr);
            None
        }
    };
    let make_service = |client_ip: IpAddr, slot: Slot| {
        let state = Arc::clone(&state);
        service_fn(move |req: Request<Incoming>| {
            let state = Arc::clone(&state);
            let slot = slot.clone();
            async move {
                Ok::<_, std::convert::Infallible>(handle_request(req, client_ip, state, slot).await)
            }
        })
    };
    orbit_http1_server::serve_with_slot(listener, limits, admit, make_service, shutdown).await?;
    tracing::info!("orbit-proxy shutting down");
    Ok(())
}

type ProxyBody = CountingBody<BoxBody<Bytes, hyper::Error>>;

async fn handle_request(
    req: Request<Incoming>,
    client_ip: IpAddr,
    state: Arc<SharedState>,
    slot: Slot,
) -> Response<ProxyBody> {
    let identity = crate::identity::resolve(&state.owner_dir, client_ip).await;
    let source = Arc::clone(&state);
    let policy = tokio::task::spawn_blocking(move || {
        let mut loaded = source.snapshot.lock().ok()?;
        if let Err(error) = loaded.refresh(&source.policy_dir, &source.policies) {
            tracing::warn!(%error, "cannot read egress policy");
            return None;
        }
        loaded.policy_for(&source.policies, identity)
    })
    .await
    .ok()
    .flatten();
    let Some(policy) = policy else {
        return text_response(
            StatusCode::FORBIDDEN,
            "egress.identity_unavailable",
            Some(AccessLog::new(
                client_ip,
                req.method().as_str(),
                state.log_target(req.uri()),
                StatusCode::FORBIDDEN,
                "-",
            )),
        );
    };
    if req.method() == Method::CONNECT {
        handle_connect(req, client_ip, identity, &policy, state, slot).await
    } else {
        handle_http(req, client_ip, identity, &policy, state).await
    }
}

async fn handle_connect(
    req: Request<Incoming>,
    client_ip: IpAddr,
    identity: crate::identity::Identity,
    policy: &DomainPolicy,
    state: Arc<SharedState>,
    slot: Slot,
) -> Response<ProxyBody> {
    let target = state.log_target(req.uri());
    let Some((host, port)) = parse_connect_authority(req.uri()) else {
        return text_response(
            StatusCode::BAD_REQUEST,
            "invalid CONNECT authority",
            Some(AccessLog::new(
                client_ip,
                "CONNECT",
                target,
                StatusCode::BAD_REQUEST,
                "-",
            )),
        );
    };
    let authority = format!("{host}:{port}");

    let checked = match check_target_host(policy, state.domain_mode, &host, &state.private_tlds) {
        Ok(checked) => checked,
        Err(DenyReason::DomainPolicyDenied) => return domain_denied(identity, &host),
        Err(reason) => {
            log_deny(client_ip, "CONNECT", &authority, reason);
            return text_response(
                StatusCode::FORBIDDEN,
                "forbidden",
                Some(AccessLog::new(
                    client_ip,
                    "CONNECT",
                    authority,
                    StatusCode::FORBIDDEN,
                    "-",
                )),
            );
        }
    };

    if let Some(parent) = &state.upstream_proxy {
        return handle_connect_via_parent(
            req,
            client_ip,
            &authority,
            parent,
            state.connect_timeout,
            slot,
        )
        .await;
    }

    let addrs = match resolve_direct(&state, identity, checked, &host, port).await {
        Ok(addrs) => addrs,
        Err(DirectError::Denied(reason)) => {
            log_deny(client_ip, "CONNECT", &authority, reason);
            return text_response(
                StatusCode::FORBIDDEN,
                "forbidden",
                Some(AccessLog::new(
                    client_ip,
                    "CONNECT",
                    authority,
                    StatusCode::FORBIDDEN,
                    "-",
                )),
            );
        }
        Err(DirectError::ResolveFailed(err)) => {
            tracing::debug!(client = %client_ip, target = %authority, %err, "DNS lookup failed");
            return text_response(
                StatusCode::BAD_GATEWAY,
                "bad gateway",
                Some(AccessLog::new(
                    client_ip,
                    "CONNECT",
                    authority,
                    StatusCode::BAD_GATEWAY,
                    "-",
                )),
            );
        }
    };

    let (mut upstream, dest_addr) = match connect_first(&state, &addrs).await {
        Ok(pair) => pair,
        Err(err) => {
            tracing::debug!(client = %client_ip, target = %authority, %err, "upstream connect failed");
            return text_response(
                StatusCode::BAD_GATEWAY,
                "bad gateway",
                Some(AccessLog::new(
                    client_ip,
                    "CONNECT",
                    authority,
                    StatusCode::BAD_GATEWAY,
                    "-",
                )),
            );
        }
    };

    let dest = dest_addr.to_string();
    let upgrade = hyper::upgrade::on(req);
    tokio::spawn(async move {
        let _slot = slot;
        let mut bytes = 0_u64;
        match upgrade.await {
            Ok(upgraded) => {
                let mut downstream = TokioIo::new(upgraded);
                match tokio::io::copy_bidirectional(&mut downstream, &mut upstream).await {
                    Ok((tx, rx)) => bytes = tx.saturating_add(rx),
                    Err(err) => {
                        tracing::debug!(client = %client_ip, target = %authority, %err, "tunnel closed");
                    }
                }
            }
            Err(err) => {
                tracing::debug!(client = %client_ip, target = %authority, %err, "CONNECT upgrade failed");
            }
        }
        AccessLog::new(client_ip, "CONNECT", authority, StatusCode::OK, dest).emit(bytes);
    });

    empty_response(StatusCode::OK, None)
}

async fn handle_connect_via_parent(
    req: Request<Incoming>,
    client_ip: IpAddr,
    authority: &str,
    parent: &UpstreamProxy,
    connect_timeout: Duration,
    slot: Slot,
) -> Response<ProxyBody> {
    let stream = match connect_parent(parent, connect_timeout).await {
        Ok(stream) => stream,
        Err(err) => {
            tracing::debug!(client = %client_ip, target = %authority, parent = %parent, %err, "parent proxy connect failed");
            return text_response(
                StatusCode::BAD_GATEWAY,
                "bad gateway",
                Some(AccessLog::new(
                    client_ip,
                    "CONNECT",
                    authority.to_owned(),
                    StatusCode::BAD_GATEWAY,
                    "-",
                )),
            );
        }
    };
    let dest = stream.peer_addr().map_or_else(
        |_| format!("{}:{}", parent.host(), parent.port()),
        |a| a.to_string(),
    );

    let handshake = timeout(
        connect_timeout,
        hyper::client::conn::http1::handshake(TokioIo::new(stream)),
    )
    .await;
    let (mut sender, conn) = match handshake {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) => {
            tracing::debug!(client = %client_ip, target = %authority, %err, "parent handshake failed");
            return text_response(
                StatusCode::BAD_GATEWAY,
                "bad gateway",
                Some(AccessLog::new(
                    client_ip,
                    "CONNECT",
                    authority.to_owned(),
                    StatusCode::BAD_GATEWAY,
                    dest,
                )),
            );
        }
        Err(_) => {
            return text_response(
                StatusCode::GATEWAY_TIMEOUT,
                "gateway timeout",
                Some(AccessLog::new(
                    client_ip,
                    "CONNECT",
                    authority.to_owned(),
                    StatusCode::GATEWAY_TIMEOUT,
                    dest,
                )),
            );
        }
    };
    tokio::spawn(async move {
        if let Err(err) = conn.with_upgrades().await {
            tracing::debug!(%err, "parent CONNECT connection closed");
        }
    });

    let Ok(parent_req) = Request::builder()
        .method(Method::CONNECT)
        .uri(authority)
        .header(header::HOST, authority)
        .body(Empty::<Bytes>::new())
    else {
        return text_response(
            StatusCode::BAD_REQUEST,
            "invalid CONNECT authority",
            Some(AccessLog::new(
                client_ip,
                "CONNECT",
                authority.to_owned(),
                StatusCode::BAD_REQUEST,
                dest,
            )),
        );
    };

    let parent_resp = match timeout(connect_timeout, sender.send_request(parent_req)).await {
        Ok(Ok(resp)) => resp,
        Ok(Err(err)) => {
            tracing::debug!(client = %client_ip, target = %authority, %err, "parent CONNECT request failed");
            return text_response(
                StatusCode::BAD_GATEWAY,
                "bad gateway",
                Some(AccessLog::new(
                    client_ip,
                    "CONNECT",
                    authority.to_owned(),
                    StatusCode::BAD_GATEWAY,
                    dest,
                )),
            );
        }
        Err(_) => {
            return text_response(
                StatusCode::GATEWAY_TIMEOUT,
                "gateway timeout",
                Some(AccessLog::new(
                    client_ip,
                    "CONNECT",
                    authority.to_owned(),
                    StatusCode::GATEWAY_TIMEOUT,
                    dest,
                )),
            );
        }
    };

    if !parent_resp.status().is_success() {
        let status = parent_resp.status();
        return text_response(
            status,
            status.canonical_reason().unwrap_or("upstream rejected"),
            Some(AccessLog::new(
                client_ip,
                "CONNECT",
                authority.to_owned(),
                status,
                dest,
            )),
        );
    }

    let parent_upgrade = hyper::upgrade::on(parent_resp);
    let client_upgrade = hyper::upgrade::on(req);
    let authority_owned = authority.to_owned();
    tokio::spawn(async move {
        let _slot = slot;
        let mut bytes = 0_u64;
        match tokio::try_join!(client_upgrade, parent_upgrade) {
            Ok((downstream_up, parent_up)) => {
                let mut downstream = TokioIo::new(downstream_up);
                let mut parent_io = TokioIo::new(parent_up);
                match tokio::io::copy_bidirectional(&mut downstream, &mut parent_io).await {
                    Ok((tx, rx)) => bytes = tx.saturating_add(rx),
                    Err(err) => {
                        tracing::debug!(client = %client_ip, target = %authority_owned, %err, "chained tunnel closed");
                    }
                }
            }
            Err(err) => {
                tracing::debug!(client = %client_ip, target = %authority_owned, %err, "chained CONNECT upgrade failed");
            }
        }
        AccessLog::new(client_ip, "CONNECT", authority_owned, StatusCode::OK, dest).emit(bytes);
    });

    empty_response(StatusCode::OK, None)
}

async fn handle_http(
    req: Request<Incoming>,
    client_ip: IpAddr,
    identity: crate::identity::Identity,
    policy: &DomainPolicy,
    state: Arc<SharedState>,
) -> Response<ProxyBody> {
    let method_str = req.method().as_str().to_owned();
    let target = state.log_target(req.uri());

    let Some(parsed) = parse_http_target(req.uri()) else {
        return text_response(
            StatusCode::BAD_REQUEST,
            "plain HTTP proxy requires absolute http:// URI",
            Some(AccessLog::new(
                client_ip,
                method_str,
                target,
                StatusCode::BAD_REQUEST,
                "-",
            )),
        );
    };

    let checked =
        match check_target_host(policy, state.domain_mode, &parsed.host, &state.private_tlds) {
            Ok(checked) => checked,
            Err(DenyReason::DomainPolicyDenied) => return domain_denied(identity, &parsed.host),
            Err(reason) => {
                log_deny(client_ip, &method_str, &target, reason);
                return text_response(
                    StatusCode::FORBIDDEN,
                    "forbidden",
                    Some(AccessLog::new(
                        client_ip,
                        method_str,
                        target,
                        StatusCode::FORBIDDEN,
                        "-",
                    )),
                );
            }
        };

    let (upstream_stream, dest, use_absolute_uri) = if let Some(parent) = &state.upstream_proxy {
        match connect_parent(parent, state.connect_timeout).await {
            Ok(stream) => {
                let dest = stream.peer_addr().map_or_else(
                    |_| format!("{}:{}", parent.host(), parent.port()),
                    |a| a.to_string(),
                );
                (stream, dest, true)
            }
            Err(err) => {
                tracing::debug!(client = %client_ip, target = %target, parent = %parent, %err, "parent proxy connect failed");
                return text_response(
                    StatusCode::BAD_GATEWAY,
                    "bad gateway",
                    Some(AccessLog::new(
                        client_ip,
                        method_str,
                        target,
                        StatusCode::BAD_GATEWAY,
                        "-",
                    )),
                );
            }
        }
    } else {
        let addrs = match resolve_direct(&state, identity, checked, &parsed.host, parsed.port).await
        {
            Ok(addrs) => addrs,
            Err(DirectError::Denied(reason)) => {
                log_deny(client_ip, &method_str, &target, reason);
                return text_response(
                    StatusCode::FORBIDDEN,
                    "forbidden",
                    Some(AccessLog::new(
                        client_ip,
                        method_str,
                        target,
                        StatusCode::FORBIDDEN,
                        "-",
                    )),
                );
            }
            Err(DirectError::ResolveFailed(err)) => {
                tracing::debug!(client = %client_ip, target = %target, %err, "DNS lookup failed");
                return text_response(
                    StatusCode::BAD_GATEWAY,
                    "bad gateway",
                    Some(AccessLog::new(
                        client_ip,
                        method_str,
                        target,
                        StatusCode::BAD_GATEWAY,
                        "-",
                    )),
                );
            }
        };
        match connect_first(&state, &addrs).await {
            Ok((stream, addr)) => (stream, addr.to_string(), false),
            Err(err) => {
                tracing::debug!(client = %client_ip, target = %target, %err, "upstream connect failed");
                return text_response(
                    StatusCode::BAD_GATEWAY,
                    "bad gateway",
                    Some(AccessLog::new(
                        client_ip,
                        method_str,
                        target,
                        StatusCode::BAD_GATEWAY,
                        "-",
                    )),
                );
            }
        }
    };

    let (mut sender, conn) = match timeout(
        state.connect_timeout,
        hyper::client::conn::http1::handshake(TokioIo::new(upstream_stream)),
    )
    .await
    {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) => {
            tracing::debug!(client = %client_ip, target = %target, %err, "upstream HTTP handshake failed");
            return text_response(
                StatusCode::BAD_GATEWAY,
                "bad gateway",
                Some(AccessLog::new(
                    client_ip,
                    method_str,
                    target,
                    StatusCode::BAD_GATEWAY,
                    dest,
                )),
            );
        }
        Err(_) => {
            return text_response(
                StatusCode::GATEWAY_TIMEOUT,
                "gateway timeout",
                Some(AccessLog::new(
                    client_ip,
                    method_str,
                    target,
                    StatusCode::GATEWAY_TIMEOUT,
                    dest,
                )),
            );
        }
    };
    tokio::spawn(async move {
        if let Err(err) = conn.await {
            tracing::debug!(%err, "upstream HTTP connection closed");
        }
    });

    let (mut parts, body) = req.into_parts();
    strip_hop_by_hop_headers(&mut parts.headers, StripDirection::Request);
    if let Ok(host_val) = header::HeaderValue::from_str(&parsed.host_header) {
        parts.headers.insert(header::HOST, host_val);
    }

    let outgoing_uri_str = if use_absolute_uri {
        format!("http://{}{}", parsed.host_header, parsed.path_and_query)
    } else {
        parsed.path_and_query.clone()
    };
    let Ok(outgoing_uri) = outgoing_uri_str.parse::<Uri>() else {
        return text_response(
            StatusCode::BAD_REQUEST,
            "invalid request URI",
            Some(AccessLog::new(
                client_ip,
                method_str,
                target,
                StatusCode::BAD_REQUEST,
                dest,
            )),
        );
    };
    parts.uri = outgoing_uri;
    let upstream_req = Request::from_parts(parts, body);

    let upstream_resp = match sender.send_request(upstream_req).await {
        Ok(resp) => resp,
        Err(err) => {
            tracing::debug!(client = %client_ip, target = %target, %err, "upstream HTTP request failed");
            return text_response(
                StatusCode::BAD_GATEWAY,
                "bad gateway",
                Some(AccessLog::new(
                    client_ip,
                    method_str,
                    target,
                    StatusCode::BAD_GATEWAY,
                    dest,
                )),
            );
        }
    };

    let (mut resp_parts, resp_body) = upstream_resp.into_parts();
    strip_hop_by_hop_headers(&mut resp_parts.headers, StripDirection::Response);
    let log = AccessLog::new(client_ip, method_str, target, resp_parts.status, dest);
    Response::from_parts(resp_parts, CountingBody::new(resp_body.boxed(), Some(log)))
}

enum DirectError {
    Denied(DenyReason),
    ResolveFailed(io::Error),
}

async fn resolve_direct(
    state: &SharedState,
    identity: crate::identity::Identity,
    checked: CheckedHost,
    host: &str,
    port: u16,
) -> Result<Vec<SocketAddr>, DirectError> {
    let allowed = if let Some(v4) = checked.literal {
        vec![SocketAddr::from((v4, port))]
    } else {
        let resolved = state
            .dialer
            .resolve(host.to_owned(), port)
            .await
            .map_err(DirectError::ResolveFailed)?;
        filter_resolved_addrs(&resolved).map_err(DirectError::Denied)?
    };
    if allowed.is_empty() {
        return Err(DirectError::ResolveFailed(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "DNS returned no IPv4 addresses",
        )));
    }
    if checked.unlisted
        && let crate::identity::Identity::Instance(instance) = identity
    {
        tracing::warn!(
            event = "proxy.would_deny",
            instance,
            host,
            reason = %format_args!("{} (log-only)", DenyReason::DomainPolicyDenied),
            "egress request allowed"
        );
    }
    Ok(allowed)
}

async fn connect_first(
    state: &SharedState,
    addrs: &[SocketAddr],
) -> io::Result<(TcpStream, SocketAddr)> {
    let mut last_err = None;
    for &addr in addrs {
        match timeout(state.connect_timeout, state.dialer.connect(addr)).await {
            Ok(Ok(stream)) => return Ok((stream, addr)),
            Ok(Err(err)) => last_err = Some(err),
            Err(_) => {
                last_err = Some(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "upstream connect timed out",
                ));
            }
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::new(io::ErrorKind::AddrNotAvailable, "no addresses")))
}

async fn connect_parent(
    parent: &UpstreamProxy,
    connect_timeout: Duration,
) -> io::Result<TcpStream> {
    match timeout(
        connect_timeout,
        TcpStream::connect((parent.host(), parent.port())),
    )
    .await
    {
        Ok(res) => res,
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "parent proxy connect timed out",
        )),
    }
}

fn parse_connect_authority(uri: &Uri) -> Option<(String, u16)> {
    let authority = uri.authority()?;
    if authority.as_str().contains('@') {
        return None;
    }
    let port = authority.port_u16().filter(|p| *p > 0)?;
    let raw_host = authority.host();
    if raw_host.is_empty() || raw_host.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return None;
    }
    let host = normalize_host(raw_host);
    if host.is_empty() {
        return None;
    }
    Some((host, port))
}

struct HttpTarget {
    host: String,
    port: u16,
    host_header: String,
    path_and_query: String,
}

fn parse_http_target(uri: &Uri) -> Option<HttpTarget> {
    if !uri.scheme_str()?.eq_ignore_ascii_case("http") {
        return None;
    }
    let authority = uri.authority()?;
    if authority.as_str().contains('@') {
        return None;
    }
    let raw_host = authority.host();
    if raw_host.is_empty() || raw_host.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return None;
    }
    let host = normalize_host(raw_host);
    if host.is_empty() {
        return None;
    }
    let port = match authority.port_u16() {
        Some(0) => return None,
        Some(p) => p,
        None => 80,
    };
    let host_header = if port == 80 {
        host.clone()
    } else {
        format!("{host}:{port}")
    };
    let path_and_query = uri
        .path_and_query()
        .map_or_else(|| "/".to_owned(), |pq| pq.as_str().to_owned());
    Some(HttpTarget {
        host,
        port,
        host_header,
        path_and_query,
    })
}

#[derive(Clone, Copy)]
enum StripDirection {
    Request,
    Response,
}

fn strip_hop_by_hop_headers(headers: &mut HeaderMap, direction: StripDirection) {
    let connection_tokens: Vec<HeaderName> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .filter_map(|name| HeaderName::from_bytes(name.as_bytes()).ok())
        .collect();

    for name in connection_tokens {
        headers.remove(&name);
    }

    for name in [
        header::CONNECTION,
        header::PROXY_AUTHENTICATE,
        header::PROXY_AUTHORIZATION,
        header::TE,
        header::TRAILER,
        header::TRANSFER_ENCODING,
        header::UPGRADE,
    ] {
        headers.remove(name);
    }
    headers.remove("keep-alive");
    headers.remove("proxy-connection");

    if matches!(direction, StripDirection::Request) {
        headers.remove(header::VIA);
        headers.remove("forwarded");
        let guest_headers: Vec<_> = headers
            .keys()
            .filter(|name| {
                name.as_str().starts_with("x-orbit-") || name.as_str().starts_with("x-forwarded-")
            })
            .cloned()
            .collect();
        for name in guest_headers {
            headers.remove(name);
        }
    }
}

fn empty_response(status: StatusCode, log: Option<AccessLog>) -> Response<ProxyBody> {
    let body = Empty::<Bytes>::new()
        .map_err(|never| match never {})
        .boxed();
    let mut resp = Response::new(CountingBody::new(body, log));
    *resp.status_mut() = status;
    resp
}

fn text_response(
    status: StatusCode,
    message: &'static str,
    log: Option<AccessLog>,
) -> Response<ProxyBody> {
    let body = Full::new(Bytes::from_static(message.as_bytes()))
        .map_err(|never| match never {})
        .boxed();
    let mut resp = Response::new(CountingBody::new(body, log));
    *resp.status_mut() = status;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    resp
}

fn domain_denied(identity: crate::identity::Identity, host: &str) -> Response<ProxyBody> {
    let reason = DenyReason::DomainPolicyDenied.as_str();
    if let crate::identity::Identity::Instance(instance) = identity {
        tracing::warn!(
            event = "proxy.deny",
            instance,
            host,
            reason,
            "egress request denied"
        );
    }
    // A domain denial has its own single audit line and never logs the request path.
    text_response(StatusCode::FORBIDDEN, reason, None)
}

fn log_deny(client: IpAddr, method: &str, target: &str, reason: DenyReason) {
    tracing::warn!(
        event = "proxy.deny",
        client = %client,
        method,
        target,
        reason = %reason,
        "egress request denied"
    );
}

struct AccessLog {
    client: IpAddr,
    method: String,
    target: String,
    status: StatusCode,
    dest: String,
}

impl AccessLog {
    fn new(
        client: IpAddr,
        method: impl Into<String>,
        target: impl Into<String>,
        status: StatusCode,
        dest: impl Into<String>,
    ) -> Self {
        Self {
            client,
            method: method.into(),
            target: target.into(),
            status,
            dest: dest.into(),
        }
    }

    fn emit(self, bytes: u64) {
        tracing::info!(
            client = %self.client,
            method = %self.method,
            target = %self.target,
            status = self.status.as_u16(),
            dest = %self.dest,
            bytes,
            "proxy request"
        );
    }
}

struct CountingBody<B> {
    inner: B,
    bytes: u64,
    log: Option<AccessLog>,
}

impl<B> CountingBody<B> {
    const fn new(inner: B, log: Option<AccessLog>) -> Self {
        Self {
            inner,
            bytes: 0,
            log,
        }
    }
}

impl<B> Body for CountingBody<B>
where
    B: Body<Data = Bytes> + Unpin,
{
    type Data = Bytes;
    type Error = B::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        let poll = Pin::new(&mut this.inner).poll_frame(cx);
        if let Poll::Ready(Some(Ok(ref frame))) = poll
            && let Some(data) = frame.data_ref()
        {
            this.bytes = this
                .bytes
                .saturating_add(u64::try_from(data.len()).unwrap_or(u64::MAX));
        }
        poll
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}

impl<B> Drop for CountingBody<B> {
    fn drop(&mut self) {
        if let Some(log) = self.log.take() {
            log.emit(self.bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn egress_enforce_logs_denials_with_instance() {
        let log = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(log.reopen().unwrap())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            drop(domain_denied(
                crate::identity::Identity::Instance(7),
                "blocked.example",
            ));
        });
        let line = std::fs::read_to_string(log.path()).unwrap();
        assert_eq!(line.lines().count(), 1);
        assert!(
            line.contains("instance=7")
                && line.contains("blocked.example")
                && line.contains("egress.domain_not_allowed"),
            "{line}"
        );
    }

    #[test]
    fn hop_by_hop_headers_and_connection_listed_headers_are_stripped() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONNECTION,
            "keep-alive, x-custom-hop".parse().expect("hdr"),
        );
        headers.insert("keep-alive", "timeout=5".parse().expect("hdr"));
        headers.insert("x-custom-hop", "secret".parse().expect("hdr"));
        headers.insert("proxy-connection", "keep-alive".parse().expect("hdr"));
        headers.insert(header::VIA, "1.1 old".parse().expect("hdr"));
        headers.insert("x-forwarded-for", "10.253.2.5".parse().expect("hdr"));
        headers.insert(header::USER_AGENT, "apt/2.8".parse().expect("hdr"));

        strip_hop_by_hop_headers(&mut headers, StripDirection::Request);

        assert!(!headers.contains_key(header::CONNECTION));
        assert!(!headers.contains_key("keep-alive"));
        assert!(!headers.contains_key("x-custom-hop"));
        assert!(!headers.contains_key("proxy-connection"));
        assert!(!headers.contains_key(header::VIA));
        assert!(!headers.contains_key("x-forwarded-for"));
        assert_eq!(
            headers
                .get(header::USER_AGENT)
                .and_then(|v| v.to_str().ok()),
            Some("apt/2.8")
        );
    }

    #[test]
    fn parse_http_target_requires_plain_http_without_userinfo() {
        let ok = parse_http_target(
            &"http://archive.ubuntu.com/ubuntu/InRelease?v=1"
                .parse()
                .expect("uri"),
        )
        .expect("valid");
        assert_eq!(ok.host, "archive.ubuntu.com");
        assert_eq!(ok.port, 80);
        assert_eq!(ok.host_header, "archive.ubuntu.com");
        assert_eq!(ok.path_and_query, "/ubuntu/InRelease?v=1");

        let custom =
            parse_http_target(&"http://EXAMPLE.COM:8080".parse().expect("uri")).expect("valid");
        assert_eq!(custom.host, "example.com");
        assert_eq!(custom.port, 8080);
        assert_eq!(custom.host_header, "example.com:8080");
        assert_eq!(custom.path_and_query, "/");

        for bad in [
            "/relative/path",
            "https://example.com/foo",
            "http://user:pass@example.com/",
            "http://example.com:0/",
        ] {
            let uri: Uri = bad.parse().expect("valid uri syntax");
            assert!(parse_http_target(&uri).is_none(), "must reject {bad}");
        }
    }

    #[test]
    fn parse_connect_authority_validates_host_and_port() {
        let (host, port) =
            parse_connect_authority(&"API.GITHUB.COM.:443".parse().expect("uri")).expect("valid");
        assert_eq!(host, "api.github.com");
        assert_eq!(port, 443);

        for bad in [
            "api.github.com",
            "api.github.com:0",
            "user:pass@api.github.com:443",
        ] {
            let uri: Uri = bad.parse().expect("valid uri syntax");
            assert!(parse_connect_authority(&uri).is_none(), "must reject {bad}");
        }
    }
}
