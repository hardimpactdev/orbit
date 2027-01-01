//! The bridge over real loopback sockets in this process.

use super::*;
use crate::relay::RelayEvent;
use conn_orbit::panels::bridge_guard::{FORMER_HUB_HOST, HubIdentity};
use conn_panel_service_proto::SessionCapabilities;
use std::time::Instant;
use tokio::sync::mpsc;

/// A bridge whose relay events the test receives itself (it plays the core).
async fn start_with(
    config: &SessionConfig,
    limits: HttpLimits,
) -> (BridgeServer, mpsc::Receiver<RelayEvent>) {
    let hub = Arc::new(HubIdentity::fixed(
        &["https://hub.invalid"],
        &["10.255.255.1".parse().expect("ip")],
    ));
    let (relay, events) = RelayShared::new(hub);
    let server = BridgeServer::start(config, limits, BridgeSessionId(1), relay)
        .await
        .expect("start");
    (server, events)
}

async fn start(config: &SessionConfig, limits: HttpLimits) -> BridgeServer {
    start_with(config, limits).await.0
}

fn config(root: Option<&std::path::Path>) -> SessionConfig {
    SessionConfig {
        panel_id: "api".into(),
        registration_id: None,
        is_remote: false,
        mounted_origin: None,
        static_root: root.map(std::path::Path::to_path_buf),
        entry_rel_path: root.map(|_| "dist/index.html".to_owned()),
        capabilities: SessionCapabilities { api_send: true },
        context_key: None,
        upstream_key: None,
        upstream_connected: false,
        orbit_tasks_status: Default::default(),
        observe_api_responses: false,
        requests_store_trusted: false,
        requests_store_root: None,
        requests_origin: None,
        requests_scope: None,
        mcp_store_path: None,
        mcp_context: None,
        mcp_editor_visible: false,
        nodes_route: None,
        owner_panel_key: None,
        host_compat_fingerprint: None,
        cef_page_id: None,
        cef_document_id: None,
        cef_nav_seq: None,
        cef_host_incarnation: None,
        webmcp_console_prefix: None,
        webmcp_invocation_key: None,
    }
}

fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("dist/assets")).expect("dirs");
    std::fs::write(dir.path().join("dist/index.html"), "<html>entry</html>").expect("entry");
    std::fs::write(dir.path().join("dist/assets/app.js"), "app()").expect("asset");
    dir
}

/// Sends `request` as is and returns the status and body of the answer.
async fn send(port: u16, request: &[u8]) -> (u16, String, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect");
    stream.write_all(request).await.expect("write");
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer).await;
    parse(&answer)
}

fn parse(answer: &[u8]) -> (u16, String, String) {
    let text = String::from_utf8_lossy(answer).into_owned();
    let status = text
        .split(' ')
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    (status, head.to_owned(), body.to_owned())
}

fn get(path: &str, headers: &str) -> Vec<u8> {
    format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{headers}\r\n").into_bytes()
}

