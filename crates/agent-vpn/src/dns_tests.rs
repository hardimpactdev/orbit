//! The DNS server over real sockets on loopback, on a port the kernel picks.

use std::{collections::BTreeMap, net::UdpSocket};

use hickory_server::proto::{
    op::{Message, MessageType, OpCode, Query},
    rr::Name,
};

use super::*;

fn state() -> String {
    std::env::temp_dir()
        .join(format!("orbit-dns-{}", uuid::Uuid::new_v4()))
        .to_string_lossy()
        .into_owned()
}

fn zone() -> Zone {
    serde_json::from_value(json!({
        "records": {"gateway.orbit": "10.6.0.2"},
        "suffixes": {"test": "10.6.0.7"},
        "requesters": {"127.0.0.1": "beast"},
        "overrides": {"beast": {"test": "192.168.6.20"}}
    }))
    .unwrap()
}

fn ask(port: u16, name: &str, kind: RecordType) -> Message {
    let mut query = Message::new(4242, MessageType::Query, OpCode::Query);
    query.metadata.recursion_desired = true;
    query.add_query(Query::query(Name::from_ascii(name).unwrap(), kind));
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    socket
        .send_to(&query.to_vec().unwrap(), ("127.0.0.1", port))
        .unwrap();
    let mut buffer = [0u8; 4096];
    let read = socket.recv(&mut buffer).unwrap();
    Message::from_vec(&buffer[..read]).unwrap()
}

fn addresses(reply: &Message) -> Vec<(String, u32)> {
    reply
        .answers
        .iter()
        .map(|r| (r.data.to_string(), r.ttl))
        .collect()
}

#[test]
fn serves_the_zone_with_orbit_ttl_and_split_horizon() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let dir = state();
    let dns = Dns::new(Some(runtime.handle().clone()), &dir, 0);
    let out = dns
        .apply(Published {
            listen: "127.0.0.1".parse().unwrap(),
            lan: None,
            zone: zone(),
        })
        .unwrap();
    assert_eq!(out["changed"], true);
    assert_eq!(out["records"], 1);
    let port = dns.port().expect("listening");

    let reply = ask(port, "Gateway.Orbit.", RecordType::A);
    assert_eq!(reply.metadata.id, 4242);
    assert!(reply.metadata.authoritative);
    assert_eq!(reply.metadata.response_code, ResponseCode::NoError);
    assert_eq!(addresses(&reply), vec![("10.6.0.2".to_string(), 30)]);

    // The requester 127.0.0.1 is node beast, whose Cluster Router answers on its LAN address.
    let reply = ask(port, "shop.test.", RecordType::A);
    assert_eq!(addresses(&reply), vec![("192.168.6.20".to_string(), 30)]);

    let reply = ask(port, "shop.test.", RecordType::AAAA);
    assert!(reply.metadata.authoritative);
    assert_eq!(reply.metadata.response_code, ResponseCode::NoError);
    assert!(reply.answers.is_empty(), "NODATA");

    // A new zone answers at once, on the same socket.
    let mut next = zone();
    next.records
        .insert("metrics.orbit".into(), "10.6.0.2".parse().unwrap());
    let out = dns
        .apply(Published {
            listen: "127.0.0.1".parse().unwrap(),
            lan: None,
            zone: next,
        })
        .unwrap();
    assert_eq!(out["changed"], true);
    assert_eq!(dns.port(), Some(port), "the same socket");
    assert_eq!(
        addresses(&ask(port, "metrics.orbit.", RecordType::A)),
        vec![("10.6.0.2".to_string(), 30)]
    );

    // A restarted agent serves the saved zone.
    drop(dns);
    let again = Dns::new(Some(runtime.handle().clone()), &dir, 0);
    let saved = again.saved().unwrap().unwrap();
    again.listen(&saved.listeners()).unwrap();
    *again.zone.write().unwrap() = Arc::new(saved.zone);
    let port2 = again.port().expect("listening");
    assert_eq!(
        addresses(&ask(port2, "metrics.orbit.", RecordType::A)),
        vec![("10.6.0.2".to_string(), 30)]
    );
    assert!(again.withdraw().unwrap());
    assert!(again.saved().unwrap().is_none());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn the_zone_ttl_is_the_cluster_ttl() {
    // orbit-vpn-zone (and orbit-dns) cannot depend on orbit-proto; this keeps the two TTLs one value.
    assert_eq!(TTL, orbit_proto::cluster::DNS_TTL);
    assert_eq!(orbit_vpn_zone::DNS_TTL, orbit_proto::cluster::DNS_TTL);
}

