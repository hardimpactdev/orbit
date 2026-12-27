use std::{
    convert::Infallible,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use futures::stream;
use serde::Deserialize;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
    time::timeout,
};

use super::{
    BodyError, HardenedClient, hardened_client, read_bounded_bytes, read_bounded_json,
    read_bounded_stream,
};

const LIMIT: usize = 1024;
/// Long enough for a loopback answer, short enough to show that a read did not wait for a body that never ends.
const PROMPT: Duration = Duration::from_secs(5);

/// What one connection of the test server does after it reads the request head.
#[derive(Clone)]
enum Reply {
    /// Writes these bytes and closes the connection.
    Close(Vec<u8>),
    /// Writes these bytes and keeps the connection open without sending more.
    Hold(Vec<u8>),
}

/// A loopback HTTP/1.1 server that gives every connection the same reply and counts the requests it reads.
async fn serve(reply: Reply) -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let address = listener.local_addr().expect("local address");
    let requests = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&requests);
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let reply = reply.clone();
            let counted = Arc::clone(&counted);
            tokio::spawn(async move { answer(socket, reply, &counted).await });
        }
    });
    (address, requests)
}

async fn answer(mut socket: TcpStream, reply: Reply, requests: &AtomicUsize) {
    let mut head = Vec::new();
    let mut byte = [0; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if socket.read(&mut byte).await.unwrap_or(0) == 0 {
            return;
        }
        head.push(byte[0]);
    }
    requests.fetch_add(1, Ordering::SeqCst);
    match reply {
        Reply::Close(bytes) => {
            let _ = socket.write_all(&bytes).await;
            let _ = socket.shutdown().await;
        }
        Reply::Hold(bytes) => {
            let _ = socket.write_all(&bytes).await;
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
    }
}

fn client() -> reqwest::Client {
    hardened_client(Duration::from_secs(2), Duration::from_secs(30))
        .build()
        .expect("hardened client builds")
}

async fn get(address: SocketAddr) -> reqwest::Response {
    client()
        .get(format!("http://{address}/"))
        .send()
        .await
        .expect("loopback answers")
}

fn chunk(data: &[u8]) -> Vec<u8> {
    let mut encoded = format!("{:x}\r\n", data.len()).into_bytes();
    encoded.extend_from_slice(data);
    encoded.extend_from_slice(b"\r\n");
    encoded
}

#[tokio::test]
async fn a_body_within_the_limit_is_read_and_decoded() {
    #[derive(Deserialize)]
    struct Health {
        status: String,
    }
    let body = br#"{"status":"ok"}"#;
    let mut reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    reply.extend_from_slice(body);
    let (address, _) = serve(Reply::Close(reply)).await;

    let health: Health = read_bounded_json(get(address).await, LIMIT)
        .await
        .expect("small JSON body");
    assert_eq!(health.status, "ok");
    let bytes = read_bounded_bytes(get(address).await, body.len())
        .await
        .expect("a body exactly at the limit");
    assert_eq!(bytes, body);
}

#[tokio::test]
async fn an_oversized_content_length_fails_before_the_body_arrives() {
    // The server declares a large body and never sends it, so only the header check can end the read.
    let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 1073741824\r\n\r\n".to_vec();
    let (address, _) = serve(Reply::Hold(reply)).await;

    let response = get(address).await;
    let read = timeout(PROMPT, read_bounded_bytes(response, LIMIT))
        .await
        .expect("the read ends without waiting for the body");
    assert!(
        matches!(read, Err(BodyError::TooLarge { limit: LIMIT })),
        "{read:?}"
    );
}

#[tokio::test]
async fn an_oversized_chunked_body_fails_as_soon_as_it_passes_the_limit() {
    // No Content-Length: the server streams just over the limit, then holds the body open forever.
    let mut reply = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
    reply.extend(chunk(&[b'a'; LIMIT / 2]));
    reply.extend(chunk(&[b'b'; LIMIT / 2]));
    reply.extend(chunk(b"c"));
    let (address, _) = serve(Reply::Hold(reply)).await;

    let response = get(address).await;
    assert_eq!(
        response.content_length(),
        None,
        "the reply declares no length"
    );
    let read = timeout(
        PROMPT,
        read_bounded_json::<serde_json::Value>(response, LIMIT),
    )
    .await
    .expect("the read stops at the chunk that passes the limit");
    assert!(
        matches!(read, Err(BodyError::TooLarge { limit: LIMIT })),
        "{read:?}"
    );
}

#[tokio::test]
async fn invalid_json_within_the_limit_is_a_decode_error() {
    let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nnot".to_vec();
    let (address, _) = serve(Reply::Close(reply)).await;

    let read = read_bounded_json::<serde_json::Value>(get(address).await, LIMIT).await;
    assert!(matches!(read, Err(BodyError::Decode(_))), "{read:?}");
}

#[tokio::test]
async fn a_hardened_client_refuses_redirects() {
    let (target, target_requests) = serve(Reply::Close(
        b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".to_vec(),
    ))
    .await;
    let redirect =
        format!("HTTP/1.1 302 Found\r\nLocation: http://{target}/\r\nContent-Length: 0\r\n\r\n");
    let (origin, _) = serve(Reply::Close(redirect.into_bytes())).await;

    let response = get(origin).await;
    assert_eq!(response.status(), reqwest::StatusCode::FOUND);
    assert_eq!(
        target_requests.load(Ordering::SeqCst),
        0,
        "the redirect target was never contacted"
    );
}

#[tokio::test]
async fn an_opted_in_client_follows_only_https_redirects() {
    let (target, target_requests) = serve(Reply::Close(
        b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".to_vec(),
    ))
    .await;
    let redirect =
        format!("HTTP/1.1 302 Found\r\nLocation: http://{target}/\r\nContent-Length: 0\r\n\r\n");
    let (origin, _) = serve(Reply::Close(redirect.into_bytes())).await;

    let client = HardenedClient::new(Duration::from_secs(2), Duration::from_secs(30))
        .follow_https_redirects(3)
        .builder()
        .build()
        .expect("client builds");
    let response = client
        .get(format!("http://{origin}/"))
        .send()
        .await
        .expect("loopback answers");
    assert_eq!(
        response.status(),
        reqwest::StatusCode::FOUND,
        "a plain-HTTP redirect is not followed"
    );
    assert_eq!(target_requests.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_chunk_stream_is_bounded_by_its_declared_length_and_its_bytes() {
    let chunks = || stream::iter([Ok::<_, Infallible>(vec![0_u8; 600]), Ok(vec![0_u8; 600])]);

    let declared = read_bounded_stream(
        Some(2000),
        stream::empty::<Result<Vec<u8>, Infallible>>(),
        LIMIT,
    )
    .await;
    assert!(matches!(
        declared,
        Err(BodyError::TooLarge { limit: LIMIT })
    ));
    let streamed = read_bounded_stream(None, chunks(), LIMIT).await;
    assert!(matches!(
        streamed,
        Err(BodyError::TooLarge { limit: LIMIT })
    ));
    let within = read_bounded_stream(Some(1200), chunks(), 1200)
        .await
        .expect("exactly at the limit");
    assert_eq!(within.len(), 1200);

    let failed = read_bounded_stream(None, stream::iter([Err::<Vec<u8>, _>("reset")]), LIMIT).await;
    assert!(matches!(failed, Err(BodyError::Transport("reset"))));
}

/// `reqwest` offers HTTP/2 over TLS once any crate in the build turns that feature on.
#[tokio::test]
async fn a_tls_handshake_offers_only_http_1_1() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let url = format!("https://{}", listener.local_addr().expect("local address"));
    let hello = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut hello = vec![0; 8192];
        let read = socket.read(&mut hello).await.expect("client hello");
        hello.truncate(read);
        hello
    });
    client()
        .get(url)
        .send()
        .await
        .expect_err("the server closes without a handshake");
    let hello = hello.await.expect("server task");
    // The whole ALPN list: its length, then one length-prefixed protocol.
    assert!(
        hello
            .windows(11)
            .any(|bytes| bytes == b"\x00\x09\x08http/1.1"),
        "only http/1.1 is offered"
    );
}