#[tokio::test]
async fn health_needs_the_token_and_the_mounted_origin() {
    let server = start(&config(None), HttpLimits::default()).await;
    let port = server.port();
    let bearer = format!("Authorization: Bearer {}\r\n", server.bearer_token());
    assert_eq!(server.bearer_token().len(), 64, "256 bits in hex");

    let (status, _, body) = send(port, &get("/health", &bearer)).await;
    assert_eq!(status, 200, "no Origin: a native caller");
    assert_eq!(body, r#"{"ok":true,"panel":"api"}"#, "the health body");

    assert_eq!(send(port, &get("/health", "")).await.0, 401, "no token");
    let wrong = format!("Authorization: Bearer {}\r\n", "0".repeat(64));
    assert_eq!(
        send(port, &get("/health", &wrong)).await.0,
        401,
        "wrong token"
    );

    let own = format!("{bearer}Origin: http://127.0.0.1:{port}\r\n");
    assert_eq!(send(port, &get("/health", &own)).await.0, 200, "own origin");
    // A loopback origin CORS admits is still not the mounted origin.
    for origin in [
        "http://localhost:5173",
        "http://127.0.0.1:1",
        "null",
        "https://evil.test",
    ] {
        let headers = format!("{bearer}Origin: {origin}\r\n");
        assert_eq!(
            send(port, &get("/health", &headers)).await.0,
            403,
            "{origin}"
        );
    }

    // A mounted origin replaces the bridge's own.
    let mut mounted = config(None);
    mounted.mounted_origin = Some("https://panel.example".into());
    server.update(&mounted);
    let headers = format!("{bearer}Origin: https://panel.example\r\n");
    let (status, head, _) = send(port, &get("/health", &headers)).await;
    assert_eq!(status, 200, "the mounted origin");
    assert!(
        head.contains("Access-Control-Allow-Origin: https://panel.example"),
        "CORS for it: {head}"
    );
    assert_eq!(
        send(port, &get("/health", &own)).await.0,
        403,
        "own origin no more"
    );
    assert_eq!(server.port(), port, "same port");
}

#[tokio::test]
async fn preflights_admit_loopback_and_the_mounted_origin_only() {
    let server = start(&config(None), HttpLimits::default()).await;
    let options = |origin: &str| {
        format!("OPTIONS /api/send HTTP/1.1\r\nOrigin: {origin}\r\n\r\n").into_bytes()
    };
    let (status, head, _) = send(server.port(), &options("http://localhost:3000")).await;
    assert_eq!(status, 204, "loopback");
    assert!(
        head.contains("Access-Control-Allow-Origin: http://localhost:3000"),
        "{head}"
    );
    assert_eq!(
        send(server.port(), &options("https://evil.test")).await.0,
        403,
        "a web origin"
    );
    assert_eq!(
        send(server.port(), &options("http://localhost:99999"))
            .await
            .0,
        403,
        "no such port"
    );
}

#[tokio::test]
async fn ungranted_mcp_and_nodes_answer_403_and_others_404() {
    let server = start(&config(None), HttpLimits::default()).await;
    let bearer = format!("Authorization: Bearer {}\r\n", server.bearer_token());
    for (method, path, error) in [
        ("POST", "/mcp", "Missing capability: api.send"),
        (
            "GET",
            "/api/desktop-nodes/status",
            "Nodes relay grant required",
        ),
    ] {
        let request = format!("{method} {path} HTTP/1.1\r\n{bearer}Content-Length: 2\r\n\r\n{{}}");
        let (status, _, body) = send(server.port(), request.as_bytes()).await;
        assert_eq!(status, 403, "{method} {path}");
        assert!(body.contains(error), "{body}");
    }
    for (method, path) in [
        ("POST", "/api/send"),
        ("GET", "/api/requests"),
        ("POST", "/api/requests"),
        ("GET", "/conn/events"),
        ("POST", "/conn/rpc"),
        ("POST", "/conn/pull-requests/diff"),
        ("POST", "/conn/host-action"),
        ("POST", "/mcp"),
    ] {
        // Without the token they are refused before anything else.
        let bare = format!("{method} {path} HTTP/1.1\r\nContent-Length: 0\r\n\r\n");
        assert_eq!(send(server.port(), bare.as_bytes()).await.0, 401, "{path}");
    }
    for (method, path) in [
        ("GET", "/nope"),
        ("GET", "/api/send"),
        ("GET", "/conn/other"),
    ] {
        let request = format!("{method} {path} HTTP/1.1\r\n{bearer}\r\n");
        assert_eq!(
            send(server.port(), request.as_bytes()).await.0,
            404,
            "{method} {path}"
        );
    }
}

#[tokio::test]
async fn static_files_need_no_token_and_stay_inside_the_root() {
    let dir = fixture();
    std::fs::write(dir.path().join("../outside.txt"), "outside").ok();
    let server = start(&config(Some(dir.path())), HttpLimits::default()).await;
    let port = server.port();
    let (status, head, body) = send(port, &get("/panels/api/", "")).await;
    assert_eq!(
        (status, body.as_str()),
        (200, "<html>entry</html>"),
        "the entry"
    );
    assert!(head.contains("text/html"), "{head}");
    assert_eq!(
        send(port, &get("/panels/api", "")).await.2,
        "<html>entry</html>",
        "bare"
    );
    let (status, head, body) = send(port, &get("/panels/api/assets/app.js?v=1", "")).await;
    assert_eq!((status, body.as_str()), (200, "app()"), "beside the entry");
    assert!(head.contains("application/javascript"), "{head}");
    for bad in [
        "/panels/api/../x",
        "/panels/api/%2e%2e/%2e%2e/outside.txt",
        "/panels/api/a%00",
    ] {
        assert_eq!(send(port, &get(bad, "")).await.0, 403, "{bad}");
    }
    assert_eq!(
        send(port, &get("/panels/other/", "")).await.0,
        404,
        "another panel"
    );
    assert_eq!(send(port, &get("/panels//", "")).await.0, 404, "no panel");
}

#[tokio::test]
async fn a_remote_panel_gets_no_static_files() {
    let dir = fixture();
    let mut remote = config(Some(dir.path()));
    remote.is_remote = true;
    remote.mounted_origin = Some("https://panel.example".into());
    assert!(validate_config(&remote).is_err(), "a root is refused");
    remote.static_root = None;
    assert!(validate_config(&remote).is_err(), "an entry too");
    remote.entry_rel_path = None;
    validate_config(&remote).expect("without both");
    let server = start(&remote, HttpLimits::default()).await;
    assert_eq!(
        send(server.port(), &get("/panels/api/", "")).await.0,
        404,
        "none"
    );
}

#[test]
fn configurations_are_checked() {
    let dir = fixture();
    validate_config(&config(Some(dir.path()))).expect("valid");
    validate_config(&config(None)).expect("no files");
    let bad = |edit: &dyn Fn(&mut SessionConfig)| {
        let mut config = config(Some(dir.path()));
        edit(&mut config);
        validate_config(&config).is_err()
    };
    assert!(bad(&|c| c.panel_id = String::new()), "empty id");
    assert!(bad(&|c| c.panel_id = "a/b".into()), "path id");
    assert!(bad(&|c| c.panel_id = "..".into()), "dot id");
    assert!(
        bad(&|c| c.entry_rel_path = Some("../x.html".into())),
        "escaping entry"
    );
    assert!(
        bad(&|c| c.entry_rel_path = Some("/x.html".into())),
        "absolute entry"
    );
    assert!(bad(&|c| c.entry_rel_path = None), "root without entry");
    assert!(
        bad(&|c| c.static_root = Some("relative".into())),
        "relative root"
    );
    assert!(
        bad(&|c| c.static_root = Some(dir.path().join("dist/index.html"))),
        "a file root"
    );
    assert!(
        bad(&|c| c.mounted_origin = Some("https://a.test/path".into())),
        "a path"
    );
    assert!(
        bad(&|c| c.mounted_origin = Some("ftp://a.test".into())),
        "a scheme"
    );
    assert!(
        !bad(&|c| c.mounted_origin = Some("http://[::1]:8080".into())),
        "v6"
    );
}

#[tokio::test]
async fn heads_are_capped_and_checked() {
    let server = start(&config(None), HttpLimits::default()).await;
    let mut big = b"GET /health HTTP/1.1\r\nX-Pad: ".to_vec();
    big.extend(std::iter::repeat_n(b'a', MAX_HEAD_BYTES));
    big.extend_from_slice(b"\r\n\r\n");
    assert_eq!(send(server.port(), &big).await.0, 431, "over 64 KiB");
    // Just under the cap is read.
    let mut fits = b"GET /health HTTP/1.1\r\nX-Pad: ".to_vec();
    fits.extend(std::iter::repeat_n(b'a', MAX_HEAD_BYTES - 64));
    fits.extend_from_slice(b"\r\n\r\n");
    assert_eq!(
        send(server.port(), &fits).await.0,
        401,
        "read, then refused"
    );
    for bad in [
        &b"GARBAGE\r\n\r\n"[..],
        b"GET /health\r\n\r\n",
        b"GET health HTTP/1.1\r\n\r\n",
        b"GET /health HTTP/1.1\r\nNoColon\r\n\r\n",
        b"GET /health HTTP/1.1\r\nContent-Length: x\r\n\r\n",
        b"GET /health HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n",
        b"GET /health HTTP/1.1\r\nBad Name: 1\r\n\r\n",
    ] {
        assert_eq!(
            send(server.port(), bad).await.0,
            400,
            "{}",
            String::from_utf8_lossy(bad)
        );
    }
    assert_eq!(
        send(
            server.port(),
            b"POST /api/send HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n"
        )
        .await
        .0,
        501,
        "chunked bodies"
    );
    let huge = format!(
        "POST /api/send HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
        MAX_BODY_BYTES + 1
    );
    assert_eq!(
        send(server.port(), huge.as_bytes()).await.0,
        413,
        "body cap"
    );
}

#[tokio::test]
async fn a_slow_head_or_body_times_out_at_the_absolute_deadline() {
    let limits = HttpLimits {
        read_timeout: Duration::from_millis(300),
        ..HttpLimits::default()
    };
    let server = start(&config(None), limits).await;
    let port = server.port();

    // A head that never ends.
    let started = Instant::now();
    let (status, _, _) = send(port, b"GET /health HTTP/1.1\r\n").await;
    assert_eq!(status, 408, "a partial head");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );

    // A head trickled byte by byte cannot extend the deadline.
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect");
    let started = Instant::now();
    let trickle = async {
        for byte in b"GET /health HTTP/1.1\r\nX-Slow: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" {
            if stream.write_all(&[*byte]).await.is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        let mut answer = Vec::new();
        let _ = stream.read_to_end(&mut answer).await;
        answer
    };
    let answer = trickle.await;
    let ended = started.elapsed();
    let status = parse(&answer).0;
    assert!(
        status == 408 || status == 0,
        "408 or a closed socket: {status}"
    );
    assert!(ended < Duration::from_secs(3), "{ended:?}");

    // A body that stalls.
    let started = Instant::now();
    let (status, _, _) = send(
        port,
        b"POST /api/send HTTP/1.1\r\nContent-Length: 100\r\n\r\n0123456789",
    )
    .await;
    assert_eq!(status, 408, "a partial body");
    assert!(started.elapsed() < Duration::from_secs(3), "bounded");
}

#[tokio::test]
async fn dropping_the_server_closes_its_port() {
    let server = start(&config(None), HttpLimits::default()).await;
    let port = server.port();
    // An idle connection held open is closed with it.
    let mut idle = TcpStream::connect(("127.0.0.1", port)).await.expect("idle");
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(server);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        TcpStream::connect(("127.0.0.1", port)).await.is_err(),
        "nothing listens"
    );
    let mut buf = [0u8; 1];
    let read = tokio::time::timeout(Duration::from_secs(2), idle.read(&mut buf)).await;
    assert!(
        matches!(read, Ok(Ok(0) | Err(_))),
        "the idle connection ended: {read:?}"
    );
}

