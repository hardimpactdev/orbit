//! Live loopback integration tests for `orbit-proxy`:
//! - public plain HTTP and `CONNECT` tunneling pass;
//! - private IPv4 (literal, DNS-resolved, mixed rebinding), IPv6 (literal and AAAA-only),
//!   private TLDs (before DNS), and non-bridge source IPs are rejected;
//! - parent-proxy chaining (`upstream_proxy`) forwards both plain HTTP and `CONNECT` without
//!   local DNS resolution;
//! - per-Instance [`DomainPolicy`] allowlists enforce and live-update through `PolicyMap`.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt as _, Empty, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use orbit_proxy::identity::Owner;
use orbit_proxy::{
    Config, Dialer, DomainMode, DomainPolicy, Ipv4Cidr, PolicyMap, UpstreamProxy, serve_listener,
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

const PUBLIC_IP: Ipv4Addr = Ipv4Addr::new(93, 184, 216, 34);

/// Deterministic test [`Dialer`]: returns scripted DNS records and redirects validated global IPv4
/// dials to local loopback test servers, while recording every resolve/connect call so tests can
/// prove blocked targets never trigger DNS or outbound TCP dials.
struct TestDialer {
    dns: HashMap<String, Vec<SocketAddr>>,
    routes: HashMap<SocketAddr, SocketAddr>,
    resolve_calls: Mutex<Vec<String>>,
    connect_calls: AtomicUsize,
}

impl TestDialer {
    fn new(dns: HashMap<String, Vec<SocketAddr>>, routes: HashMap<SocketAddr, SocketAddr>) -> Self {
        Self {
            dns,
            routes,
            resolve_calls: Mutex::new(Vec::new()),
            connect_calls: AtomicUsize::new(0),
        }
    }

    fn resolved_hosts(&self) -> Vec<String> {
        self.resolve_calls.lock().expect("lock").clone()
    }

    fn connect_count(&self) -> usize {
        self.connect_calls.load(Ordering::SeqCst)
    }
}

impl Dialer for TestDialer {
    fn resolve(
        &self,
        host: String,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send + '_>> {
        self.resolve_calls.lock().expect("lock").push(host.clone());
        let entry = self.dns.get(&host).cloned();
        Box::pin(async move {
            match entry {
                Some(addrs) => Ok(addrs
                    .into_iter()
                    .map(|mut a| {
                        a.set_port(port);
                        a
                    })
                    .collect()),
                None => Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("no mock DNS record for {host}"),
                )),
            }
        })
    }

    fn connect(
        &self,
        addr: SocketAddr,
    ) -> Pin<Box<dyn Future<Output = io::Result<TcpStream>> + Send + '_>> {
        self.connect_calls.fetch_add(1, Ordering::SeqCst);
        let mapped = self.routes.get(&addr).copied();
        Box::pin(async move {
            TcpStream::connect(mapped.ok_or_else(|| io::Error::other("unexpected dial"))?).await
        })
    }
}

/// Dialer that fails if a child proxy configured with `upstream_proxy` ever attempts local DNS or
/// direct outbound dialing.
struct ForbidDirectDialer;

impl Dialer for ForbidDirectDialer {
    fn resolve(
        &self,
        host: String,
        _port: u16,
    ) -> Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send + '_>> {
        Box::pin(async move {
            Err(io::Error::other(format!(
                "child proxy must not perform local DNS for {host}"
            )))
        })
    }

    fn connect(
        &self,
        addr: SocketAddr,
    ) -> Pin<Box<dyn Future<Output = io::Result<TcpStream>> + Send + '_>> {
        Box::pin(async move {
            Err(io::Error::other(format!(
                "child proxy must not dial {addr} directly"
            )))
        })
    }
}

struct RunningProxy {
    publisher: Mutex<Option<std::fs::File>>,
    dir: tempfile::TempDir,
    policy_dir: tempfile::TempDir,
    addr: SocketAddr,
    policies: PolicyMap,
    shutdown: Option<oneshot::Sender<()>>,
}

impl Drop for RunningProxy {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

async fn start_proxy(
    client_cidr: Ipv4Cidr,
    upstream_proxy: Option<UpstreamProxy>,
    dialer: Arc<dyn Dialer>,
) -> RunningProxy {
    start_proxy_with_limit(
        client_cidr,
        upstream_proxy,
        dialer,
        orbit_proxy::DEFAULT_MAX_CONNECTIONS,
    )
    .await
}

async fn start_proxy_with_limit(
    client_cidr: Ipv4Cidr,
    upstream_proxy: Option<UpstreamProxy>,
    dialer: Arc<dyn Dialer>,
    max_connections: usize,
) -> RunningProxy {
    let proxy = start_with_policy(
        client_cidr,
        upstream_proxy,
        dialer,
        max_connections,
        tempfile::tempdir().expect("policy directory"),
        DomainMode::Enforce,
    )
    .await;
    proxy.publish(1, Some(7));
    proxy
}

async fn start_with_policy(
    client_cidr: Ipv4Cidr,
    upstream_proxy: Option<UpstreamProxy>,
    dialer: Arc<dyn Dialer>,
    max_connections: usize,
    policy_dir: tempfile::TempDir,
    mode: DomainMode,
) -> RunningProxy {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
    let addr = listener.local_addr().expect("local addr");
    let mut cfg = Config::new(addr, client_cidr);
    let dir = tempfile::tempdir().expect("owner directory");
    dir.path().clone_into(&mut cfg.owner_dir);
    policy_dir.path().clone_into(&mut cfg.policy_dir);
    cfg.upstream_proxy = upstream_proxy;
    cfg.connect_timeout = Duration::from_secs(5);
    cfg.max_connections = max_connections;
    cfg.domain_mode = mode;
    let policies = Arc::clone(&cfg.policies);
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let _ = serve_listener(listener, cfg, dialer, async {
            let _ = rx.await;
        })
        .await;
    });
    RunningProxy {
        publisher: Mutex::default(),
        dir,
        policy_dir,
        addr,
        policies,
        shutdown: Some(tx),
    }
}

