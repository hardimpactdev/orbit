//! `send` against a local HTTP/1.1 server.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use base64::Engine as _;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use super::*;

/// What the test server received.
#[derive(Debug, Default)]
struct Received {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

async fn read_request(stream: &mut TcpStream) -> Option<Received> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(index) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break index;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut start = lines.next()?.split(' ');
    let mut received = Received {
        method: start.next()?.to_owned(),
        path: start.next()?.to_owned(),
        ..Received::default()
    };
    for line in lines {
        let (name, value) = line.split_once(':')?;
        received
            .headers
            .push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
    }
    let length: usize = received
        .headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| value.parse().ok())
        .unwrap_or(0);
    let mut body = buffer[head_end + 4..].to_vec();
    while body.len() < length {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    received.body = body;
    Some(received)
}

async fn respond(stream: &mut TcpStream, status: &str, headers: &[(&str, &str)], body: &[u8]) {
    let mut head = format!(
        "HTTP/1.1 {status}\r\nconnection: close\r\ncontent-length: {}\r\n",
        body.len()
    );
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body).await;
    let _ = stream.shutdown().await;
}

async fn handle(mut stream: TcpStream) {
    let Some(request) = read_request(&mut stream).await else {
        return;
    };
    match request.path.as_str() {
        "/echo" | "/echo?x=1" => {
            let headers: serde_json::Map<String, serde_json::Value> = request
                .headers
                .iter()
                .map(|(name, value)| (name.clone(), value.clone().into()))
                .collect();
            let body = serde_json::json!({
                "method": request.method,
                "path": request.path,
                "headers": headers,
                "body": String::from_utf8_lossy(&request.body),
            })
            .to_string();
            respond(
                &mut stream,
                "201 Created",
                &[
                    ("content-type", "application/json"),
                    ("x-multi", "a"),
                    ("x-multi", "b"),
                ],
                body.as_bytes(),
            )
            .await;
        }
        "/gzip" => {
            assert!(
                request
                    .headers
                    .iter()
                    .any(|(name, value)| name == "accept-encoding" && value.contains("gzip")),
                "client negotiates gzip"
            );
            respond(
                &mut stream,
                "200 OK",
                &[
                    ("content-type", "application/json"),
                    ("content-encoding", "gzip"),
                ],
                &[
                    31, 139, 8, 0, 0, 0, 0, 0, 2, 255, 171, 86, 74, 73, 44, 73, 84, 178, 138, 142,
                    173, 5, 0, 148, 100, 178, 94, 11, 0, 0, 0,
                ],
            )
            .await;
        }
        "/binary" => {
            respond(
                &mut stream,
                "200 OK",
                &[("content-type", "image/png")],
                &[0, 1, 2, 255],
            )
            .await;
        }
        "/untyped" => respond(&mut stream, "200 OK", &[], b"plain").await,
        "/large" => {
            let body = vec![b'a'; MAX_BODY_BYTES + 5];
            respond(
                &mut stream,
                "200 OK",
                &[("content-type", "text/plain")],
                &body,
            )
            .await;
        }
        "/slow" => {
            tokio::time::sleep(Duration::from_secs(3)).await;
            respond(&mut stream, "200 OK", &[], b"late").await;
        }
        "/redirect" => {
            respond(&mut stream, "302 Found", &[("location", "/echo")], b"").await;
        }
        _ => {
            respond(
                &mut stream,
                "404 Not Found",
                &[("content-type", "text/plain")],
                b"nope",
            )
            .await
        }
    }
}

async fn server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("binds a local port");
    let address = listener.local_addr().expect("has an address");
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(handle(stream));
        }
    });
    address
}

fn request(method: &str, url: String) -> ApiRequest {
    ApiRequest {
        method: method.to_owned(),
        url,
        headers: Vec::new(),
        body: None,
        timeout_ms: None,
    }
}

fn echoed(response: &ApiResponse) -> serde_json::Value {
    serde_json::from_str(&response.body).expect("echo body is JSON")
}

