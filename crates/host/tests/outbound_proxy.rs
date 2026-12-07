//! Outbound commands (`System::exec_outbound`) pass the service environment's proxy settings (`HTTPS_PROXY`,
//! `HTTP_PROXY`, `NO_PROXY` and lower-case peers) to `/usr/bin/curl` while keeping every other variable out.
//!
//! Lives in its own integration-test binary so mutating process environment variables cannot race with other tests.

use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use orbit_host::{strings, NodeSystem, System};

/// Starts a local TCP listener that records each request's first line and writes `response`.
fn serve(response: Vec<u8>) -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind local test server");
    let port = listener.local_addr().expect("local server address").port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = Vec::new();
            let mut chunk = [0_u8; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => request.extend_from_slice(&chunk[..read]),
                }
            }
            if let Some(first_line) = String::from_utf8_lossy(&request).lines().next() {
                recorded
                    .lock()
                    .expect("record request lock")
                    .push(first_line.to_owned());
            }
            let _ = stream.write_all(&response);
        }
    });
    (port, seen)
}

fn http_ok(body: &[u8]) -> Vec<u8> {
    let mut response = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    response.extend_from_slice(body);
    response
}

#[test]
fn exec_outbound_passes_only_path_and_proxy_to_curl_and_respects_no_proxy() {
    let (plain_port, plain_seen) = serve(http_ok(b"via-proxy"));
    let (tls_port, tls_seen) = serve(
        b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
    );
    let (direct_port, direct_seen) = serve(http_ok(b"direct-server"));

    let plain_proxy = format!("http://127.0.0.1:{plain_port}");
    let tls_proxy = format!("http://127.0.0.1:{tls_port}");
    let no_proxy = "127.0.0.1,localhost";

    // Isolated binary: no other test runs in this process.
    // curl honors lower-case `http_proxy` for HTTP (ignoring upper-case `HTTP_PROXY`, CVE-2016-5385),
    // and both cases for HTTPS and NO_PROXY.
    std::env::set_var("HTTP_PROXY", &plain_proxy);
    std::env::set_var("http_proxy", &plain_proxy);
    std::env::set_var("HTTPS_PROXY", &tls_proxy);
    std::env::set_var("NO_PROXY", no_proxy);
    std::env::remove_var("https_proxy");
    std::env::remove_var("no_proxy");
    std::env::set_var("ORBIT_TOKEN", "secret-token-must-not-leak");
    std::env::set_var("ALL_PROXY", "http://127.0.0.1:9");
    std::env::set_var("HOME", "/trap-home");
    std::env::set_var("CURL_HOME", "/trap-curl-home");

    let system = NodeSystem::new();

    // Regular `exec` stays completely clean even when proxy variables and secrets exist.
    let plain = system
        .exec(5, &strings(&["/usr/bin/env"]), None)
        .expect("exec env");
    assert!(plain.success(), "env exited {:?}", plain.code);
    assert_eq!(plain.stdout(), "PATH=/usr/sbin:/usr/bin:/sbin:/bin\n");

    // `exec_outbound` keeps only PATH and the configured proxy variables, never secrets or HOME/CURL_HOME.
    let outbound = system
        .exec_outbound(5, &strings(&["/usr/bin/env"]), None)
        .expect("exec_outbound env");
    assert!(outbound.success(), "env exited {:?}", outbound.code);
    let stdout = outbound.stdout();
    let mut lines: Vec<&str> = stdout.lines().collect();
    lines.sort_unstable();
    let mut expected = vec![
        "PATH=/usr/sbin:/usr/bin:/sbin:/bin".to_owned(),
        format!("HTTPS_PROXY={tls_proxy}"),
        format!("HTTP_PROXY={plain_proxy}"),
        format!("http_proxy={plain_proxy}"),
        format!("NO_PROXY={no_proxy}"),
    ];
    expected.sort_unstable();
    assert_eq!(lines, expected);

    let dir = tempfile::tempdir().expect("scratch dir");

    // 1. HTTPS release download reaches HTTPS_PROXY (CONNECT tunnel) instead of failing DNS directly.
    let tarball = dir.path().join("release.tar.gz");
    let tls_config = format!(
        "url = \"https://release.invalid/mailpit.tar.gz\"\noutput = \"{}\"\nfail\nsilent\nshow-error\nlocation\nmax-time = 5\nproto = \"=https\"\n",
        tarball.display()
    );
    let exit = system
        .exec_outbound(
            10,
            &strings(&["/usr/bin/curl", "-q", "--config", "-"]),
            Some(tls_config.as_bytes()),
        )
        .expect("curl via HTTPS_PROXY");
    assert!(
        !exit.success(),
        "test proxy returns 502 so no TLS handshake is needed"
    );
    assert_ne!(
        exit.code,
        Some(6),
        "curl must talk to HTTPS_PROXY instead of failing DNS with exit 6"
    );
    {
        let requests = tls_seen.lock().expect("https proxy lock");
        assert!(
            requests
                .iter()
                .any(|line| line.starts_with("CONNECT release.invalid:443 ")),
            "HTTPS_PROXY did not receive CONNECT: {requests:?}"
        );
    }

    // 2. Plain HTTP download (such as an apt signing key) fetches through HTTP_PROXY.
    let key = dir.path().join("key.asc");
    let plain_config = format!(
        "url = \"http://keys.invalid/rex.asc\"\noutput = \"{}\"\nfail\nsilent\nshow-error\nlocation\nmax-time = 5\nproto = \"=https,http\"\n",
        key.display()
    );
    let exit = system
        .exec_outbound(
            10,
            &strings(&["/usr/bin/curl", "-q", "--config", "-"]),
            Some(plain_config.as_bytes()),
        )
        .expect("curl via HTTP_PROXY");
    assert!(
        exit.success(),
        "curl via HTTP_PROXY failed: {:?}",
        exit.code
    );
    assert_eq!(std::fs::read(&key).expect("read key"), b"via-proxy");
    assert!(
        plain_seen
            .lock()
            .expect("http proxy lock")
            .iter()
            .any(|line| line.starts_with("GET http://keys.invalid/rex.asc ")),
        "HTTP_PROXY did not receive the request"
    );

    // 3. Hosts listed in NO_PROXY bypass HTTP_PROXY and reach the local endpoint directly.
    let direct = dir.path().join("direct.txt");
    let direct_config = format!(
        "url = \"http://127.0.0.1:{direct_port}/direct\"\noutput = \"{}\"\nfail\nsilent\nshow-error\nlocation\nmax-time = 5\nproto = \"=https,http\"\n",
        direct.display()
    );
    let exit = system
        .exec_outbound(
            10,
            &strings(&["/usr/bin/curl", "-q", "--config", "-"]),
            Some(direct_config.as_bytes()),
        )
        .expect("curl bypassing proxy");
    assert!(exit.success(), "direct curl failed: {:?}", exit.code);
    assert_eq!(
        std::fs::read(&direct).expect("read direct"),
        b"direct-server"
    );
    assert_eq!(
        direct_seen.lock().expect("direct lock").len(),
        1,
        "direct server should have received the NO_PROXY request"
    );
    assert_eq!(
        plain_seen.lock().expect("http proxy lock").len(),
        1,
        "proxy must not receive the NO_PROXY request"
    );
}