// ---------------------------------------------------------------------------------------------
// Relays
// ---------------------------------------------------------------------------------------------

/// A one-shot HTTP target answering `status` with `extra` headers; its body is the request head
/// it received.
async fn target(status: &'static str, extra: &'static str) -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut head = Vec::new();
            let mut chunk = [0u8; 4096];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => head.extend_from_slice(&chunk[..n]),
                }
            }
            let answer = format!(
                "HTTP/1.1 {status}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
                head.len()
            );
            let _ = stream.write_all(answer.as_bytes()).await;
            let _ = stream.write_all(&head).await;
            let _ = stream.shutdown().await;
        }
    });
    port
}

fn post(path: &str, headers: &str, body: &str) -> Vec<u8> {
    format!(
        "POST {path} HTTP/1.1\r\nHost: x\r\n{headers}Content-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn bearer(server: &BridgeServer) -> String {
    format!("Authorization: Bearer {}\r\n", server.bearer_token())
}

fn json_of(body: &str) -> serde_json::Value {
    serde_json::from_str(body).unwrap_or_else(|err| panic!("{err}: {body}"))
}

fn store_config(root: &std::path::Path) -> SessionConfig {
    let mut config = config(None);
    config.registration_id = Some("api-addon".into());
    config.requests_store_trusted = true;
    config.requests_store_root = Some(root.to_path_buf());
    config.requests_scope = Some(conn_panel_service_proto::RequestsScopeConfig {
        environment: "env-a".into(),
        project: "p1".into(),
        primary: false,
    });
    config
}

#[tokio::test]
async fn api_send_relays_without_redirects_and_screens_the_hub() {
    let (server, mut events) = start_with(&config(None), HttpLimits::default()).await;
    let port = server.port();
    let auth = bearer(&server);
    let redirect = target("302 Found", "Location: http://127.0.0.1:1/elsewhere\r\n").await;
    let send_body = serde_json::json!({
        "method": "GET",
        "url": format!("http://127.0.0.1:{redirect}/start"),
        "headers": [],
        "body": null,
    })
    .to_string();
    let (status, _, body) = send(port, &post("/api/send", &auth, &send_body)).await;
    assert_eq!(status, 200, "relayed: {body}");
    let answer = json_of(&body);
    assert_eq!(answer["status"], 302, "the redirect comes back as it is");
    assert!(answer["error"].is_null(), "no error: {answer}");

    // A Hub credential endpoint, by address: refused before anything is sent.
    let refused = serde_json::json!({
        "method": "GET", "url": "http://10.255.255.1/api/v1/github/token", "headers": [],
        "body": null,
    })
    .to_string();
    let (status, _, body) = send(port, &post("/api/send", &auth, &refused)).await;
    assert_eq!(status, 403, "refused: {body}");
    assert!(body.contains("github-token"), "{body}");

    // At the host the Hub had before too, by URL or by routing header, though this bridge was
    // given neither that name nor an address of it.
    let unsent = target("200 OK", "").await;
    for (url, headers) in [
        (
            format!("https://{FORMER_HUB_HOST}/api/v1/github/token"),
            serde_json::json!([]),
        ),
        (
            format!("http://127.0.0.1:{unsent}/api/v1/github/token"),
            serde_json::json!([{"name": "X-Forwarded-Host", "value": FORMER_HUB_HOST}]),
        ),
    ] {
        let former = serde_json::json!({
            "method": "GET", "url": url, "headers": headers, "body": null,
        })
        .to_string();
        let (status, _, body) = send(port, &post("/api/send", &auth, &former)).await;
        assert_eq!(status, 403, "{url}: {body}");
        assert!(body.contains("github-token"), "{url}: {body}");
    }

    // A routing header naming the Hub makes it a Hub request: routing headers are dropped.
    let echo = target("200 OK", "").await;
    let routed = serde_json::json!({
        "method": "GET", "url": format!("http://127.0.0.1:{echo}/x"),
        "headers": [{"name": "X-Forwarded-Host", "value": "hub.invalid"},
                    {"name": "X-Kept", "value": "yes"}],
        "body": null,
    })
    .to_string();
    let (status, _, body) = send(port, &post("/api/send", &auth, &routed)).await;
    assert_eq!(status, 200, "{body}");
    let echoed = json_of(&body)["body"]
        .as_str()
        .expect("text")
        .to_ascii_lowercase();
    assert!(!echoed.contains("x-forwarded-host"), "stripped: {echoed}");
    assert!(echoed.contains("x-kept: yes"), "others kept: {echoed}");

    // Bad payloads and the switch.
    assert_eq!(
        send(port, &post("/api/send", &auth, "{")).await.0,
        400,
        "bad JSON"
    );
    let mut off = config(None);
    off.capabilities.api_send = false;
    server.update(&off);
    assert_eq!(
        send(port, &post("/api/send", &auth, &send_body)).await.0,
        403,
        "no switch"
    );
    assert!(
        events.try_recv().is_err(),
        "nothing observed without a store"
    );
}

#[tokio::test]
async fn api_send_reports_responses_only_for_an_observing_store_session() {
    let dir = tempfile::tempdir().expect("dir");
    let mut observing = store_config(dir.path());
    observing.observe_api_responses = true;
    let (server, mut events) = start_with(&observing, HttpLimits::default()).await;
    let auth = bearer(&server);
    let send_to = |port: u16| {
        serde_json::json!({
            "method": "GET", "url": format!("http://127.0.0.1:{port}/o"), "headers": [], "body": null,
        })
        .to_string()
    };
    // A response without toolbar headers reaches the page only.
    let plain = target("200 OK", "").await;
    let (status, _, answer) = send(server.port(), &post("/api/send", &auth, &send_to(plain))).await;
    assert_eq!(status, 200, "relayed");
    assert!(
        !json_of(&answer)["body"]
            .as_str()
            .unwrap_or_default()
            .is_empty(),
        "the page gets the body"
    );
    assert!(
        events.try_recv().is_err(),
        "no toolbar headers, no observation"
    );

    for (header, extra) in [
        ("X-Toolbar", "X-Toolbar: e30=\r\n"),
        ("x-toolbar-summary", "x-toolbar-summary: e30=\r\n"),
    ] {
        let toolbar = target("200 OK", extra).await;
        let (status, _, answer) =
            send(server.port(), &post("/api/send", &auth, &send_to(toolbar))).await;
        assert_eq!(status, 200, "relayed");
        let answer = json_of(&answer);
        let page_body = answer["body"].as_str().expect("body").to_owned();
        assert!(!page_body.is_empty(), "the page still gets the whole body");
        match events.try_recv() {
            Ok(RelayEvent::ApiObserved {
                method,
                response,
                capture,
                ..
            }) => {
                assert_eq!(method, "GET", "method");
                assert_eq!(response.status, 200, "status");
                assert!(
                    response
                        .headers
                        .iter()
                        .any(|h| h.name.eq_ignore_ascii_case(header) && h.value == "e30="),
                    "{header} intact"
                );
                assert_eq!(
                    response.size,
                    answer["size"].as_u64().expect("size"),
                    "the size the page saw"
                );
                assert!(response.body.is_empty(), "no body crosses IPC");
                assert_eq!(
                    capture.registration_id.as_deref(),
                    Some("api-addon"),
                    "captured"
                );
            }
            other => panic!("expected an observation, got {other:?}"),
        }
    }
    let body = send_to(target("200 OK", "x-toolbar: e30=\r\n").await);
    let mut quiet = observing.clone();
    quiet.observe_api_responses = false;
    server.update(&quiet);
    let (status, _, _) = send(server.port(), &post("/api/send", &auth, &body)).await;
    assert_eq!(status, 200, "still answered");
    assert!(events.try_recv().is_err(), "not observed");
}

#[tokio::test]
async fn saved_requests_reach_the_held_project_only() {
    let dir = tempfile::tempdir().expect("dir");
    let config = store_config(dir.path());
    let (server, _events) = start_with(&config, HttpLimits::default()).await;
    let port = server.port();
    let auth = bearer(&server);
    let (status, _, body) = send(port, &get("/api/requests", &auth)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        json_of(&body),
        serde_json::json!({"scope": "p1", "project": null}),
        "empty"
    );

    let request = |id: &str, url: &str| serde_json::json!({"id": id, "method": "GET", "url": url, "headers": [], "body": ""});
    let save = serde_json::json!({
        "scope": "p1",
        "project": {"requests": [request("a", "http://a.test/1")], "selectedId": "a"},
    })
    .to_string();
    let (status, _, body) = send(port, &post("/api/requests", &auth, &save)).await;
    assert_eq!(status, 200, "{body}");
    assert!(
        dir.path().join("api-requests.json").exists(),
        "the API Client's file"
    );
    // Another writer added `b`; a save from `base` keeps it.
    let merged = serde_json::json!({
        "scope": "p1",
        "base": {"requests": [request("a", "http://a.test/1")], "selectedId": "a"},
        "project": {"requests": [request("a", "http://a.test/2"), request("c", "http://c.test")],
                    "selectedId": "a"},
    })
    .to_string();
    let (status, _, body) = send(port, &post("/api/requests", &auth, &merged)).await;
    assert_eq!(status, 200, "{body}");
    let urls: Vec<String> = json_of(&body)["project"]["requests"]
        .as_array()
        .expect("requests")
        .iter()
        .map(|r| r["url"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(urls, ["http://a.test/2", "http://c.test"], "merged by id");

    let other = serde_json::json!({"scope": "p2", "project": {"requests": []}}).to_string();
    assert_eq!(
        send(port, &post("/api/requests", &auth, &other)).await.0,
        409,
        "not held"
    );
    let wrong = format!("{auth}Origin: http://127.0.0.1:{port}\r\n");
    assert_eq!(
        send(port, &get("/api/requests", &wrong)).await.0,
        200,
        "own origin"
    );
    let mut elsewhere = config.clone();
    elsewhere.requests_origin = Some("http://localhost:5173".into());
    server.update(&elsewhere);
    assert_eq!(
        send(port, &get("/api/requests", &wrong)).await.0,
        403,
        "not the requests origin"
    );

    // A remote panel holding the grant keeps its store; without trust there is none.
    let mut remote = config.clone();
    remote.is_remote = true;
    remote.mounted_origin = Some("https://panel.test".into());
    server.update(&remote);
    assert_eq!(
        send(port, &get("/api/requests", &auth)).await.0,
        200,
        "remote allowed"
    );
    let mut untrusted = config.clone();
    untrusted.requests_store_trusted = false;
    server.update(&untrusted);
    assert_eq!(
        send(port, &get("/api/requests", &auth)).await.0,
        404,
        "no store"
    );
}

/// The scope the shell names for a panel of General (`requests_scope_config` in the browser
/// panel's `web_panel.rs`).
fn general_scope() -> conn_panel_service_proto::RequestsScopeConfig {
    conn_panel_service_proto::RequestsScopeConfig {
        environment: String::new(),
        project: conn_api_client::store::GENERAL_REQUESTS_SCOPE.into(),
        primary: false,
    }
}

#[tokio::test]
async fn general_requests_scope_round_trips_through_the_session() {
    let dir = tempfile::tempdir().expect("dir");
    let mut general = store_config(dir.path());
    general.requests_scope = Some(general_scope());
    let first = start(&general, HttpLimits::default()).await;
    let second = start(&general, HttpLimits::default()).await;
    // Both pages read General before either saved.
    let mut scopes = Vec::new();
    for server in [&first, &second] {
        let (status, _, body) = send(server.port(), &get("/api/requests", &bearer(server))).await;
        assert_eq!(status, 200, "{body}");
        let read = json_of(&body);
        assert!(read["project"].is_null(), "nothing saved yet: {read}");
        scopes.push(read["scope"].as_str().expect("a named scope").to_owned());
    }
    for ((server, scope), id) in [&first, &second].into_iter().zip(&scopes).zip(["a", "b"]) {
        let save = serde_json::json!({
            "scope": scope,
            "base": null,
            "project": {
                "requests": [{"id": id, "method": "GET", "url": format!("http://{id}.test"),
                              "headers": [], "body": ""}],
                "selectedId": id,
            },
        })
        .to_string();
        let (status, _, body) = send(
            server.port(),
            &post("/api/requests", &bearer(server), &save),
        )
        .await;
        assert_eq!(status, 200, "{body}");
    }
    let ids = |body: &str| {
        let mut ids: Vec<String> = json_of(body)["project"]["requests"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|request| request["id"].as_str().map(str::to_owned))
            .collect();
        ids.sort();
        ids
    };
    for server in [&first, &second] {
        let (_, _, body) = send(server.port(), &get("/api/requests", &bearer(server))).await;
        assert_eq!(ids(&body), ["a", "b"], "both saves are kept");
    }

    // A project that is called what General's scope or key is called has another bucket.
    let general_key = conn_api_client::store::ApiProjectScope::general()
        .key()
        .to_owned();
    for name in ["general", " general", &general_key] {
        let mut project = store_config(dir.path());
        project.requests_scope = Some(conn_panel_service_proto::RequestsScopeConfig {
            environment: "env-a".into(),
            project: name.into(),
            primary: true,
        });
        let server = start(&project, HttpLimits::default()).await;
        let (_, _, body) = send(server.port(), &get("/api/requests", &bearer(&server))).await;
        let read = json_of(&body);
        assert!(read["project"].is_null(), "{name:?}: {read}");
        assert_ne!(read["scope"], scopes[0].as_str(), "{name:?}");
    }
    let (_, _, body) = send(first.port(), &get("/api/requests", &bearer(&first))).await;
    assert_eq!(ids(&body), ["a", "b"], "and takes none of General's");

    // No project and an empty one name no scope, and General is not reachable from there.
    for scope in [
        None,
        Some(conn_panel_service_proto::RequestsScopeConfig {
            environment: "env-a".into(),
            project: String::new(),
            primary: true,
        }),
    ] {
        let mut none = store_config(dir.path());
        none.requests_scope = scope;
        let server = start(&none, HttpLimits::default()).await;
        let (_, _, body) = send(server.port(), &get("/api/requests", &bearer(&server))).await;
        assert_eq!(
            json_of(&body),
            serde_json::json!({"scope": null, "project": null})
        );
        let save = serde_json::json!({"scope": scopes[0], "project": {"requests": []}}).to_string();
        let (status, ..) = send(
            server.port(),
            &post("/api/requests", &bearer(&server), &save),
        )
        .await;
        assert_eq!(status, 409, "not this session's scope");
    }
}

/// Reads `n` complete SSE events (skipping keepalives) from a stream.
async fn read_events(stream: &mut TcpStream, n: usize) -> Vec<(String, serde_json::Value)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let text = String::from_utf8_lossy(&buf).into_owned();
        // The head comes only in the first read of a stream.
        let body = text
            .split_once("\r\n\r\n")
            .map_or(text.as_str(), |(_, body)| body);
        let events: Vec<(String, serde_json::Value)> = body
            .split("\n\n")
            .filter(|block| block.starts_with("event: "))
            .filter_map(|block| {
                let (name, data) = block.split_once('\n')?;
                Some((
                    name.strip_prefix("event: ")?.to_owned(),
                    serde_json::from_str(data.strip_prefix("data: ")?).ok()?,
                ))
            })
            .collect();
        if events.len() >= n {
            return events;
        }
        let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk))
            .await
            .expect("an event in time")
            .expect("read");
        assert!(read > 0, "the stream ended early: {text}");
        buf.extend_from_slice(&chunk[..read]);
    }
}