#[tokio::test]
async fn sends_get_with_headers_and_no_body() {
    let address = server().await;
    let mut get = request("get", format!("http://{address}/echo?x=1"));
    get.headers = vec![
        ApiHeader::new(" Accept ", "application/json"),
        ApiHeader::new("X-Toolbar", " 1 "),
        ApiHeader::new("  ", "skipped"),
    ];
    get.body = Some("ignored for GET".to_owned());
    let response = send(&get).await;
    assert_eq!(response.error, None, "no error");
    assert_eq!(
        (response.status, response.status_text.as_str()),
        (201, "Created"),
        "status"
    );
    assert_eq!(response.body_encoding, BodyEncoding::Text, "JSON is text");
    let echo = echoed(&response);
    assert_eq!(echo["method"], "GET", "upper-cased method");
    assert_eq!(echo["path"], "/echo?x=1", "path and query");
    assert_eq!(
        echo["headers"]["accept"], "application/json",
        "trimmed name"
    );
    assert_eq!(echo["headers"]["x-toolbar"], "1", "trimmed value");
    assert_eq!(echo["body"], "", "GET sends no body");
    assert_eq!(
        response.header("X-Multi"),
        Some("a, b"),
        "repeated headers joined"
    );
    let names: Vec<&str> = response.headers.iter().map(|h| h.name.as_str()).collect();
    let mut sorted = names.clone();
    sorted.sort_unstable();
    assert_eq!(names, sorted, "headers sorted by name");
    assert_eq!(response.size, response.body.len() as u64, "size");
    assert!(!response.truncated, "whole body");
    assert!(response.duration_ms >= 0.0, "duration");
    assert_eq!(
        response.url,
        format!("http://{address}/echo?x=1"),
        "final URL"
    );
}

