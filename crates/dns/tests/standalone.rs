//! The `orbit-dns` executable on loopback: a temporary zone file, ports the kernel picks (`127.0.0.2` and `127.0.0.3`
//! stand in for a LAN address), and upstreams the test
//! owns (a fake resolver on loopback, a closed port, or an injected `resolv.conf`). Nothing here reads the host's
//! `/run/systemd/resolve/resolv.conf` or reaches a public resolver.
//!
//! Every wait is on a line the server logs (`zone loaded`, `zone refused`, ...), bounded by [`WAIT`] only so a broken
//! server fails instead of hanging.
#![expect(clippy::unwrap_used, reason = "test helpers: a panic is the assertion")]

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::{Receiver, channel},
    time::{Duration, Instant},
};

use hickory_server::proto::{
    op::{Message, MessageType, OpCode, Query, ResponseCode},
    rr::{Name, RData, Record, RecordType, rdata::A},
};

const BIN: &str = env!("CARGO_BIN_EXE_orbit-dns");
const WAIT: Duration = Duration::from_secs(20);
/// What the fake upstream answers for every name.
const UPSTREAM_ANSWER: &str = "203.0.113.7";

const ZONE: &str = r#"{"listen":"10.6.0.1","zone":{"records":{"gateway.orbit":"10.6.0.2"},"suffixes":{"test":"10.6.0.7"},"requesters":{"127.0.0.1":"beast"},"overrides":{"beast":{"test":"192.168.6.20"}}}}"#;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "orbit-dns-standalone-{name}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Publishes `contents` as the agent does: written beside the file, then renamed over it.
fn publish(file: &Path, contents: &str) {
    let next = file.with_extension("next");
    fs::write(&next, contents).unwrap();
    fs::rename(&next, file).unwrap();
}

/// A running `orbit-dns` and the lines it logs.
struct Server {
    child: Child,
    lines: Receiver<String>,
    port: u16,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    /// The server on `127.0.0.1` and ports the kernel picks, once it serves its first address.
    fn start(zone: &Path, extra: &[&str]) -> Self {
        let mut server = Self::spawn(zone, 0, extra);
        server.port = server.serving().port();
        server
    }

    /// The server on `127.0.0.1` and `port` (0: the kernel picks one per address), before it serves.
    fn spawn(zone: &Path, port: u16, extra: &[&str]) -> Self {
        let mut child = Command::new(BIN)
            .args(["--zone", zone.to_str().unwrap(), "--listen", "127.0.0.1"])
            .args(["--port", &port.to_string(), "--poll-interval-ms", "20"])
            .args(extra)
            .env("RUST_LOG", "info")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = child.stderr.take().unwrap();
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self { child, lines, port }
    }

    /// The address of the next listener the server logs as serving.
    fn serving(&self) -> SocketAddr {
        self.wait_for("private DNS serving")
            .split("address=")
            .nth(1)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap()
    }

    /// The next logged line containing `needle`.
    fn wait_for(&self, needle: &str) -> String {
        let deadline = Instant::now() + WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) if line.contains(needle) => return line,
                Ok(_) => {}
                Err(err) => panic!("orbit-dns never logged {needle:?}: {err}"),
            }
        }
    }
}

fn question(name: &str, kind: RecordType) -> Vec<u8> {
    let mut query = Message::new(4242, MessageType::Query, OpCode::Query);
    query.metadata.recursion_desired = true;
    query.add_query(Query::query(Name::from_ascii(name).unwrap(), kind));
    query.to_vec().unwrap()
}

fn ask_udp_from(from: &str, port: u16, name: &str, kind: RecordType) -> Message {
    ask_udp_at(from, SocketAddr::from(([127, 0, 0, 1], port)), name, kind)
}

fn ask_udp_at(from: &str, to: SocketAddr, name: &str, kind: RecordType) -> Message {
    let socket = UdpSocket::bind((from, 0)).unwrap();
    socket.set_read_timeout(Some(WAIT)).unwrap();
    socket.send_to(&question(name, kind), to).unwrap();
    let mut buffer = [0u8; 4096];
    let read = socket.recv(&mut buffer).unwrap();
    Message::from_vec(&buffer[..read]).unwrap()
}

