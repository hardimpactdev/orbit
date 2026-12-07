//! `remote_head` reads the remote through the Node's egress relay, as the fetch does, and keeps the credential out of
//! what it sends before the server asks and out of its error. Its own test binary: it sets `HTTPS_PROXY` for the process.

use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::sync::mpsc;

const TOKEN: &str = "ghs_s3cretT0ken";

/// A relay that records the first request it gets and refuses it.
fn relay(listener: TcpListener) -> mpsc::Receiver<String> {
    let (sent, seen) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming().take(2) {
            let Ok(mut stream) = stream else { continue };
            let mut request = Vec::new();
            let mut buf = [0u8; 1024];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => request.extend_from_slice(&buf[..n]),
                }
            }
            let _ = stream.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n");
            let _ = sent.send(String::from_utf8_lossy(&request).into_owned());
        }
    });
    seen
}

#[test]
fn remote_head_goes_through_the_relay_without_the_credential() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let seen = relay(listener);
    std::env::set_var("HTTPS_PROXY", &proxy);
    let system = orbit_git::NodeSystem::new();
    let line = format!("https://x-access-token:{TOKEN}@github.test\n");
    let failure = orbit_git::remote_head(
        &system,
        "https://github.test/nckrtl/website.git",
        Some(line.as_bytes()),
    )
    .unwrap_err();
    assert_eq!(failure.code, "git.fetch_failed");
    assert!(!failure.detail.contains(TOKEN), "{}", failure.detail);
    let request = seen
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("git asked the relay");
    assert!(request.starts_with("CONNECT github.test:443 "), "{request}");
    assert!(!request.contains(TOKEN) && !request.contains("x-access-token"));
    // A credential for another host is refused before anything runs.
    let other = format!("https://x-access-token:{TOKEN}@evil.test\n");
    let failure = orbit_git::remote_head(
        &system,
        "https://github.test/nckrtl/website.git",
        Some(other.as_bytes()),
    )
    .unwrap_err();
    assert_eq!(failure.code, "git.input_invalid");
    assert!(!failure.detail.contains(TOKEN));
}