#[tokio::test]
async fn sends_post_with_a_body() {
    let address = server().await;
    let mut post = request("POST", format!("http://{address}/echo"));
    post.headers = vec![ApiHeader::new("Content-Type", "application/json")];
    post.body = Some(r#"{"name":"é"}"#.to_owned());
    let response = send(&post).await;
    let echo = echoed(&response);
    assert_eq!(echo["method"], "POST", "method");
    assert_eq!(echo["body"], r#"{"name":"é"}"#, "body sent");
    assert_eq!(
        echo["headers"]["content-type"], "application/json",
        "content type"
    );
}

#[tokio::test]
async fn follows_redirects_and_reports_the_final_url() {
    let address = server().await;
    let response = send(&request("GET", format!("http://{address}/redirect"))).await;
    assert_eq!(response.status, 201, "followed");
    assert_eq!(response.url, format!("http://{address}/echo"), "final URL");

    let unfollowed =
        send_without_redirects(&request("GET", format!("http://{address}/redirect"))).await;
    assert_eq!(unfollowed.status, 302, "not followed");
    assert_eq!(
        unfollowed.header("location"),
        Some("/echo"),
        "location kept"
    );
    assert_eq!(
        unfollowed.url,
        format!("http://{address}/redirect"),
        "URL unchanged"
    );
}

#[tokio::test]
async fn encodes_binary_bodies_as_base64_and_untyped_as_text() {
    let address = server().await;
    let response = send(&request("GET", format!("http://{address}/binary"))).await;
    assert_eq!(response.body_encoding, BodyEncoding::Base64, "binary");
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(&response.body)
            .expect("valid base64"),
        [0, 1, 2, 255],
        "bytes kept"
    );
    assert_eq!(response.size, 4, "size");
    let response = send(&request("GET", format!("http://{address}/untyped"))).await;
    assert_eq!(
        (response.body_encoding, response.body.as_str()),
        (BodyEncoding::Text, "plain"),
        "no content type is text"
    );
    let response = send(&request("GET", format!("http://{address}/missing"))).await;
    assert_eq!(
        (response.error, response.status),
        (None, 404),
        "error statuses are responses"
    );
}

#[tokio::test]
async fn truncates_at_20_mb_and_reports_the_full_size() {
    let address = server().await;
    let response = send(&request("GET", format!("http://{address}/large"))).await;
    assert_eq!(response.error, None, "no error");
    assert!(response.truncated, "truncated");
    assert_eq!(response.size, (MAX_BODY_BYTES + 5) as u64, "full size");
    assert_eq!(response.body.len(), MAX_BODY_BYTES, "kept 20 MB");
}

#[tokio::test]
async fn truncation_respects_a_smaller_cap() {
    let address = server().await;
    let client = ApiClient::new().expect("client").with_max_body_bytes(3);
    let response = client
        .send(&request("GET", format!("http://{address}/untyped")))
        .await;
    assert_eq!(
        (response.body.as_str(), response.size, response.truncated),
        ("pla", 5, true),
        "cap"
    );
}

#[tokio::test]
async fn times_out() {
    let address = server().await;
    let mut slow = request("GET", format!("http://{address}/slow"));
    slow.timeout_ms = Some(200);
    let client = ApiClient::new().expect("client");
    let response = client.send(&slow).await;
    assert_eq!(hits(&client.attempts), 1, "no retry after timeout");
    assert_eq!(
        response.error.as_deref(),
        Some(TIMEOUT_ERROR),
        "timeout message"
    );
    assert_eq!(response.status, 0, "no status");
    assert_eq!(
        response.url,
        format!("http://{address}/slow"),
        "normalized URL"
    );
    assert!(response.duration_ms >= 200.0, "elapsed time reported");
}

#[tokio::test]
async fn rejects_bad_and_non_http_urls() {
    let response = send(&request("GET", "app.test/api".to_owned())).await;
    assert_eq!(response.error.as_deref(), Some(BAD_URL_ERROR), "bad URL");
    assert_eq!(
        (response.url.as_str(), response.duration_ms),
        ("app.test/api", 0.0),
        "as typed"
    );
    let response = send(&request("GET", "ftp://app.test/file".to_owned())).await;
    assert_eq!(response.error.as_deref(), Some(BAD_SCHEME_ERROR), "ftp");
    let response = send(&request("GET", "file:///etc/hosts".to_owned())).await;
    assert_eq!(response.error.as_deref(), Some(BAD_SCHEME_ERROR), "file");
    let response = send(&request("G T", "https://app.test/".to_owned())).await;
    assert!(response.error.is_some(), "bad method rejected");
}

#[tokio::test]
async fn reports_connection_failures() {
    // Bind and drop a listener so the port is closed.
    let address = {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("binds");
        listener.local_addr().expect("address")
    };
    let client = ApiClient::new().expect("client");
    let response = client
        .send(&request("GET", format!("http://{address}/")))
        .await;
    assert_eq!(hits(&client.attempts), 1, "no retry on connection refusal");
    let error = response.error.expect("connection refused");
    assert!(
        !error.is_empty() && error != TIMEOUT_ERROR,
        "a connection error: {error}"
    );
    assert_eq!(response.url, format!("http://{address}/"), "URL");
}

/// A server that answers every request with `answer(path)` and counts what it received.
async fn counting_server(
    answer: impl Fn(&str) -> (String, Vec<(String, String)>) + Send + Sync + 'static,
) -> (SocketAddr, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::Arc;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("binds");
    let address = listener.local_addr().expect("address");
    let count = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&count);
    let answer = Arc::new(answer);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let seen = Arc::clone(&seen);
            let answer = Arc::clone(&answer);
            tokio::spawn(async move {
                let Some(request) = read_request(&mut stream).await else {
                    return;
                };
                seen.fetch_add(1, Ordering::SeqCst);
                let (status, headers) = answer(&request.path);
                let headers: Vec<(&str, &str)> = headers
                    .iter()
                    .map(|(name, value)| (name.as_str(), value.as_str()))
                    .collect();
                respond(&mut stream, &status, &headers, b"moved").await;
            });
        }
    });
    (address, count)
}

fn hits(count: &std::sync::atomic::AtomicUsize) -> usize {
    count.load(std::sync::atomic::Ordering::SeqCst)
}