/// Starts a local HTTP origin server returning `"<METHOD> <PATH> host=<HOST> body=<BODY>"`.
async fn start_http_origin() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind origin");
    let addr = listener.local_addr().expect("origin addr");
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let svc = service_fn(|req: Request<Incoming>| async move {
                    let method = req.method().clone();
                    let uri = req.uri().to_string();
                    let host = req
                        .headers()
                        .get(http::header::HOST)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_owned();
                    let has_proxy_conn = req.headers().contains_key("proxy-connection");
                    let body = req
                        .into_body()
                        .collect()
                        .await
                        .expect("collect body")
                        .to_bytes();
                    let text = format!(
                        "{method} {uri} host={host} proxy_conn={has_proxy_conn} body={}",
                        String::from_utf8_lossy(&body)
                    );
                    Ok::<_, std::convert::Infallible>(Response::new(Full::new(Bytes::from(text))))
                });
                #[expect(clippy::disallowed_methods, reason = "loopback test echo server")]
                let builder = hyper::server::conn::http1::Builder::new();
                let _ = builder.serve_connection(TokioIo::new(stream), svc).await;
            });
        }
    });
    addr
}

/// Starts a raw TCP echo server (prefixes echoed data with `"echo:"`) for `CONNECT` tunnel tests.
async fn start_tcp_echo() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind echo");
    let addr = listener.local_addr().expect("echo addr");
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0_u8; 1024];
                if let Ok(n) = stream.read(&mut buf).await
                    && n > 0
                {
                    let mut reply = b"echo:".to_vec();
                    reply.extend_from_slice(&buf[..n]);
                    let _ = stream.write_all(&reply).await;
                    let _ = stream.shutdown().await;
                }
            });
        }
    });
    addr
}

