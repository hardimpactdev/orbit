//! Read a single HTTP status from an on-Node endpoint with a protected bearer credential.

use std::{
    net::{Ipv4Addr, SocketAddrV4},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpSocket,
};
use zeroize::Zeroizing;

use crate::{bounded, invalid, parse, private_file::private_contents, Failure, System};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    destination: SocketAddrV4,
    path: String,
    credential_path: String,
    budget_ms: u64,
}

/// The status of the local HTTP response. No headers or body leave the Node.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct LocalBearerStatus {
    /// Final HTTP status.
    pub status: u16,
}

/// Send one empty POST to an on-Node IPv4 address with a root-owned credential.
///
/// # Errors
///
/// Refuses invalid input, an unreadable or unsafe credential, or a request without a bounded, valid HTTP status.
pub fn local_bearer_read(
    system: &impl System,
    input: &serde_json::Value,
) -> Result<LocalBearerStatus, Failure> {
    let input: Input = parse(input)?;
    if input.destination.port() == 0
        || input.destination.ip().is_unspecified()
        || input.destination.ip().is_multicast()
        || *input.destination.ip() == Ipv4Addr::BROADCAST
        || !valid_path(&input.path)
        || !bounded(&input.credential_path)
        || !(1..=15_000).contains(&input.budget_ms)
    {
        return Err(invalid(
            "local HTTP destination, path, credential path or budget",
        ));
    }

    let credential = private_contents(system, &input.credential_path, 64)
        .ok()
        .flatten()
        .filter(|value| valid_credential(value))
        .ok_or_else(|| {
            Failure::new(
                "http.local_bearer.credential_unavailable",
                "local private bearer credential unavailable",
            )
        })?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .map_err(|_| failed())?;
    runtime.block_on(async {
        tokio::time::timeout(
            Duration::from_millis(input.budget_ms),
            exchange(input.destination, &input.path, &credential),
        )
        .await
        .ok()
        .flatten()
        .map(|status| LocalBearerStatus { status })
        .ok_or_else(failed)
    })
}

fn valid_path(path: &str) -> bool {
    path.starts_with('/')
        && !path.starts_with("//")
        && path.len() <= 256
        && path
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte))
}

fn valid_credential(credential: &[u8]) -> bool {
    credential.len() == 64
        && credential
            .iter()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
}

async fn exchange(destination: SocketAddrV4, path: &str, credential: &[u8]) -> Option<u16> {
    let socket = TcpSocket::new_v4().ok()?;
    // A literal local address alone could route externally if the address is removed between
    // bind and connect. Keep the entire request on the loopback interface.
    socket.bind_device(Some(b"lo")).ok()?;
    socket
        .bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0).into())
        .ok()?;
    let mut stream = socket.connect(destination.into()).await.ok()?;
    let mut request = Zeroizing::new(Vec::with_capacity(path.len() + 256));
    request.extend_from_slice(format!("POST {path} HTTP/1.1\r\nHost: {destination}\r\nContent-Length: 0\r\nConnection: close\r\nAuthorization: Bearer ").as_bytes());
    request.extend_from_slice(credential);
    request.extend_from_slice(b"\r\n\r\n");
    stream.write_all(&request).await.ok()?;
    drop(request);

    let mut status = [0; 13];
    stream.read_exact(&mut status).await.ok()?;
    if !matches!(&status[..9], b"HTTP/1.0 " | b"HTTP/1.1 ")
        || !status[9..12].iter().all(u8::is_ascii_digit)
        || status[12] != b' '
    {
        return None;
    }
    let code = u16::from(status[9] - b'0') * 100
        + u16::from(status[10] - b'0') * 10
        + u16::from(status[11] - b'0');
    (200..=599).contains(&code).then_some(code)
}

fn failed() -> Failure {
    Failure::new(
        "http.local_bearer.read_failed",
        "could not read local HTTP status",
    )
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::TcpListener,
    };

    use super::*;

    #[test]
    fn exact_path_and_credential_shapes_prevent_http_injection() {
        assert!(valid_path("/v1/responses"));
        for bad in ["http://outside.test", "//outside.test", "/a?b", "/a\r\n"] {
            assert!(!valid_path(bad));
        }
        assert!(valid_credential(&[b'a'; 64]));
        assert!(!valid_credential(&[b'\n'; 64]));
    }

    #[test]
    fn uses_loopback_source_and_reports_only_response_status() {
        let listener = TcpListener::bind("127.0.0.2:0").unwrap();
        let std::net::SocketAddr::V4(destination) = listener.local_addr().unwrap() else {
            unreachable!();
        };
        let server = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            let start = std::time::Instant::now();
            let (mut stream, source) = loop {
                match listener.accept() {
                    Ok(accepted) => break accepted,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && start.elapsed() < Duration::from_secs(2) =>
                    {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("listener: {error}"),
                }
            };
            assert_eq!(source.ip(), Ipv4Addr::LOCALHOST);
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut request = Vec::new();
            for byte in std::io::BufReader::new(&mut stream).bytes().take(512) {
                request.push(byte.unwrap());
                if request.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            assert!(request.starts_with(b"POST /v1/responses HTTP/1.1\r\n"));
            let expected = ["Authorization: Bearer ", &"e".repeat(64), "\r\n"].concat();
            assert!(request
                .windows(expected.len())
                .any(|bytes| bytes == expected.as_bytes()));
            stream
                .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let status = runtime.block_on(async {
            tokio::time::timeout(
                Duration::from_secs(2),
                exchange(destination, "/v1/responses", &[b'e'; 64]),
            )
            .await
            .unwrap()
        });
        server.join().unwrap();
        assert_eq!(status, Some(403));
    }
}
