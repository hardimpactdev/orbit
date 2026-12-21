//! The bridge over real loopback sockets in this process.

use super::*;
use conn_panel_service_proto::SessionCapabilities;
use std::time::Instant;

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
    let server = BridgeServer::start(&config(None), HttpLimits::default())
        .await
        .expect("start");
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
    let server = BridgeServer::start(&config(None), HttpLimits::default())
        .await
        .expect("start");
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
async fn relays_answer_501_until_they_move_here_and_others_404() {
    let server = BridgeServer::start(&config(None), HttpLimits::default())
        .await
        .expect("start");
    let bearer = format!("Authorization: Bearer {}\r\n", server.bearer_token());
    for (method, path) in [
        ("POST", "/api/send"),
        ("GET", "/api/requests"),
        ("POST", "/api/requests"),
        ("GET", "/conn/events"),
        ("POST", "/conn/rpc"),
        ("POST", "/conn/pull-requests/diff"),
        ("POST", "/conn/host-action"),
        ("POST", "/mcp"),
        ("GET", "/api/desktop-nodes/status"),
    ] {
        let request = format!("{method} {path} HTTP/1.1\r\n{bearer}Content-Length: 2\r\n\r\n{{}}");
        let (status, _, body) = send(server.port(), request.as_bytes()).await;
        assert_eq!(status, 501, "{method} {path}");
        assert!(body.contains("error"), "a JSON error");
        // Without the token they are refused before anything else.
        let bare = format!("{method} {path} HTTP/1.1\r\nContent-Length: 0\r\n\r\n");
        assert_eq!(send(server.port(), bare.as_bytes()).await.0, 401, "{path}");
    }
    assert_eq!(
        send(server.port(), &get("/nope", &bearer)).await.0,
        404,
        "unknown"
    );
}

#[tokio::test]
async fn static_files_need_no_token_and_stay_inside_the_root() {
    let dir = fixture();
    std::fs::write(dir.path().join("../outside.txt"), "outside").ok();
    let server = BridgeServer::start(&config(Some(dir.path())), HttpLimits::default())
        .await
        .expect("start");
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
    let server = BridgeServer::start(&remote, HttpLimits::default())
        .await
        .expect("start");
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
    let server = BridgeServer::start(&config(None), HttpLimits::default())
        .await
        .expect("start");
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
    let server = BridgeServer::start(&config(None), limits)
        .await
        .expect("start");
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
    let server = BridgeServer::start(&config(None), HttpLimits::default())
        .await
        .expect("start");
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