async fn send_http_via_proxy(
    proxy: SocketAddr,
    method: Method,
    uri: &str,
    body: &'static str,
) -> (StatusCode, String) {
    let stream = TcpStream::connect(proxy).await.expect("connect proxy");
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .expect("handshake");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("proxy-connection", "keep-alive")
        .body(Full::new(Bytes::from_static(body.as_bytes())))
        .expect("build request");
    let resp = sender.send_request(req).await.expect("send request");
    let status = resp.status();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .expect("read body")
        .to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn connect_via_proxy(
    proxy: SocketAddr,
    authority: &str,
    payload: &[u8],
) -> (StatusCode, Vec<u8>) {
    let stream = TcpStream::connect(proxy).await.expect("connect proxy");
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .expect("handshake");
    tokio::spawn(async move {
        let _ = conn.with_upgrades().await;
    });
    let req = Request::builder()
        .method(Method::CONNECT)
        .uri(authority)
        .header(http::header::HOST, authority)
        .body(Empty::<Bytes>::new())
        .expect("build CONNECT");
    let resp = sender.send_request(req).await.expect("send CONNECT");
    let status = resp.status();
    if status != StatusCode::OK {
        let body = resp
            .into_body()
            .collect()
            .await
            .expect("read error body")
            .to_bytes();
        return (status, body.to_vec());
    }
    let upgraded = hyper::upgrade::on(resp).await.expect("upgrade");
    let mut io = TokioIo::new(upgraded);
    io.write_all(payload).await.expect("write tunnel payload");
    io.shutdown().await.expect("shutdown write half");
    let mut out = Vec::new();
    io.read_to_end(&mut out).await.expect("read tunnel reply");
    (status, out)
}

#[tokio::test]
async fn public_http_and_connect_pass_including_dual_stack_dns() {
    let http_origin = start_http_origin().await;
    let echo_origin = start_tcp_echo().await;

    let dns = HashMap::from([
        (
            "public.example".into(),
            vec![
                "[2606:2800:220:1:248:1893:25c8:1946]:80"
                    .parse()
                    .expect("v6"),
                SocketAddr::from((PUBLIC_IP, 80)),
            ],
        ),
        (
            "archive.ubuntu.com".into(),
            vec![SocketAddr::from((PUBLIC_IP, 80))],
        ),
    ]);
    let routes = HashMap::from([
        (SocketAddr::from((PUBLIC_IP, 80)), http_origin),
        (SocketAddr::from((PUBLIC_IP, 443)), echo_origin),
    ]);
    let dialer = Arc::new(TestDialer::new(dns, routes));
    let proxy = start_proxy("127.0.0.1/32".parse().expect("cidr"), None, dialer).await;

    // Plain HTTP GET (like apt) with dual-stack DNS: AAAA skipped, global A dialed, hop-by-hop stripped.
    let (status, body) = send_http_via_proxy(
        proxy.addr,
        Method::GET,
        "http://public.example/ubuntu/InRelease?q=1",
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        "GET /ubuntu/InRelease?q=1 host=public.example proxy_conn=false body="
    );

    // Plain HTTP POST with body.
    let (status, body) = send_http_via_proxy(
        proxy.addr,
        Method::POST,
        "http://archive.ubuntu.com/submit",
        "hello-world",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        "POST /submit host=archive.ubuntu.com proxy_conn=false body=hello-world"
    );

    // CONNECT tunnel (HTTPS / TLS-like bidirectional payload).
    let (status, echoed) =
        connect_via_proxy(proxy.addr, "public.example:443", b"tls-client-hello").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(echoed, b"echo:tls-client-hello");

    // Literal global IPv4 works without DNS.
    let (status, echoed) =
        connect_via_proxy(proxy.addr, &format!("{PUBLIC_IP}:443"), b"direct-ip").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(echoed, b"echo:direct-ip");
}

#[tokio::test]
async fn private_ipv4_ipv6_and_private_tlds_are_rejected_without_dialing() {
    let dns = HashMap::from([
        (
            "rebind.example".into(),
            vec![
                SocketAddr::from((PUBLIC_IP, 443)),
                "127.0.0.1:443".parse().expect("loopback"),
            ],
        ),
        (
            "internal.example".into(),
            vec!["169.254.169.254:80".parse().expect("metadata")],
        ),
        (
            "v6only.example".into(),
            vec!["[2606:4700:4700::1111]:443".parse().expect("v6")],
        ),
    ]);
    let dialer = Arc::new(TestDialer::new(dns, HashMap::new()));
    let dialer_copy = Arc::clone(&dialer);
    let dialer_dyn: Arc<dyn Dialer> = dialer_copy;
    let proxy = start_proxy("127.0.0.1/32".parse().expect("cidr"), None, dialer_dyn).await;

    // 1. Private TLDs must be rejected BEFORE DNS (never added to resolved_hosts).
    for host in [
        "app.orbit",
        "REVERB.TEST.",
        "local.test",
        "service.prod",
        "localhost",
    ] {
        let (st, _) =
            send_http_via_proxy(proxy.addr, Method::GET, &format!("http://{host}/"), "").await;
        assert_eq!(st, StatusCode::FORBIDDEN, "HTTP to {host} must be 403");
        let (st, _) = connect_via_proxy(proxy.addr, &format!("{host}:443"), b"x").await;
        assert_eq!(st, StatusCode::FORBIDDEN, "CONNECT to {host} must be 403");
    }
    assert!(
        dialer.resolved_hosts().is_empty(),
        "private TLDs must never trigger DNS: {:?}",
        dialer.resolved_hosts()
    );

    // 2. Literal private IPv4 and IPv6 addresses rejected without DNS or connect.
    for target in [
        "127.0.0.1:80",
        "10.0.0.1:443",
        "100.64.0.1:443",
        "169.254.169.254:80",
        "172.16.0.1:443",
        "192.168.1.1:443",
        "[::1]:443",
        "[2606:4700:4700::1111]:443",
    ] {
        let (st, _) =
            send_http_via_proxy(proxy.addr, Method::GET, &format!("http://{target}/"), "").await;
        assert_eq!(st, StatusCode::FORBIDDEN, "HTTP to {target} must be 403");
        let (st, _) = connect_via_proxy(proxy.addr, target, b"x").await;
        assert_eq!(st, StatusCode::FORBIDDEN, "CONNECT to {target} must be 403");
    }

    // 3. DNS resolving to private IPv4, mixed rebinding IPv4, or IPv6-only rejected without connect.
    for host in ["rebind.example", "internal.example", "v6only.example"] {
        let (st, _) =
            send_http_via_proxy(proxy.addr, Method::GET, &format!("http://{host}/"), "").await;
        assert_eq!(st, StatusCode::FORBIDDEN, "HTTP to {host} must be 403");
        let (st, _) = connect_via_proxy(proxy.addr, &format!("{host}:443"), b"x").await;
        assert_eq!(st, StatusCode::FORBIDDEN, "CONNECT to {host} must be 403");
    }

    assert_eq!(
        dialer.connect_count(),
        0,
        "no rejected target may ever open an outbound socket"
    );
}

#[tokio::test]
async fn non_bridge_client_source_is_rejected_at_accept() {
    let dialer = Arc::new(TestDialer::new(HashMap::new(), HashMap::new()));
    // Allow only 10.253.2.0/24; loopback client 127.0.0.1 must be dropped immediately.
    let proxy = start_proxy("10.253.2.0/24".parse().expect("cidr"), None, dialer).await;

    let mut stream = TcpStream::connect(proxy.addr).await.expect("tcp connect");
    let _ = stream
        .write_all(b"GET http://public.example/ HTTP/1.1\r\nHost: public.example\r\n\r\n")
        .await;
    let mut buf = Vec::new();
    let read = stream.read_to_end(&mut buf).await;
    // Peer must close the connection without writing any HTTP response.
    assert!(
        buf.is_empty() || read.is_err(),
        "non-bridge client must receive no HTTP response, got: {:?}",
        String::from_utf8_lossy(&buf)
    );
}

#[tokio::test]
async fn parent_proxy_chaining_forwards_http_and_connect_without_local_dns() {
    let http_origin = start_http_origin().await;
    let echo_origin = start_tcp_echo().await;

    let parent_dns = HashMap::from([(
        "nested.example".into(),
        vec![SocketAddr::from((PUBLIC_IP, 80))],
    )]);
    let parent_routes = HashMap::from([
        (SocketAddr::from((PUBLIC_IP, 80)), http_origin),
        (SocketAddr::from((PUBLIC_IP, 443)), echo_origin),
    ]);
    let parent_dialer = Arc::new(TestDialer::new(parent_dns, parent_routes));
    let parent = start_proxy("127.0.0.1/32".parse().expect("cidr"), None, parent_dialer).await;

    let upstream = UpstreamProxy::parse(&format!("http://{}", parent.addr)).expect("parent url");
    // Child proxy uses ForbidDirectDialer: proves zero local DNS / direct dial occurs.
    let child = start_proxy(
        "127.0.0.1/32".parse().expect("cidr"),
        Some(upstream),
        Arc::new(ForbidDirectDialer),
    )
    .await;

    // Plain HTTP through child -> parent -> origin.
    let (status, body) = send_http_via_proxy(
        child.addr,
        Method::GET,
        "http://nested.example/packages/index.json",
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        "GET /packages/index.json host=nested.example proxy_conn=false body="
    );

    // CONNECT through child -> parent -> echo server.
    let (status, echoed) =
        connect_via_proxy(child.addr, "nested.example:443", b"chained-tunnel").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(echoed, b"echo:chained-tunnel");

    // Private TLDs and private literals are still blocked at the child proxy.
    let (status, _) = connect_via_proxy(child.addr, "secret.orbit:443", b"x").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = connect_via_proxy(child.addr, "10.0.0.1:443", b"x").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn egress_enforce_allows_listed_and_wildcard() {
    let http_origin = start_http_origin().await;
    let echo_origin = start_tcp_echo().await;

    let dns = HashMap::from([
        (
            "api.github.com".into(),
            vec![SocketAddr::from((PUBLIC_IP, 80))],
        ),
        (
            "registry.npmjs.org".into(),
            vec![SocketAddr::from((PUBLIC_IP, 80))],
        ),
        (
            "blocked.example".into(),
            vec![SocketAddr::from((PUBLIC_IP, 80))],
        ),
    ]);
    let routes = HashMap::from([
        (SocketAddr::from((PUBLIC_IP, 80)), http_origin),
        (SocketAddr::from((PUBLIC_IP, 443)), echo_origin),
    ]);
    let dialer = Arc::new(TestDialer::new(dns, routes));
    let proxy = start_proxy("127.0.0.1/32".parse().expect("cidr"), None, dialer).await;

    proxy.policies.write().expect("write lock").insert(
        7,
        DomainPolicy::AllowList(vec!["api.github.com".into(), "*.npmjs.org".into()]),
    );

    let (st, _) =
        send_http_via_proxy(proxy.addr, Method::GET, "http://api.github.com/repos", "").await;
    assert_eq!(st, StatusCode::OK);

    let (st, echoed) = connect_via_proxy(proxy.addr, "registry.npmjs.org:443", b"npm").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(echoed, b"echo:npm");

    let (st, _) =
        send_http_via_proxy(proxy.addr, Method::GET, "http://blocked.example/secret", "").await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    let (st, _) = connect_via_proxy(proxy.addr, "blocked.example:443", b"x").await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Live-update policy to AllowAll without restarting the proxy.
    proxy
        .policies
        .write()
        .expect("write lock")
        .insert(7, DomainPolicy::AllowAll);
    let (st, _) =
        send_http_via_proxy(proxy.addr, Method::GET, "http://blocked.example/now-ok", "").await;
    assert_eq!(st, StatusCode::OK);
}

/// Starts a TCP echo server that keeps each tunnel open until the client closes it.
async fn start_persistent_tcp_echo() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind persistent echo");
    let addr = listener.local_addr().expect("persistent echo addr");
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0_u8; 1024];
                loop {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if stream.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            });
        }
    });
    addr
}