fn ask(port: u16, name: &str, kind: RecordType) -> Message {
    ask_udp_from("127.0.0.1", port, name, kind)
}

fn ask_tcp(port: u16, name: &str, kind: RecordType) -> Message {
    ask_tcp_at(SocketAddr::from(([127, 0, 0, 1], port)), name, kind)
}

fn ask_tcp_at(to: SocketAddr, name: &str, kind: RecordType) -> Message {
    let mut stream = TcpStream::connect(to).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let query = question(name, kind);
    stream
        .write_all(&u16::try_from(query.len()).unwrap().to_be_bytes())
        .unwrap();
    stream.write_all(&query).unwrap();
    let mut length = [0u8; 2];
    stream.read_exact(&mut length).unwrap();
    let mut buffer = vec![0u8; usize::from(u16::from_be_bytes(length))];
    stream.read_exact(&mut buffer).unwrap();
    Message::from_vec(&buffer).unwrap()
}

fn addresses(reply: &Message) -> Vec<(String, u32)> {
    reply
        .answers
        .iter()
        .map(|r| (r.data.to_string(), r.ttl))
        .collect()
}

/// A resolver on loopback that answers every question with [`UPSTREAM_ANSWER`], over UDP.
fn fake_upstream() -> SocketAddr {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut buffer = [0u8; 4096];
        while let Ok((read, from)) = socket.recv_from(&mut buffer) {
            let Ok(query) = Message::from_vec(&buffer[..read]) else {
                continue;
            };
            let mut reply = Message::new(query.metadata.id, MessageType::Response, OpCode::Query);
            reply.metadata.recursion_available = true;
            for q in &query.queries {
                reply.add_query(q.clone());
                let ip: Ipv4Addr = UPSTREAM_ANSWER.parse().unwrap();
                reply.add_answer(Record::from_rdata(q.name().clone(), 60, RData::A(A(ip))));
            }
            let _ = socket.send_to(&reply.to_vec().unwrap(), from);
        }
    });
    address
}

#[test]
fn version_prints_the_build_commit() {
    let out = Command::new(BIN).arg("--version").output().unwrap();
    assert!(out.status.success());
    let expected = option_env!("ORBIT_DNS_BUILD_COMMIT").unwrap_or(env!("CARGO_PKG_VERSION"));
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        format!("orbit-dns {expected}\n")
    );
}