/// Every redirect status, to the same host, another host, another port and another scheme, and
/// through several hops: the answer is the first 3xx, and the target is never asked.
#[tokio::test]
async fn the_guarded_client_returns_every_redirect_without_following_it() {
    let allow_all: AddressGuard = std::sync::Arc::new(|_: &str, _: &[IpAddr]| Ok(()));
    let guarded = ApiClient::without_redirects_guarded(allow_all).expect("client");
    let (target, target_hits) = counting_server(|_| ("200 OK".to_owned(), Vec::new())).await;
    let target_port = target.port();
    let locations = [
        ("same host", "/elsewhere".to_owned()),
        (
            "other host",
            format!("http://localhost:{target_port}/landing"),
        ),
        (
            "other port",
            format!("http://127.0.0.1:{target_port}/landing"),
        ),
        (
            "other scheme",
            format!("https://127.0.0.1:{target_port}/landing"),
        ),
    ];
    for code in [301_u16, 302, 303, 307, 308] {
        for (case, location) in &locations {
            let location = location.clone();
            let (start, start_hits) = counting_server(move |path| {
                let reason = match code {
                    301 => "Moved Permanently",
                    302 => "Found",
                    303 => "See Other",
                    307 => "Temporary Redirect",
                    _ => "Permanent Redirect",
                };
                // `/hop` sends one more hop before the real location.
                let next = if path == "/hop" {
                    "/start".to_owned()
                } else {
                    location.clone()
                };
                (
                    format!("{code} {reason}"),
                    vec![("location".to_owned(), next)],
                )
            })
            .await;
            for path in ["/start", "/hop"] {
                let url = format!("http://{start}{path}");
                for (client, response) in [
                    ("guarded", guarded.send(&request("POST", url.clone())).await),
                    (
                        "shared",
                        send_without_redirects(&request("POST", url.clone())).await,
                    ),
                ] {
                    assert_eq!(response.error, None, "{client} {code} {case} {path}");
                    assert_eq!(response.status, code, "{client} {code} {case} {path}");
                    assert_eq!(response.url, url, "{client} {code} {case}: URL unchanged");
                    assert!(
                        response.header("location").is_some(),
                        "{client} {code} {case}: location kept"
                    );
                }
            }
            assert_eq!(
                hits(&start_hits),
                4,
                "{code} {case}: one request per send, no hop"
            );
        }
    }
    assert_eq!(hits(&target_hits), 0, "no redirect target was ever asked");
}

/// The guard sees the resolved addresses before any connection: a refused name reaches nothing.
#[tokio::test]
async fn the_guard_refuses_a_name_before_it_connects() {
    let (address, server_hits) = counting_server(|_| ("200 OK".to_owned(), Vec::new())).await;
    let guard_calls = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&guard_calls);
    let refuse_loopback: AddressGuard = Arc::new(move |name: &str, ips: &[IpAddr]| {
        calls.fetch_add(1, Ordering::SeqCst);
        if ips.iter().any(IpAddr::is_loopback) {
            Err(format!("{name} is not allowed here"))
        } else {
            Ok(())
        }
    });
    let client = ApiClient::without_redirects_guarded(refuse_loopback).expect("client");
    let url = format!("http://localhost:{}/echo", address.port());
    let response = client.send(&request("GET", url.clone())).await;
    assert_eq!(hits(&client.attempts), 1, "no retry on guard refusal");
    assert_eq!(hits(&guard_calls), 1, "guard ran once");
    let error = response.error.expect("refused");
    assert!(error.contains("localhost is not allowed here"), "{error}");
    assert_eq!((response.status, response.url.as_str()), (0, url.as_str()));
    assert_eq!(hits(&server_hits), 0, "nothing was sent");

    let allow: AddressGuard = std::sync::Arc::new(|_: &str, _: &[IpAddr]| Ok(()));
    let client = ApiClient::without_redirects_guarded(allow).expect("client");
    let response = client.send(&request("GET", url)).await;
    assert_eq!((response.error, response.status), (None, 200));
    assert_eq!(hits(&server_hits), 1, "an allowed name is reached");
}

enum Reply {
    KeepAlive,
    DropAfter(Duration),
    Reset,
    Raw(&'static [u8]),
}

/// Record each complete request with its connection number before replying or dropping the socket.
async fn scripted_server<const N: usize>(
    replies: [Reply; N],
) -> (
    SocketAddr,
    tokio::sync::mpsc::UnboundedReceiver<(usize, Received)>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("binds");
    let address = listener.local_addr().expect("address");
    let (sent, received) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut replies = replies.into_iter();
        for connection in 1.. {
            let (mut stream, _) = listener.accept().await.expect("accept");
            while let Some(request) = read_request(&mut stream).await {
                if sent.send((connection, request)).is_err() {
                    return;
                }
                match replies.next() {
                    Some(Reply::KeepAlive) => {
                        stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                            .await
                            .expect("keep-alive response");
                    }
                    Some(Reply::DropAfter(delay)) => {
                        tokio::time::sleep(delay).await;
                        break;
                    }
                    Some(Reply::Reset) => {
                        stream.set_zero_linger().expect("reset on drop");
                        break;
                    }
                    Some(Reply::Raw(bytes)) => {
                        stream.write_all(bytes).await.expect("raw response");
                        break;
                    }
                    None => break,
                }
            }
        }
    });
    (address, received)
}