#[tokio::test]
async fn event_streams_start_with_a_snapshot_and_end_when_revoked() {
    let mut on = config(None);
    on.upstream_connected = true;
    on.orbit_tasks_status = conn_panel_service_proto::OrbitTasksStatus::Live;
    let server = start(&on, HttpLimits::default()).await;
    let port = server.port();
    let auth = bearer(&server);
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect");
    stream
        .write_all(&get("/conn/events", &auth))
        .await
        .expect("write");
    let events = read_events(&mut stream, 2).await;
    assert_eq!(
        events,
        [
            (
                "connection".to_owned(),
                serde_json::json!({"connected": true})
            ),
            (
                "orbit.tasks.status".to_owned(),
                serde_json::json!({"status": "live"})
            ),
        ],
        "the initial snapshot"
    );
    server
        .shared()
        .sse
        .push(&crate::sse::connection_event(false));
    assert_eq!(
        read_events(&mut stream, 1).await[0].1["connected"],
        false,
        "pushed"
    );

    // Seven more fill the session's eight streams; the ninth is refused.
    let mut others = Vec::new();
    for _ in 0..7 {
        let mut other = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect");
        other
            .write_all(&get("/conn/events", &auth))
            .await
            .expect("write");
        read_events(&mut other, 2).await;
        others.push(other);
    }
    assert_eq!(send(port, &get("/conn/events", &auth)).await.0, 429, "full");
    drop(others);

    // Revoking the switch ends the stream, and a reconnect is refused.
    let mut off = on.clone();
    off.capabilities.api_send = false;
    server.update(&off);
    let mut rest = Vec::new();
    let ended = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut rest)).await;
    assert!(ended.is_ok(), "the stream ended");
    assert_eq!(
        send(port, &get("/conn/events", &auth)).await.0,
        403,
        "admission re-checked"
    );
}