async fn open_connect_tunnel(
    proxy: SocketAddr,
    authority: &str,
) -> TokioIo<hyper::upgrade::Upgraded> {
    let stream = TcpStream::connect(proxy).await.expect("connect proxy");
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .expect("handshake");
    tokio::spawn(async move {
        let _ = conn.with_upgrades().await;
    });
    let req = Request::builder()
        .method(Method::CONNECT)
        .uri(authority)
        .header(http::header::HOST, authority)
        .body(Empty::<Bytes>::new())
        .expect("build CONNECT");
    let resp = sender.send_request(req).await.expect("send CONNECT");
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "CONNECT to {authority} must succeed"
    );
    let upgraded = hyper::upgrade::on(resp).await.expect("upgrade");
    TokioIo::new(upgraded)
}

#[tokio::test]
async fn direct_and_chained_connect_tunnels_hold_their_concurrency_slot_until_closed() {
    let http_origin = start_http_origin().await;
    let echo_origin = start_persistent_tcp_echo().await;

    let dns = HashMap::from([(
        "tunnel.example".into(),
        vec![SocketAddr::from((PUBLIC_IP, 80))],
    )]);
    let routes = HashMap::from([
        (SocketAddr::from((PUBLIC_IP, 80)), http_origin),
        (SocketAddr::from((PUBLIC_IP, 443)), echo_origin),
    ]);

    // 1. Direct CONNECT holds the single slot until the tunnel closes.
    let direct_dialer = Arc::new(TestDialer::new(dns.clone(), routes.clone()));
    let direct_proxy = start_proxy_with_limit(
        "127.0.0.1/32".parse().expect("cidr"),
        None,
        direct_dialer,
        1,
    )
    .await;

    let mut tunnel = open_connect_tunnel(direct_proxy.addr, "tunnel.example:443").await;
    tunnel.write_all(b"ping").await.expect("write ping");
    let mut echoed = [0_u8; 4];
    tokio::time::timeout(Duration::from_secs(5), tunnel.read_exact(&mut echoed))
        .await
        .expect("direct tunnel echo timed out")
        .expect("read direct tunnel echo");
    assert_eq!(&echoed, b"ping");

    let direct_addr = direct_proxy.addr;
    let blocked = tokio::spawn(async move {
        send_http_via_proxy(direct_addr, Method::GET, "http://tunnel.example/next", "").await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !blocked.is_finished(),
        "direct CONNECT tunnel released its concurrency slot before closing"
    );
    drop(tunnel);
    let (status, _) = tokio::time::timeout(Duration::from_secs(5), blocked)
        .await
        .expect("waiting client timed out after direct tunnel closed")
        .expect("waiting client panicked");
    assert_eq!(status, StatusCode::OK);

    // 2. Chained CONNECT via parent proxy holds the child proxy's single slot until the tunnel closes.
    let parent_dialer = Arc::new(TestDialer::new(dns, routes));
    let parent = start_proxy("127.0.0.1/32".parse().expect("cidr"), None, parent_dialer).await;
    let upstream = UpstreamProxy::parse(&format!("http://{}", parent.addr)).expect("parent url");
    let child = start_proxy_with_limit(
        "127.0.0.1/32".parse().expect("cidr"),
        Some(upstream),
        Arc::new(ForbidDirectDialer),
        1,
    )
    .await;

    let mut chained_tunnel = open_connect_tunnel(child.addr, "tunnel.example:443").await;
    chained_tunnel.write_all(b"pong").await.expect("write pong");
    tokio::time::timeout(
        Duration::from_secs(5),
        chained_tunnel.read_exact(&mut echoed),
    )
    .await
    .expect("chained tunnel echo timed out")
    .expect("read chained tunnel echo");
    assert_eq!(&echoed, b"pong");

    let child_addr = child.addr;
    let blocked_chained = tokio::spawn(async move {
        send_http_via_proxy(child_addr, Method::GET, "http://tunnel.example/next", "").await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !blocked_chained.is_finished(),
        "chained CONNECT tunnel released its concurrency slot before closing"
    );
    drop(chained_tunnel);
    let (status, _) = tokio::time::timeout(Duration::from_secs(5), blocked_chained)
        .await
        .expect("waiting client timed out after chained tunnel closed")
        .expect("waiting client panicked");
    assert_eq!(status, StatusCode::OK);
}

impl RunningProxy {
    fn publish(&self, revision: u64, id: Option<u64>) {
        self.publish_owner(revision, Ipv4Addr::LOCALHOST, id.map(Owner::Instance));
    }

    fn publish_owner(&self, revision: u64, address: Ipv4Addr, owner: Option<Owner>) {
        let list = orbit_proxy::identity::OwnerList::from_claims(revision, [(address, owner)]);
        std::fs::write(
            self.dir.path().join("owners.json"),
            serde_json::to_vec(&list).expect("serialize owners"),
        )
        .expect("publish owners");
        let next = tempfile::NamedTempFile::new_in(self.dir.path()).expect("new marker");
        std::fs::write(next.path(), revision.to_string()).expect("write revision");
        let marker = next
            .persist(self.dir.path().join("owners.revision"))
            .expect("publish revision");
        marker.try_lock().expect("hold revision");
        *self.publisher.lock().expect("publisher") = Some(marker);
    }

    fn restrict(&self) {
        self.policies
            .write()
            .expect("policy lock")
            .insert(7, DomainPolicy::AllowList(vec![]));
    }

    async fn get(&self) -> (StatusCode, String) {
        send_http_via_proxy(self.addr, Method::GET, "http://public.example/", "").await
    }
}

async fn identity_proxy() -> RunningProxy {
    let public = SocketAddr::from((PUBLIC_IP, 80));
    let dialer = TestDialer::new(
        HashMap::from([("public.example".into(), vec![public])]),
        HashMap::from([(public, start_http_origin().await)]),
    );
    identity_proxy_with(Arc::new(dialer)).await
}

async fn identity_proxy_with(dialer: Arc<TestDialer>) -> RunningProxy {
    start_with_policy(
        "127.0.0.1/32".parse().expect("client CIDR"),
        None,
        dialer,
        orbit_proxy::DEFAULT_MAX_CONNECTIONS,
        tempfile::tempdir().expect("policy directory"),
        DomainMode::Enforce,
    )
    .await
}

#[tokio::test]
async fn proxy_identity_resolves_an_instance() {
    use orbit_proxy::identity::{Identity, resolve};
    let proxy = identity_proxy().await;
    proxy.publish(1, Some(7));
    assert_eq!(
        resolve(proxy.dir.path(), Ipv4Addr::LOCALHOST.into()).await,
        Identity::Instance(7)
    );
}

#[tokio::test(start_paused = true)]
async fn proxy_identity_publisher_exit_invalidates_matching_files() {
    use orbit_proxy::identity::{Identity, resolve};
    let proxy = identity_proxy().await;
    proxy.restrict();
    proxy.publish(1, Some(8));
    assert_eq!(proxy.get().await.0, StatusCode::OK);
    proxy.publisher.lock().expect("publisher").take();
    assert_eq!(
        resolve(proxy.dir.path(), Ipv4Addr::LOCALHOST.into()).await,
        Identity::Unavailable
    );
    assert_eq!(
        proxy.get().await,
        (StatusCode::FORBIDDEN, "egress.identity_unavailable".into())
    );
}

#[tokio::test]
async fn proxy_identity_address_reuse_drops_the_old_policy() {
    let proxy = identity_proxy().await;
    proxy.restrict();
    proxy.publish(1, Some(7));
    assert_eq!(proxy.get().await.0, StatusCode::FORBIDDEN);
    proxy.publish(2, Some(8));
    assert_eq!(proxy.get().await.0, StatusCode::OK);
    proxy.publish(3, Some(7));
    assert_eq!(proxy.get().await.0, StatusCode::FORBIDDEN);
}

#[tokio::test(start_paused = true)]
async fn proxy_identity_unavailable_with_restricted_policy_is_refused() {
    let proxy = identity_proxy().await;
    proxy.restrict();
    let refusal = (
        StatusCode::FORBIDDEN,
        "egress.identity_unavailable".to_owned(),
    );
    assert_eq!(proxy.get().await, refusal);
    proxy.publish(1, Some(8));
    std::fs::write(proxy.dir.path().join("owners.revision"), "2").expect("advance revision");
    assert_eq!(proxy.get().await, refusal);
    std::fs::write(proxy.dir.path().join("owners.json"), "{").expect("corrupt snapshot");
    assert_eq!(proxy.get().await, refusal);
}

#[tokio::test]
async fn proxy_identity_unknown_with_restricted_policy_is_refused() {
    let proxy = identity_proxy().await;
    proxy.restrict();
    proxy.publish(1, None);
    assert_eq!(
        connect_via_proxy(proxy.addr, "public.example:443", b"").await,
        (
            StatusCode::FORBIDDEN,
            b"egress.identity_unavailable".to_vec()
        )
    );
}

#[tokio::test(start_paused = true)]
async fn egress_enforce_never_had_snapshot_allows_all() {
    let proxy = identity_proxy().await;
    assert_eq!(proxy.get().await.0, StatusCode::OK);
    proxy.publish(1, None);
    assert_eq!(proxy.get().await.0, StatusCode::OK);
    proxy.publish(2, Some(7));
    assert_eq!(proxy.get().await.0, StatusCode::OK);
}

#[tokio::test]
async fn proxy_identity_hub_and_private_stay_refused() {
    let proxy = identity_proxy().await;
    proxy.publish(1, Some(7));
    for host in [
        "hub.orbit",
        "10.253.0.1",
        "192.168.1.2",
        "100.64.0.1",
        "127.0.0.1",
    ] {
        assert_eq!(
            send_http_via_proxy(proxy.addr, Method::GET, &format!("http://{host}/"), "")
                .await
                .0,
            StatusCode::FORBIDDEN
        );
    }
}

enum Route {
    Mac,
    Direct,
    Parent,
}

async fn check_headers(route: Route) {
    let parent = matches!(route, Route::Parent);
    let receiver = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind receiver");
    let addr = receiver.local_addr().expect("receiver address");
    let public = SocketAddr::from((PUBLIC_IP, 80));
    let dialer = TestDialer::new(HashMap::new(), HashMap::from([(public, addr)]));
    let upstream =
        parent.then(|| UpstreamProxy::parse(&format!("http://{addr}")).expect("parent URL"));
    let dialer = Arc::new(dialer);
    let proxy = if matches!(route, Route::Mac) {
        mac_proxy(dialer).await
    } else {
        start_proxy(
            "127.0.0.1/32".parse().expect("client CIDR"),
            upstream,
            dialer,
        )
        .await
    };
    let mut guest = TcpStream::connect(proxy.addr).await.expect("connect guest");
    let request = format!(
        "GET http://{PUBLIC_IP}/path HTTP/1.1\r\nHost: {PUBLIC_IP}\r\n\
         X-OrBit-Instance: guest\r\nx-orbit-key: guest\r\nProxy-Authorization: guest\r\n\
         Forwarded: guest\r\nX-Forwarded-Host: guest\r\nX-Forwarded-For: guest\r\n\
         Authorization: keep\r\n\r\n"
    );
    guest
        .write_all(request.as_bytes())
        .await
        .expect("write request");
    let (mut stream, _) = receiver.accept().await.expect("accept upstream");
    let mut bytes = vec![];
    while !bytes.ends_with(b"\r\n\r\n") {
        bytes.push(stream.read_u8().await.expect("read request headers"));
    }
    let request = String::from_utf8(bytes)
        .expect("ASCII request")
        .to_lowercase();
    assert!(
        request.starts_with(if parent { "get http://" } else { "get /path " }),
        "{request}"
    );
    assert!(request.contains("authorization: keep"), "{request}");
    for forbidden in ["guest", "x-orbit-", "proxy-authorization", "forwarded"] {
        assert!(!request.contains(forbidden), "{request}");
    }
}

#[tokio::test]
async fn proxy_identity_strips_orbit_headers_on_absolute_uri() {
    check_headers(Route::Direct).await;
}

#[tokio::test]
async fn proxy_identity_strips_orbit_headers_via_upstream_parent() {
    check_headers(Route::Parent).await;
}

impl RunningProxy {
    fn snapshot(&self, revision: u64, allow: &[&str]) {
        self.snapshot_of(revision, &serde_json::json!({"7": {"allow": allow}}));
    }

    fn snapshot_of(&self, revision: u64, instances: &serde_json::Value) {
        let path = self.policy_dir.path().join("egress.json");
        let data = serde_json::json!({
            "revision":revision, "origin":"10.0.0.1:8080", "instances":instances
        });
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, data.to_string()).expect("write policy");
        std::fs::rename(tmp, path).expect("publish policy");
    }
}

#[tokio::test]
async fn egress_enforce_denies_unlisted_host() {
    let proxy = identity_proxy().await;
    proxy.publish(1, Some(7));
    proxy.snapshot(1, &["*.public.example"]);
    assert_eq!(
        proxy.get().await,
        (StatusCode::FORBIDDEN, "egress.domain_not_allowed".into())
    );
    assert_eq!(
        connect_via_proxy(proxy.addr, "public.example:443", b"")
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    proxy.snapshot(2, &[]);
    assert_eq!(proxy.get().await.0, StatusCode::OK);
}

#[tokio::test]
async fn egress_enforce_keeps_last_policy_on_disconnect() {
    let proxy = identity_proxy().await;
    proxy.publish(1, Some(7));
    proxy.snapshot(3, &["private.example"]);
    assert_eq!(proxy.get().await.0, StatusCode::FORBIDDEN);
    std::fs::remove_file(proxy.policy_dir.path().join("egress.json")).unwrap();
    assert_eq!(proxy.get().await.0, StatusCode::FORBIDDEN);
    proxy.snapshot(2, &[]);
    assert_eq!(proxy.get().await.0, StatusCode::FORBIDDEN);
}

#[tokio::test(start_paused = true)]
async fn egress_enforce_offline_reboot_loads_restriction_before_serving() {
    let policy = tempfile::tempdir().unwrap();
    std::fs::write(
        policy.path().join("egress.json"),
        br#"{"revision":7,"origin":null,"instances":{"7":{"allow":["only.example"]}}}"#,
    )
    .unwrap();
    let public = SocketAddr::from((PUBLIC_IP, 80));
    let dialer = TestDialer::new(
        HashMap::from([("public.example".into(), vec![public])]),
        HashMap::from([(public, start_http_origin().await)]),
    );
    let proxy = start_with_policy(
        "127.0.0.1/32".parse().unwrap(),
        None,
        Arc::new(dialer),
        8,
        policy,
        DomainMode::Enforce,
    )
    .await;
    assert_eq!(
        proxy.get().await,
        (StatusCode::FORBIDDEN, "egress.identity_unavailable".into())
    );
    proxy.publish(1, Some(7));
    proxy.snapshot(6, &[]);
    assert_eq!(
        proxy.get().await,
        (StatusCode::FORBIDDEN, "egress.domain_not_allowed".into())
    );
    proxy.snapshot(8, &[]);
    assert_eq!(proxy.get().await.0, StatusCode::OK);
}

#[tokio::test]
async fn egress_enforce_missing_import_member_waits_for_explicit_policy() {
    let proxy = identity_proxy().await;
    proxy.snapshot(1, &[]);
    proxy.publish(1, Some(8));
    assert_eq!(proxy.get().await.0, StatusCode::FORBIDDEN);
    proxy.publish(2, Some(7));
    assert_eq!(proxy.get().await.0, StatusCode::OK);
}

async fn mac_proxy(dialer: Arc<TestDialer>) -> RunningProxy {
    let proxy = start_with_policy(
        "127.0.0.1/32".parse().expect("client CIDR"),
        None,
        dialer,
        8,
        tempfile::tempdir().expect("policy directory"),
        DomainMode::LogOnly,
    )
    .await;
    proxy.publish(1, Some(7));
    proxy.snapshot(1, &["listed.example"]);
    proxy
}

async fn mac_public_proxy() -> RunningProxy {
    let public = SocketAddr::from((PUBLIC_IP, 80));
    mac_proxy(Arc::new(TestDialer::new(
        HashMap::from([("public.example".into(), vec![public])]),
        HashMap::from([
            (public, start_http_origin().await),
            ((PUBLIC_IP, 443).into(), start_tcp_echo().await),
        ]),
    )))
    .await
}

#[tokio::test]
async fn mac_internet_door_connect_and_absolute_uri_both_work() {
    let proxy = mac_public_proxy().await;
    assert_eq!(
        proxy.get().await,
        (
            StatusCode::OK,
            "GET / host=public.example proxy_conn=false body=".into()
        )
    );
    assert_eq!(
        connect_via_proxy(proxy.addr, "public.example:443", b"hello").await,
        (StatusCode::OK, b"echo:hello".to_vec())
    );
}

#[tokio::test]
async fn mac_internet_door_log_only_allows_and_logs_unlisted_host() {
    use tracing_subscriber::fmt::writer::MakeWriterExt as _;

    let log = tempfile::NamedTempFile::new().unwrap();
    // Other test threads can register the callsite first. Install the subscriber
    // process-wide but only capture this current-thread runtime's events.
    let thread = std::thread::current().id();
    let writer = log
        .reopen()
        .unwrap()
        .with_filter(move |_| std::thread::current().id() == thread);
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(writer)
        .finish();
    tracing::subscriber::set_global_default(subscriber).unwrap();
    let proxy = mac_public_proxy().await;
    let (status, body) = send_http_via_proxy(
        proxy.addr,
        Method::GET,
        "http://public.example/download?ticket=synthetic",
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("/download?ticket=synthetic"));
    proxy.snapshot(2, &["public.example"]);
    assert_eq!(proxy.get().await.0, StatusCode::OK);
    proxy.publish(2, None);
    assert_eq!(
        proxy.get().await,
        (StatusCode::FORBIDDEN, "egress.identity_unavailable".into())
    );
    let output = std::fs::read_to_string(log.path()).unwrap();
    assert!(
        !output.contains("download") && !output.contains("synthetic"),
        "{output}"
    );
    let mut lines = output
        .lines()
        .filter(|l| l.contains("egress.domain_not_allowed (log-only)"));
    let line = lines
        .next()
        .unwrap_or_else(|| panic!("missing audit in {output}"));
    assert!(
        line.contains("instance=7") && line.contains("public.example"),
        "{line}"
    );
    assert_eq!(lines.next(), None);
}

async fn assert_mac_refuses(hosts: &[&str], dns: HashMap<String, Vec<SocketAddr>>) {
    let dialer = Arc::new(TestDialer::new(dns, HashMap::new()));
    let proxy = mac_proxy(Arc::clone(&dialer)).await;
    for host in hosts {
        let uri = format!("http://{host}/");
        assert_eq!(
            send_http_via_proxy(proxy.addr, Method::GET, &uri, "")
                .await
                .0,
            StatusCode::FORBIDDEN,
            "{host}"
        );
        assert_eq!(
            connect_via_proxy(proxy.addr, &format!("{host}:443"), b"")
                .await
                .0,
            StatusCode::FORBIDDEN,
            "{host}"
        );
    }
    assert_eq!(
        dialer.connect_count(),
        0,
        "refused destinations were dialed"
    );
}

#[tokio::test]
async fn mac_internet_door_log_only_still_refuses_private_addresses() {
    assert_mac_refuses(
        &[
            "127.0.0.1",
            "192.168.64.1",
            "100.64.0.1",
            "internal.test",
            "[::1]",
            "ipv6.example",
        ],
        HashMap::from([(
            "ipv6.example".into(),
            vec!["[2606:4700::1111]:80".parse().unwrap()],
        )]),
    )
    .await;
}

#[tokio::test]
async fn mac_internet_door_mixed_dns_answers_with_a_private_address_are_refused() {
    assert_mac_refuses(
        &["mixed.example"],
        HashMap::from([(
            "mixed.example".into(),
            vec![(PUBLIC_IP, 80).into(), "172.16.0.1:80".parse().unwrap()],
        )]),
    )
    .await;
}

#[tokio::test]
async fn mac_internet_door_hub_address_is_refused() {
    // The policy snapshot names this address as the services origin.
    assert_mac_refuses(&["hub.orbit", "10.0.0.1"], HashMap::new()).await;
}

#[tokio::test]
async fn mac_internet_door_forged_orbit_headers_are_stripped() {
    check_headers(Route::Mac).await;
}

#[tokio::test(start_paused = true)]
async fn proxy_identity_unavailable_waits_then_refuses() {
    use orbit_proxy::identity::{Identity, resolve};
    use tokio::time::Instant;

    let proxy = identity_proxy().await;
    let lookup = || resolve(proxy.dir.path(), Ipv4Addr::LOCALHOST.into());
    let start = Instant::now();
    assert_eq!(lookup().await, Identity::Unavailable);
    assert!((Duration::from_secs(30)..Duration::from_secs(31)).contains(&start.elapsed()));

    let (identity, ()) = tokio::join!(lookup(), async {
        tokio::time::sleep(Duration::from_secs(2)).await;
        proxy.publish(1, Some(7));
    });
    assert_eq!(identity, Identity::Instance(7));
    proxy.publish(2, None);
    let start = Instant::now();
    assert_eq!(lookup().await, Identity::Unknown);
    assert_eq!(start.elapsed(), Duration::ZERO);
}

const INDEX: &str = "http://archive.example/ubuntu/dists/resolute/InRelease";

fn two_restricted_peers() -> serde_json::Value {
    serde_json::json!({"7": {"allow": ["only.example"]}, "8": {"allow": ["other.example"]}})
}

#[tokio::test]
async fn builder_fetch_with_restricted_peers() {
    let public = SocketAddr::from((PUBLIC_IP, 80));
    let dialer = Arc::new(TestDialer::new(
        HashMap::from([("archive.example".into(), vec![public])]),
        HashMap::from([
            (public, start_http_origin().await),
            ((PUBLIC_IP, 443).into(), start_tcp_echo().await),
        ]),
    ));
    let proxy = identity_proxy_with(Arc::clone(&dialer)).await;
    proxy.snapshot_of(1, &two_restricted_peers());
    let index = || send_http_via_proxy(proxy.addr, Method::GET, INDEX, "");

    proxy.publish_owner(1, Ipv4Addr::LOCALHOST, Some(Owner::Builder));
    assert_eq!(
        index().await,
        (
            StatusCode::OK,
            "GET /ubuntu/dists/resolute/InRelease host=archive.example proxy_conn=false body="
                .into()
        )
    );
    assert_eq!(
        connect_via_proxy(proxy.addr, "archive.example:443", b"hello").await,
        (StatusCode::OK, b"echo:hello".to_vec())
    );
    assert_eq!(dialer.connect_count(), 2);

    // The peers keep their own lists, and the address loses the access with its owner.
    for (revision, id, refusal) in [
        (2, Some(7), "egress.domain_not_allowed"),
        (3, Some(8), "egress.domain_not_allowed"),
        (4, None, "egress.identity_unavailable"),
    ] {
        proxy.publish(revision, id);
        assert_eq!(index().await, (StatusCode::FORBIDDEN, refusal.into()));
    }
    assert_eq!(dialer.connect_count(), 2);
}

#[tokio::test]
async fn builder_access_is_source_bound() {
    let private = |ip: [u8; 4]| SocketAddr::from((ip, 80));
    let dialer = Arc::new(TestDialer::new(
        HashMap::from([
            ("archive.example".into(), vec![private(PUBLIC_IP.octets())]),
            ("private.example".into(), vec![private([10, 253, 0, 1])]),
            (
                "mixed.example".into(),
                vec![private(PUBLIC_IP.octets()), private([192, 168, 1, 2])],
            ),
        ]),
        HashMap::new(),
    ));
    let proxy = identity_proxy_with(Arc::clone(&dialer)).await;
    proxy.snapshot(1, &["only.example"]);

    // Another address is the builder's, and what this guest says about itself changes nothing.
    proxy.publish_owner(1, Ipv4Addr::new(127, 0, 0, 2), Some(Owner::Builder));
    let mut guest = TcpStream::connect(proxy.addr).await.expect("connect guest");
    let request = format!(
        "GET {INDEX} HTTP/1.1\r\nHost: archive.example\r\nConnection: close\r\n\
         X-Orbit-Image-Build: orbit-instance-0123456789ab\r\nX-Orbit-Instance: 7\r\n\
         X-Forwarded-For: 127.0.0.2\r\nForwarded: for=127.0.0.2\r\n\r\n"
    );
    guest
        .write_all(request.as_bytes())
        .await
        .expect("write request");
    let mut response = String::new();
    guest
        .read_to_string(&mut response)
        .await
        .expect("read response");
    assert!(response.starts_with("HTTP/1.1 403"), "{response}");
    assert!(
        response.contains("egress.identity_unavailable"),
        "{response}"
    );
    assert_eq!(dialer.resolved_hosts(), Vec::<String>::new());

    // The builder itself reaches no private address and no Orbit service, the snapshot's services origin included.
    proxy.publish_owner(2, Ipv4Addr::LOCALHOST, Some(Owner::Builder));
    for host in [
        "hub.orbit",
        "localhost",
        "10.0.0.1:8080",
        "10.253.0.1",
        "100.64.0.1",
        "169.254.169.254",
        "[::1]",
        "private.example",
        "mixed.example",
    ] {
        let uri = format!("http://{host}/api/v1/annotations");
        assert_eq!(
            send_http_via_proxy(proxy.addr, Method::GET, &uri, "")
                .await
                .0,
            StatusCode::FORBIDDEN,
            "{host}"
        );
        let authority = if host.ends_with(":8080") {
            host.to_owned()
        } else {
            format!("{host}:443")
        };
        assert_eq!(
            connect_via_proxy(proxy.addr, &authority, b"").await.0,
            StatusCode::FORBIDDEN,
            "{host}"
        );
    }
    assert_eq!(dialer.connect_count(), 0);
}