#[tokio::test]
async fn expires_idle_connections_after_twenty_seconds() {
    let (address, mut deliveries) =
        scripted_server([Reply::KeepAlive, Reply::KeepAlive, Reply::KeepAlive]).await;
    let client = ApiClient::new().expect("client");
    let get = request("GET", format!("http://{address}/"));
    for (idle_secs, expected_connection) in [(0, 1), (19, 1), (21, 2)] {
        // Advance only between requests so real loopback I/O cannot auto-advance the timeout.
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(idle_secs)).await;
        tokio::time::resume();
        assert_eq!(client.send(&get).await.status, 200, "after {idle_secs}s");
        let (connection, _) = deliveries.try_recv().expect("request delivered");
        assert_eq!(connection, expected_connection, "after {idle_secs}s idle");
    }
    assert_eq!(hits(&client.attempts), 3, "no retries");
}

#[tokio::test]
async fn retries_safe_methods_after_a_drop_on_a_reused_socket() {
    for method in ["GET", "HEAD", "OPTIONS"] {
        let (address, mut deliveries) = scripted_server([
            Reply::KeepAlive,
            Reply::DropAfter(Duration::ZERO),
            Reply::KeepAlive,
        ])
        .await;
        let client = ApiClient::new().expect("client");
        let warmup = request("GET", format!("http://{address}/warmup"));
        assert_eq!(client.send(&warmup).await.status, 200, "warmup");
        assert_eq!(deliveries.try_recv().expect("warmup").0, 1, "first socket");
        let before = hits(&client.attempts);
        let mut read = request(method, format!("http://{address}/read"));
        if method == "OPTIONS" {
            read.body = Some("options".to_owned());
        }
        let response = client.send(&read).await;
        assert_eq!(hits(&client.attempts) - before, 2, "{method} attempts");
        assert_eq!(response.status, 200, "{method} recovered");
        assert_eq!(deliveries.len(), 2, "{method} deliveries");
        for expected in [1, 2] {
            let (connection, received) = deliveries.try_recv().expect("read delivered");
            assert_eq!(connection, expected, "{method} socket");
            assert_eq!(received.method, method, "method preserved");
            assert_eq!(received.path, "/read", "second request");
            assert_eq!(
                received.body,
                read.body.as_deref().unwrap_or_default().as_bytes(),
                "{method} body preserved"
            );
        }
    }
}

#[tokio::test]
async fn retries_a_reset_after_the_request_was_delivered() {
    let (address, deliveries) = scripted_server([Reply::Reset, Reply::KeepAlive]).await;
    let client = ApiClient::new().expect("client");
    let response = client
        .send(&request("GET", format!("http://{address}/")))
        .await;
    assert_eq!(response.status, 200, "recovered from reset");
    assert_eq!(hits(&client.attempts), 2, "one retry");
    assert_eq!(deliveries.len(), 2, "both requests delivered");
}

#[tokio::test]
async fn never_retries_a_reset_during_the_tls_handshake() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("binds");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        assert_eq!(stream.read_u8().await.expect("TLS record"), 22, "handshake");
        stream.set_zero_linger().expect("reset on drop");
    });
    let client = ApiClient::new().expect("client");
    let response = client
        .send(&request("GET", format!("https://{address}/")))
        .await;
    server.await.expect("handshake interrupted");
    assert!(response.error.is_some(), "TLS failed");
    assert_eq!(hits(&client.attempts), 1, "no retry while connecting");
}