/// Only the two events that tell the session's state change what the next stream starts with.
#[test]
fn a_pushed_event_records_only_the_state_it_tells() {
    use crate::sse::record;
    use conn_panel_service_proto::{OrbitTasksStatus, SseEvent, SseEventName};
    let mut now = config(None);
    now.orbit_tasks_status = OrbitTasksStatus::Connecting;
    let event = |name, data| SseEvent { name, data };
    let status = |status: &str| {
        let data = serde_json::json!({ "status": status });
        event(SseEventName::OrbitTasksStatus, data)
    };
    for (told, wanted) in [
        ("live", OrbitTasksStatus::Live),
        ("polling", OrbitTasksStatus::Polling),
        ("connecting", OrbitTasksStatus::Connecting),
    ] {
        assert!(record(&status(told), &mut now), "{told} is new");
        assert_eq!(now.orbit_tasks_status, wanted, "{told}");
        assert!(!record(&status(told), &mut now), "{told} is known");
    }
    let connected = crate::sse::connection_event(true);
    assert!(record(&connected, &mut now), "connected is new");
    assert!(now.upstream_connected, "connected");

    let before = now.clone();
    for other in [
        status("offline"),
        event(SseEventName::OrbitTasksStatus, serde_json::Value::Null),
        event(
            SseEventName::Connection,
            serde_json::json!({ "status": "live" }),
        ),
        event(
            SseEventName::OrchestrationShell,
            serde_json::json!({ "status": "live", "connected": false }),
        ),
    ] {
        assert!(!record(&other, &mut now), "{other:?}");
    }
    assert_eq!(now, before, "nothing else is state");
}

