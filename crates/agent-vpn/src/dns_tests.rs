//! The DNS server over real sockets on loopback, on a port the kernel picks.

use std::net::UdpSocket;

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
    again.listen(saved.listen).unwrap();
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
        upstreams(conf, listen),
        vec![
            "192.0.2.53".parse::<IpAddr>().unwrap(),
            "fe80::1".parse().unwrap()
        ]
    );
    assert_eq!(
        upstreams("nameserver 127.0.0.53\n", listen),
        vec![
            "1.1.1.1".parse::<IpAddr>().unwrap(),
            "8.8.8.8".parse().unwrap()
        ]
    );
}