#[tokio::test]
async fn stops_after_two_drops_and_keeps_credentials_out_of_errors() {
    let (address, deliveries) = scripted_server([
        Reply::DropAfter(Duration::ZERO),
        Reply::DropAfter(Duration::ZERO),
    ])
    .await;
    let client = ApiClient::new().expect("client");
    let mut get = request(
        "GET",
        format!("http://{address}/?key=synthetic-query-value"),
    );
    get.headers
        .push(ApiHeader::new("Authorization", "Bearer secret-test-token"));
    let response = client.send(&get).await;
    assert_eq!(hits(&client.attempts), 2, "one retry only");
    assert_eq!(deliveries.len(), 2, "both attempts reached the server");
    let message = response.error.expect("second drop fails the request");
    assert!(message != TIMEOUT_ERROR, "connection failure");
    for sensitive in ["secret-test-token", "Bearer", "synthetic-query-value"] {
        assert!(!message.contains(sensitive), "credential leaked");
    }
}

#[tokio::test]
async fn stalled_retry_uses_only_the_remaining_time() {
    let (address, deliveries) = scripted_server([
        Reply::DropAfter(Duration::from_millis(150)),
        Reply::DropAfter(Duration::from_secs(1)),
    ])
    .await;
    let client = ApiClient::new().expect("client");
    let mut get = request("GET", format!("http://{address}/"));
    get.timeout_ms = Some(300);
    let started = Instant::now();
    let response = client.send(&get).await;
    let elapsed = started.elapsed();
    assert_eq!(hits(&client.attempts), 2, "retry started");
    assert_eq!(deliveries.len(), 2, "both requests delivered");
    assert_eq!(
        response.error.as_deref(),
        Some(TIMEOUT_ERROR),
        "retry timed out"
    );
    assert!(
        (300..400).contains(&elapsed.as_millis()),
        "shared deadline: {elapsed:?}"
    );
}

#[tokio::test]
async fn never_replays_other_methods_after_a_drop() {
    for method in ["POST", "PUT", "PATCH", "DELETE", "TRACE"] {
        let (address, deliveries) = scripted_server([Reply::DropAfter(Duration::ZERO)]).await;
        let client = ApiClient::new().expect("client");
        let response = client
            .send(&request(method, format!("http://{address}/")))
            .await;
        assert!(response.error.is_some(), "{method} failed");
        assert_eq!(hits(&client.attempts), 1, "{method} attempts");
        assert_eq!(deliveries.len(), 1, "{method} deliveries");
    }
}

#[tokio::test]
async fn never_retries_a_truncated_body_or_malformed_response() {
    for (case, bytes) in [
        (
            "truncated",
            b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nsynthetic-partial-body".as_slice(),
        ),
        ("malformed", b"not an HTTP response\r\n\r\n"),
    ] {
        let (address, deliveries) = scripted_server([Reply::Raw(bytes)]).await;
        let client = ApiClient::new().expect("client");
        let response = client
            .send(&request("GET", format!("http://{address}/")))
            .await;
        let error = response.error.expect("response failed");
        assert!(
            !error.contains("synthetic-partial-body"),
            "response body leaked"
        );
        assert_eq!(hits(&client.attempts), 1, "{case} attempts");
        assert_eq!(deliveries.len(), 1, "{case} deliveries");
    }
}

#[tokio::test]
async fn returns_http_statuses_without_retrying() {
    for status in [200, 302, 401, 404, 500, 502, 503] {
        let (address, deliveries) =
            counting_server(move |_| (format!("{status} Test"), Vec::new())).await;
        let client = ApiClient::without_redirects().expect("client");
        let response = client
            .send(&request("GET", format!("http://{address}/")))
            .await;
        assert_eq!(response.status, status, "status preserved");
        assert!(response.error.is_none(), "HTTP response");
        assert_eq!(hits(&client.attempts), 1, "{status} attempts");
        assert_eq!(hits(&deliveries), 1, "{status} deliveries");
    }
}

#[tokio::test]
async fn panel_receives_decoded_json_without_compressed_headers() {
    let address = server().await;
    let response = send(&request("GET", format!("http://{address}/gzip"))).await;
    assert_eq!(response.body, r#"{"data":[]}"#);
    assert_eq!(response.size, response.body.len() as u64);
    assert_eq!(response.header("content-encoding"), None);
    assert_eq!(response.header("content-length"), None);
    assert_eq!(response.header("content-type"), Some("application/json"));
}