#[tokio::test]
async fn forwarded_requests_are_checked_then_answered_with_the_bridge_envelopes() {
    use conn_panel_service_proto::ForwardOutcome;
    use serde_json::json;
    let (server, mut events) = start_with(&config(None), HttpLimits::default()).await;
    let port = server.port();
    let auth = bearer(&server);
    let rpc = |method: &str| json!({"method": method, "payload": {"x": 1}}).to_string();
    assert_eq!(
        send(port, &post("/conn/rpc", &auth, "{")).await.0,
        400,
        "bad JSON"
    );
    assert_eq!(
        send(port, &post("/conn/rpc", &auth, &rpc("thread.delete")))
            .await
            .0,
        403,
        "not allowed"
    );
    let huge = format!(
        "{{\"method\":\"pullRequests.list\",\"payload\":\"{}\"}}",
        "a".repeat(4 << 20)
    );
    assert_eq!(
        send(port, &post("/conn/rpc", &auth, &huge)).await.0,
        413,
        "over 4 MiB"
    );
    let bad_action = json!({"action": "openExternal", "url": "javascript:x"}).to_string();
    assert_eq!(
        send(port, &post("/conn/host-action", &auth, &bad_action))
            .await
            .0,
        400,
        "url"
    );
    assert_eq!(
        send(port, &post("/conn/pull-requests/diff", &auth, "{}"))
            .await
            .0,
        400,
        "typed diff input"
    );
    for prompt in [
        " \n".to_owned(),
        "x".repeat(conn_panel_service_proto::MAX_PROMPT_BYTES + 1),
    ] {
        let start = json!({"action": "startOrchestratorThread", "prompt": prompt}).to_string();
        assert_eq!(
            send(port, &post("/conn/host-action", &auth, &start))
                .await
                .0,
            400,
            "blank or oversized orchestrator prompt"
        );
    }
    assert!(
        events.try_recv().is_err(),
        "nothing refused reached the core"
    );

    // A valid start reaches the shell as exactly what the page sent, answered `{"ok":true}`.
    let start =
        json!({"action": "startOrchestratorThread", "prompt": "Triage task 42"}).to_string();
    let answer =
        tokio::spawn(async move { send(port, &post("/conn/host-action", &auth, &start)).await });
    let Some(RelayEvent::Forward { reply, request, .. }) = events.recv().await else {
        panic!("no forward");
    };
    assert_eq!(
        request,
        conn_panel_service_proto::ForwardKind::HostAction {
            action: conn_panel_service_proto::HostPanelAction::StartOrchestratorThread {
                prompt: "Triage task 42".into(),
            },
        }
    );
    let _ = reply.send(crate::relay::ForwardResult::Outcome(ForwardOutcome::Ok {
        result: json!(null),
    }));
    let (got, _, body) = answer.await.expect("answer");
    assert_eq!((got, json_of(&body)), (200, json!({"ok": true})));
    let auth = bearer(&server);

    let cases = [
        (
            false,
            ForwardOutcome::Ok {
                result: json!({"n": 1}),
            },
            200,
            json!({"ok": true, "result": {"n": 1}}),
        ),
        (
            true,
            ForwardOutcome::Ok {
                result: json!(null),
            },
            200,
            json!({"ok": true}),
        ),
        (
            false,
            ForwardOutcome::RpcDomainError {
                error: json!([{"_tag": "Fail"}]),
            },
            200,
            json!({"ok": false, "kind": "rpc", "error": [{"_tag": "Fail"}]}),
        ),
        (
            false,
            ForwardOutcome::UpstreamConnectionError {
                error: "gone".into(),
            },
            502,
            json!({"ok": false, "kind": "connection", "error": "gone"}),
        ),
        (
            false,
            ForwardOutcome::NoConnection,
            503,
            json!({"ok": false, "kind": "no_connection", "error": "Not connected to a Conn server"}),
        ),
        (
            true,
            ForwardOutcome::HostActionFull,
            429,
            json!({"error": "Host action queue is full"}),
        ),
        (
            true,
            ForwardOutcome::HostActionClosed,
            503,
            json!({"error": "Host action receiver closed"}),
        ),
        (
            false,
            ForwardOutcome::BadRequest {
                message: "no".into(),
            },
            400,
            json!({"error": "no"}),
        ),
        (
            false,
            ForwardOutcome::Forbidden {
                message: "no".into(),
            },
            403,
            json!({"error": "no"}),
        ),
    ];
    for (host_action, outcome, status, envelope) in cases {
        let request = if host_action {
            post(
                "/conn/host-action",
                &auth,
                &json!({"action": "openPullRequestsInbox"}).to_string(),
            )
        } else {
            post("/conn/rpc", &auth, &rpc("pullRequests.list"))
        };
        let answer = tokio::spawn(async move { send(port, &request).await });
        let Some(RelayEvent::Forward { reply, request, .. }) = events.recv().await else {
            panic!("no forward");
        };
        assert_eq!(request.is_host_action(), host_action, "kind");
        let _ = reply.send(crate::relay::ForwardResult::Outcome(outcome.clone()));
        let (got, _, body) = answer.await.expect("answer");
        assert_eq!((got, json_of(&body)), (status, envelope), "{outcome:?}");
    }
}

#[path = "mcp_nodes_tests.rs"]
mod mcp_nodes;