#[test]
fn a_missing_zone_flag_is_a_usage_error() {
    let out = Command::new(BIN).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn serves_the_zone_and_reloads_the_file_atomically() {
    let dir = temp_dir("serve");
    let zone = dir.join("dns.json");
    publish(&zone, ZONE);
    let upstream = fake_upstream().to_string();
    let server = Server::start(&zone, &["--upstream", &upstream]);
    let port = server.port;

    // An A record, authoritative, TTL 30, on UDP and TCP.
    for reply in [
        ask(port, "Gateway.Orbit.", RecordType::A),
        ask_tcp(port, "gateway.orbit.", RecordType::A),
    ] {
        assert_eq!(reply.metadata.id, 4242);
        assert!(reply.metadata.authoritative);
        assert_eq!(reply.metadata.response_code, ResponseCode::NoError);
        assert_eq!(addresses(&reply), vec![("10.6.0.2".to_string(), 30)]);
    }

    // Split horizon: 127.0.0.1 is node beast, which gets its Router's LAN address; 127.0.0.2 is no requester.
    assert_eq!(
        addresses(&ask(port, "shop.test.", RecordType::A)),
        vec![("192.168.6.20".to_string(), 30)]
    );
    assert_eq!(
        addresses(&ask_udp_from(
            "127.0.0.2",
            port,
            "shop.test.",
            RecordType::A
        )),
        vec![("10.6.0.7".to_string(), 30)]
    );

    // NODATA: a zone name, another type.
    let reply = ask_tcp(port, "shop.test.", RecordType::AAAA);
    assert!(reply.metadata.authoritative);
    assert_eq!(reply.metadata.response_code, ResponseCode::NoError);
    assert!(reply.answers.is_empty(), "NODATA");

    // Not a zone name: the upstream's answer, not authoritative.
    let reply = ask(port, "example.com.", RecordType::A);
    assert!(!reply.metadata.authoritative);
    assert_eq!(reply.metadata.id, 4242);
    assert_eq!(addresses(&reply), vec![(UPSTREAM_ANSWER.to_string(), 60)]);

    // valid -> valid: a new zone, swapped in by rename, on the same socket.
    let with_metrics = ZONE.replace(
        r#""gateway.orbit""#,
        r#""metrics.orbit":"10.6.0.3","gateway.orbit""#,
    );
    publish(&zone, &with_metrics);
    server.wait_for("zone loaded");
    assert_eq!(
        addresses(&ask(port, "metrics.orbit.", RecordType::A)),
        vec![("10.6.0.3".to_string(), 30)]
    );

    // valid -> malformed, invalid, unknown field, missing: each refused, the last valid zone keeps serving.
    for (bad, logged) in [
        ("{", "zone refused"),
        (
            &*with_metrics.replace("metrics.orbit", "Not A Name"),
            "vpn.dns_zone_invalid",
        ),
        (
            &*with_metrics.replace(r#"{"listen""#, r#"{"extra":1,"listen""#),
            "zone refused",
        ),
    ] {
        publish(&zone, bad);
        server.wait_for(logged);
        assert_eq!(
            addresses(&ask(port, "metrics.orbit.", RecordType::A)),
            vec![("10.6.0.3".to_string(), 30)]
        );
    }
    fs::remove_file(&zone).unwrap();
    server.wait_for("zone file missing");
    assert_eq!(
        addresses(&ask_tcp(port, "metrics.orbit.", RecordType::A)),
        vec![("10.6.0.3".to_string(), 30)]
    );

    // -> valid again: the new zone replaces it whole (metrics.orbit goes back to the upstream).
    publish(&zone, &ZONE.replace("gateway.orbit", "docs.orbit"));
    server.wait_for("zone loaded");
    assert_eq!(
        addresses(&ask(port, "docs.orbit.", RecordType::A)),
        vec![("10.6.0.2".to_string(), 30)]
    );
    assert_eq!(
        addresses(&ask(port, "metrics.orbit.", RecordType::A)),
        vec![(UPSTREAM_ANSWER.to_string(), 60)]
    );
    assert!(
        server
            .lines
            .try_iter()
            .all(|line| !line.contains("private DNS serving")),
        "one listener throughout"
    );
    drop(server);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn no_answering_upstream_is_servfail() {
    let dir = temp_dir("servfail");
    let zone = dir.join("dns.json");
    publish(&zone, ZONE);

    // A closed loopback port: UDP and TCP are refused at once.
    let closed = UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .to_string();
    let server = Server::start(
        &zone,
        &["--upstream", &closed, "--upstream-timeout-ms", "300"],
    );
    let reply = ask(server.port, "example.com.", RecordType::A);
    assert_eq!(reply.metadata.response_code, ResponseCode::ServFail);
    // Zone names never depend on an upstream.
    assert_eq!(
        addresses(&ask(server.port, "gateway.orbit.", RecordType::A)),
        vec![("10.6.0.2".to_string(), 30)]
    );
    drop(server);

    // An injected resolv.conf: loopback servers are skipped, and the one left (TEST-NET-1, RFC 5737) never answers.
    let resolv = dir.join("resolv.conf");
    fs::write(&resolv, "nameserver 127.0.0.53\nnameserver 192.0.2.1\n").unwrap();
    let server = Server::start(
        &zone,
        &[
            "--resolv-conf",
            resolv.to_str().unwrap(),
            "--upstream-timeout-ms",
            "300",
        ],
    );
    let reply = ask_tcp(server.port, "example.com.", RecordType::A);
    assert_eq!(reply.metadata.response_code, ResponseCode::ServFail);
    drop(server);
    let _ = fs::remove_dir_all(&dir);
}

/// Reserve the conflicting LAN listener before starting the server. A free UDP
/// port can still be in use by TCP on either loopback address.
fn busy_lan_listener() -> TcpListener {
    for _ in 0..64 {
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = udp.local_addr().unwrap().port();
        match TcpListener::bind(("127.0.0.1", port))
            .and_then(|_probe| TcpListener::bind(("127.0.0.3", port)))
        {
            Ok(busy) => return busy,
            Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {}
            Err(err) => panic!("cannot bind loopback listener: {err}"),
        }
    }
    panic!("no port available for the DNS server and LAN listener")
}

#[test]
fn serves_the_wireguard_and_lan_addresses_over_udp_and_tcp() {
    let dir = temp_dir("lan");
    let zone = dir.join("dns.json");
    publish(
        &zone,
        &ZONE.replace(
            r#""listen":"10.6.0.1""#,
            r#""listen":"10.6.0.1","lan":"127.0.0.2""#,
        ),
    );
    let server = Server::spawn(&zone, 0, &[]);
    let (mut wireguard, mut lan) = (None, None);
    for _ in 0..2 {
        let address = server.serving();
        match address.ip().to_string().as_str() {
            "127.0.0.1" => wireguard = Some(address),
            "127.0.0.2" => lan = Some(address),
            other => panic!("serving an unexpected address {other}"),
        }
    }
    let (wireguard, lan) = (wireguard.unwrap(), lan.unwrap());
    for at in [wireguard, lan] {
        for reply in [
            ask_udp_at("127.0.0.1", at, "gateway.orbit.", RecordType::A),
            ask_tcp_at(at, "gateway.orbit.", RecordType::A),
        ] {
            assert!(reply.metadata.authoritative);
            assert_eq!(addresses(&reply), vec![("10.6.0.2".to_string(), 30)]);
        }
    }

    // Without `lan` the LAN listener is retired; the WireGuard one serves the new zone.
    publish(&zone, &ZONE.replace("gateway.orbit", "docs.orbit"));
    server.wait_for("zone loaded");
    let retired = server.wait_for("private DNS retired");
    assert!(retired.contains(&format!("address={lan}")), "{retired}");
    let refused = TcpStream::connect(lan).unwrap_err();
    assert_eq!(refused.kind(), std::io::ErrorKind::ConnectionRefused);
    assert_eq!(
        addresses(&ask_tcp_at(wireguard, "docs.orbit.", RecordType::A)),
        vec![("10.6.0.2".to_string(), 30)]
    );
    drop(server);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_lan_bind_failure_keeps_the_last_valid_config() {
    let dir = temp_dir("lan-busy");
    let zone = dir.join("dns.json");
    publish(&zone, ZONE);
    let busy = busy_lan_listener();
    let port = busy.local_addr().unwrap().port();
    let server = Server::spawn(&zone, port, &[]);
    assert_eq!(server.serving().port(), port);

    let docs = ZONE.replace("gateway.orbit", "docs.orbit");
    publish(
        &zone,
        &docs.replace(
            r#""listen":"10.6.0.1""#,
            r#""listen":"10.6.0.1","lan":"127.0.0.3""#,
        ),
    );
    let failed = server.wait_for("private DNS listen failed");
    assert!(failed.contains("keeping the last valid config"), "{failed}");
    for reply in [
        ask(port, "gateway.orbit.", RecordType::A),
        ask_tcp(port, "gateway.orbit.", RecordType::A),
    ] {
        assert_eq!(addresses(&reply), vec![("10.6.0.2".to_string(), 30)]);
    }

    // The next change of the file, without `lan`, loads.
    publish(&zone, &docs);
    server.wait_for("zone loaded");
    assert_eq!(
        addresses(&ask(port, "docs.orbit.", RecordType::A)),
        vec![("10.6.0.2".to_string(), 30)]
    );
    assert!(
        server
            .lines
            .try_iter()
            .all(|line| !line.contains("private DNS serving")),
        "the first listener throughout"
    );
    drop(server);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn reloads_offline_with_no_upstream_reachable() {
    let dir = temp_dir("offline");
    let zone = dir.join("dns.json");
    publish(&zone, ZONE);
    let closed = UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .to_string();
    let server = Server::start(
        &zone,
        &["--upstream", &closed, "--upstream-timeout-ms", "300"],
    );
    publish(&zone, &ZONE.replace("gateway.orbit", "docs.orbit"));
    server.wait_for("zone loaded");
    assert_eq!(
        addresses(&ask(server.port, "docs.orbit.", RecordType::A)),
        vec![("10.6.0.2".to_string(), 30)]
    );
    assert_eq!(
        ask_tcp(server.port, "gateway.orbit.", RecordType::A)
            .metadata
            .response_code,
        ResponseCode::ServFail
    );
    drop(server);
    let _ = fs::remove_dir_all(&dir);
}