#[test]
fn port_0_binds_udp_and_tcp_to_one_port_the_kernel_picks() {
    for _ in 0..200 {
        let (udp, tcp) = bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = udp.local_addr().unwrap().port();
        assert_ne!(port, 0);
        assert_eq!(tcp.local_addr().unwrap().port(), port);
    }
}

#[test]
fn a_repeat_apply_reports_no_change_and_bad_zones_are_refused() {
    let dir = state();
    let dns = Dns::detached(&dir);
    let published = Published {
        listen: "10.6.0.1".parse().unwrap(),
        lan: None,
        zone: zone(),
    };
    assert_eq!(dns.apply(published.clone()).unwrap()["changed"], true);
    let again = dns.apply(published).unwrap();
    assert_eq!(again["changed"], false);
    let mut bad = zone();
    bad.suffixes
        .insert("Not A Name".into(), "10.6.0.1".parse().unwrap());
    let err = dns
        .apply(Published {
            listen: "10.6.0.1".parse().unwrap(),
            lan: None,
            zone: bad,
        })
        .unwrap_err();
    assert!(err.starts_with("vpn.dns_zone_invalid"), "{err}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn binds_before_the_address_exists() {
    // IP_FREEBIND: the hub's WireGuard address may not be up yet when the agent starts.
    let (udp, tcp) = bind("192.0.2.77:0".parse().unwrap()).unwrap();
    assert_eq!(udp.local_addr().unwrap().ip().to_string(), "192.0.2.77");
    drop((udp, tcp));
}

#[test]
fn upstreams_skip_loopback_and_the_hub_itself() {
    let listen: IpAddr = "10.6.0.1".parse().unwrap();
    let conf = "# resolv\nnameserver 127.0.0.53\nnameserver 10.6.0.1\nnameserver 192.0.2.53\nnameserver fe80::1%2\nsearch lan\n";
    assert_eq!(
        upstreams(conf, &[listen]),
        vec![
            "192.0.2.53".parse::<IpAddr>().unwrap(),
            "fe80::1".parse().unwrap()
        ]
    );
    assert_eq!(
        upstreams("nameserver 127.0.0.53\n", &[listen]),
        vec![
            "1.1.1.1".parse::<IpAddr>().unwrap(),
            "8.8.8.8".parse().unwrap()
        ]
    );
}

/// A `vpn/dns.json` and its digest as this agent wrote them before the zone moved to `orbit-vpn-zone` (91abb4f2).
const PUBLISHED: &str = r#"{"listen":"10.6.0.1","zone":{"records":{"app.test":"10.6.0.9","gateway.orbit":"10.6.0.2","shop.example.com":"10.6.0.9"},"suffixes":{"beast":"10.6.0.5","dev.test":"10.6.0.8","test":"10.6.0.7"},"requesters":{"10.6.0.5":"beast","10.6.0.6":"sabre","10.6.0.10":"laptop","fd00::7":"phone"},"overrides":{"beast":{"app.test":"192.168.6.20","test":"192.168.6.20"},"sabre":{"test":"192.168.6.20"}}}}"#;
const PUBLISHED_DIGEST: &str = "5579373d17b6491cfcedc116791458b1ffee8d3258c89c0910f672c001067b4a";

#[test]
fn the_saved_file_and_its_digest_are_unchanged_by_the_shared_zone() {
    let dir = state();
    let dns = Dns::detached(&dir);
    let published: Published = serde_json::from_str(PUBLISHED).unwrap();
    let out = dns.apply(published.clone()).unwrap();
    assert_eq!(out["digest"], PUBLISHED_DIGEST);
    assert_eq!(fs::read(&dns.file).unwrap(), PUBLISHED.as_bytes());
    assert_eq!(dns.saved().unwrap(), Some(published.clone()));
    // Writing the same bytes back is no change.
    let file: Published = serde_json::from_slice(&fs::read(&dns.file).unwrap()).unwrap();
    assert_eq!(dns.apply(file).unwrap()["changed"], false);
    assert_eq!(hex(&Sha256::digest(PUBLISHED.as_bytes())), PUBLISHED_DIGEST);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn an_invalid_saved_zone_is_refused_at_startup_and_left_on_disk() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let dir = state();
    let file = PathBuf::from(&dir).join("vpn").join("dns.json");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    // Readable JSON, but an override for a node that is no requester and a name the agent never answers.
    let invalid = br#"{"listen":"127.0.0.1","zone":{"records":{"Bad Name":"10.6.0.2"},"suffixes":{},"requesters":{},"overrides":{"ghost":{"test":"10.6.0.3"}}}}"#;
    fs::write(&file, invalid).unwrap();

    let err = Dns::new(None, &dir, 0).saved().unwrap_err();
    assert!(err.contains("vpn.dns_zone_invalid"), "{err}");
    assert!(err.contains("dns.json"), "names the file: {err}");

    let dns = Dns::start(runtime.handle().clone(), &dir, 0);
    assert_eq!(dns.port(), None, "the listener stays down");
    assert_eq!(
        **dns.zone.read().unwrap(),
        Zone::default(),
        "nothing is served"
    );
    assert_eq!(
        fs::read(&file).unwrap(),
        invalid,
        "the file is left as it was"
    );

    // A valid zone from the Gateway replaces it and serves.
    let out = dns
        .apply(Published {
            listen: "127.0.0.1".parse().unwrap(),
            lan: None,
            zone: zone(),
        })
        .unwrap();
    assert_eq!(out["changed"], true);
    let port = dns.port().expect("listening");
    assert_eq!(
        addresses(&ask(port, "gateway.orbit.", RecordType::A)),
        vec![("10.6.0.2".to_string(), 30)]
    );
    drop(dns);

    // A valid saved zone still loads and serves at startup.
    let again = Dns::start(runtime.handle().clone(), &dir, 0);
    let port = again.port().expect("listening");
    assert_eq!(
        addresses(&ask(port, "gateway.orbit.", RecordType::A)),
        vec![("10.6.0.2".to_string(), 30)]
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn an_invalid_apply_leaves_the_saved_file_and_the_served_zone_unchanged() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let dir = state();
    let dns = Dns::new(Some(runtime.handle().clone()), &dir, 0);
    let good = Published {
        listen: "127.0.0.1".parse().unwrap(),
        lan: None,
        zone: zone(),
    };
    dns.apply(good.clone()).unwrap();
    let port = dns.port().expect("listening");
    let saved = fs::read(&dns.file).unwrap();

    let mut orphan = zone();
    orphan
        .records
        .insert("gateway.orbit".into(), "10.6.0.4".parse().unwrap());
    orphan.overrides.insert("ghost".into(), BTreeMap::new());
    let mut bad_name = zone();
    bad_name
        .records
        .insert("Not A Name".into(), "10.6.0.4".parse().unwrap());
    bad_name
        .records
        .insert("gateway.orbit".into(), "10.6.0.4".parse().unwrap());
    for zone in [orphan, bad_name] {
        let err = dns
            .apply(Published {
                listen: "127.0.0.2".parse().unwrap(),
                lan: None,
                zone,
            })
            .unwrap_err();
        assert!(err.starts_with("vpn.dns_zone_invalid"), "{err}");
        assert_eq!(
            fs::read(&dns.file).unwrap(),
            saved,
            "the saved file is untouched"
        );
        assert_eq!(
            **dns.zone.read().unwrap(),
            good.zone,
            "the served zone is untouched"
        );
        assert_eq!(dns.port(), Some(port), "the listener stays where it was");
        assert_eq!(dns.saved().unwrap(), Some(good.clone()));
        assert_eq!(
            addresses(&ask(port, "gateway.orbit.", RecordType::A)),
            vec![("10.6.0.2".to_string(), 30)],
            "the previous zone still answers"
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn stop_for_handover_releases_the_port_and_keeps_the_saved_zone() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let dir = state();
    let dns = Dns::new(Some(runtime.handle().clone()), &dir, 0);
    let published = Published {
        listen: "127.0.0.1".parse().unwrap(),
        lan: None,
        zone: zone(),
    };
    dns.apply(published.clone()).unwrap();
    let port = dns.port().expect("listening");
    let address = SocketAddr::new(published.listen, port);
    probe(address, &published.zone, Duration::from_secs(5)).unwrap();
    let saved = fs::read(&dns.file).unwrap();

    dns.stop_for_handover().unwrap();
    assert!(dns.is_handed_over());
    assert!(!dns.is_listening());
    assert_eq!(
        fs::read(&dns.file).unwrap(),
        saved,
        "vpn/dns.json stays for orbit-dns"
    );
    // Both sockets are closed: another server binds UDP and TCP on the same port at once.
    released(address).unwrap();
    let (udp, tcp) = bind(address).unwrap();
    drop((udp, tcp));
    assert!(probe(address, &published.zone, Duration::from_millis(300)).is_err());

    // While handed over a new zone is saved for the service and nothing binds.
    let mut next = zone();
    next.records
        .insert("db.orbit".into(), "10.6.0.9".parse().unwrap());
    let out = dns
        .apply(Published {
            listen: published.listen,
            lan: None,
            zone: next.clone(),
        })
        .unwrap();
    assert_eq!(out["changed"], true);
    assert!(!dns.is_listening());
    assert_eq!(dns.saved_zone().unwrap().unwrap().zone, next);

    // A rollback serves the saved zone in-process again.
    dns.resume_after_handover().unwrap();
    assert!(!dns.is_handed_over());
    let port = dns.port().expect("listening again");
    assert_eq!(
        addresses(&ask(port, "db.orbit.", RecordType::A)),
        vec![("10.6.0.9".to_string(), 30)]
    );
    probe(
        SocketAddr::new(published.listen, port),
        &next,
        Duration::from_secs(5),
    )
    .unwrap();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_handed_over_start_loads_nothing_onto_the_port() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let dir = state();
    Dns::detached(&dir)
        .apply(Published {
            listen: "127.0.0.1".parse().unwrap(),
            lan: None,
            zone: zone(),
        })
        .unwrap();
    let dns = Dns::start_with(runtime.handle().clone(), &dir, 0, true);
    assert!(dns.is_handed_over());
    assert!(!dns.is_listening());
    assert!(dns.saved_zone().unwrap().is_some());
    // Stopping a server that never listened is a no-op that still hands over.
    dns.stop_for_handover().unwrap();
    let served = Dns::start_with(runtime.handle().clone(), &dir, 0, false);
    assert!(served.is_listening());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn the_probe_wants_an_authoritative_answer_on_udp_and_tcp() {
    // A UDP-only responder that is not authoritative fails the probe.
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap();
    let echo = std::thread::spawn(move || {
        let mut buffer = [0u8; 512];
        let (read, from) = socket.recv_from(&mut buffer).unwrap();
        let query = Message::from_vec(&buffer[..read]).unwrap();
        let mut reply = Message::new(query.metadata.id, MessageType::Response, OpCode::Query);
        reply.metadata.response_code = ResponseCode::ServFail;
        socket.send_to(&reply.to_vec().unwrap(), from).unwrap();
    });
    let err = probe(address, &zone(), Duration::from_secs(2)).unwrap_err();
    assert!(err.starts_with("dns.probe_udp"), "{err}");
    echo.join().unwrap();
}

/// Asks `name` from `from` over UDP at `to:port`.
fn ask_at(from: &str, to: &str, port: u16, name: &str) -> Message {
    let mut query = Message::new(4243, MessageType::Query, OpCode::Query);
    query.add_query(Query::query(Name::from_ascii(name).unwrap(), RecordType::A));
    let socket = UdpSocket::bind((from, 0)).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    socket
        .send_to(&query.to_vec().unwrap(), (to, port))
        .unwrap();
    let mut buffer = [0u8; 4096];
    let read = socket.recv(&mut buffer).unwrap();
    Message::from_vec(&buffer[..read]).unwrap()
}

#[test]
fn the_fallback_serves_the_wireguard_and_lan_addresses_and_drops_a_removed_lan() {
    // The in-process fallback of a node whose orbit-dns.service does not own port 53 yet: both addresses answer over
    // UDP and TCP, and a zone without `lan` retires the LAN listener.
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let dir = state();
    let dns = Dns::new(Some(runtime.handle().clone()), &dir, 0);
    let wireguard: IpAddr = "127.0.0.1".parse().unwrap();
    let lan: IpAddr = "127.0.0.2".parse().unwrap();
    let out = dns
        .apply(Published {
            listen: wireguard,
            lan: Some(lan),
            zone: zone(),
        })
        .unwrap();
    assert_eq!(out["lan"], "127.0.0.2");
    let (wg_port, lan_port) = (dns.port_of(wireguard).unwrap(), dns.port_of(lan).unwrap());
    for (address, port) in [(wireguard, wg_port), (lan, lan_port)] {
        probe(
            SocketAddr::new(address, port),
            &zone(),
            Duration::from_secs(5),
        )
        .unwrap();
    }
    assert_eq!(
        addresses(&ask_at("127.0.0.3", "127.0.0.2", lan_port, "shop.test.")),
        vec![("10.6.0.7".to_string(), TTL)]
    );
    assert!(dns.saved_zone().unwrap().unwrap().lan.is_some());

    dns.apply(Published {
        listen: wireguard,
        lan: None,
        zone: zone(),
    })
    .unwrap();
    assert_eq!(dns.port_of(lan), None, "the LAN listener is retired");
    assert_eq!(
        dns.port_of(wireguard),
        Some(wg_port),
        "the WireGuard socket stays"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while std::net::TcpStream::connect(("127.0.0.2", lan_port)).is_ok() {
        assert!(Instant::now() < deadline, "the LAN listener closed");
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_lan_bind_failure_keeps_the_previous_listeners_zone_and_file() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let dir = state();
    // A fixed port another socket already listens on at the LAN address.
    let held = std::net::TcpListener::bind("127.0.0.4:0").unwrap();
    let port = held.local_addr().unwrap().port();
    let dns = Dns::new(Some(runtime.handle().clone()), &dir, port);
    let wireguard: IpAddr = "127.0.0.1".parse().unwrap();
    if dns
        .apply(Published {
            listen: wireguard,
            lan: None,
            zone: zone(),
        })
        .is_err()
    {
        // 127.0.0.1 at that port is taken by something else on this host: nothing to prove here.
        return;
    }
    let mut changed = zone();
    changed
        .records
        .insert("gateway.orbit".into(), "10.6.0.99".parse().unwrap());
    let err = dns
        .apply(Published {
            listen: wireguard,
            lan: Some("127.0.0.4".parse().unwrap()),
            zone: changed,
        })
        .unwrap_err();
    assert!(err.starts_with("vpn.dns_listen_failed"), "{err}");
    let saved = dns.saved_zone().unwrap().unwrap();
    assert_eq!(saved.lan, None, "the file is unchanged");
    assert_eq!(saved.zone, zone());
    probe(
        SocketAddr::new(wireguard, port),
        &zone(),
        Duration::from_secs(5),
    )
    .unwrap();
    drop(held);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_stale_answer_fails_verification_of_the_new_zone() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let dir = state();
    let dns = Dns::new(Some(runtime.handle().clone()), &dir, 0);
    let old = zone();
    dns.apply(Published {
        listen: "127.0.0.1".parse().unwrap(),
        lan: None,
        zone: old.clone(),
    })
    .unwrap();
    let address = SocketAddr::new("127.0.0.1".parse().unwrap(), dns.port().unwrap());
    let mut new = old.clone();
    new.suffixes
        .insert("test".into(), "10.6.0.70".parse().unwrap());
    new.records
        .insert("gateway.orbit".into(), "10.6.0.20".parse().unwrap());
    // The server still answers the old zone: the changed names are asked first and refuse it.
    let err = verify_answers(address, &new, Some(&old), Duration::from_secs(2)).unwrap_err();
    assert!(err.contains("published zone answers"), "{err}");
    verify_answers(address, &old, Some(&new), Duration::from_secs(2)).unwrap();
    let mut grown = new.clone();
    grown
        .records
        .insert("docs.orbit".into(), "10.6.0.3".parse().unwrap());
    assert_eq!(
        probe_names(&grown, Some(&old)),
        ["docs.orbit", "gateway.orbit", "test"]
    );
    assert_eq!(probe_names(&grown, Some(&grown))[0], "docs.orbit");
    let _ = fs::remove_dir_all(&dir);
}
