//! The zone file, and the verifier against a stand-in server on loopback.

use std::{collections::BTreeMap, net::UdpSocket};

use super::stand_in::{Source, StandIn};
use super::*;

fn state() -> tempfile_dir::Dir {
    tempfile_dir::Dir::new()
}

/// A temporary state folder, deleted when dropped (this crate has no `tempfile`).
mod tempfile_dir {
    pub struct Dir(pub String);

    impl Dir {
        pub fn new() -> Self {
            Self(
                std::env::temp_dir()
                    .join(format!("orbit-dns-{}", uuid::Uuid::new_v4()))
                    .to_string_lossy()
                    .into_owned(),
            )
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

fn zone() -> Zone {
    serde_json::from_value(json!({
        "records": {"hub.orbit": "10.6.0.2"},
        "suffixes": {"test": "10.6.0.7"},
        "requesters": {"127.0.0.1": "beast"},
        "overrides": {"beast": {"test": "192.168.6.20"}}
    }))
    .unwrap()
}

fn published(listen: &str, zone: Zone) -> Published {
    Published {
        listen: listen.parse().unwrap(),
        lan: None,
        zone,
    }
}

fn loopback() -> SocketAddr {
    "127.0.0.1:0".parse().unwrap()
}

#[test]
fn the_zone_ttl_is_the_cluster_ttl() {
    // orbit-vpn-zone (and orbit-dns) cannot depend on orbit-proto; this keeps the two TTLs one value.
    assert_eq!(TTL, orbit_proto::cluster::DNS_TTL);
    assert_eq!(orbit_vpn_zone::DNS_TTL, orbit_proto::cluster::DNS_TTL);
}

#[test]
fn apply_publishes_the_file_and_reports_its_digest_restore_and_withdraw_follow() {
    let dir = state();
    let file = ZoneFile::new(&dir.0);
    assert_eq!(file.saved().unwrap(), None);
    let first = published("10.6.0.1", zone());
    let out = file.apply(first.clone()).unwrap();
    assert_eq!(out["changed"], true);
    assert_eq!(out["records"], 1);
    assert_eq!(out["suffixes"], 1);
    assert_eq!(out["digest"], first.digest());
    assert_eq!(out["digest"], digest(&fs::read(file.path()).unwrap()));
    assert_eq!(file.saved().unwrap(), Some(first.clone()));
    assert!(file.path().ends_with("vpn/dns.json"));

    let mut next = first.clone();
    next.zone
        .records
        .insert("metrics.orbit".into(), "10.6.0.2".parse().unwrap());
    file.apply(next.clone()).unwrap();
    assert_eq!(file.saved().unwrap(), Some(next));
    file.restore(Some(first.clone())).unwrap();
    assert_eq!(file.saved().unwrap(), Some(first));
    file.restore(None).unwrap();
    assert_eq!(file.saved().unwrap(), None);
    assert!(!file.withdraw().unwrap(), "already gone");
}

#[test]
fn a_repeat_apply_reports_no_change_and_bad_zones_are_refused() {
    let dir = state();
    let file = ZoneFile::new(&dir.0);
    let good = published("10.6.0.1", zone());
    assert_eq!(file.apply(good.clone()).unwrap()["changed"], true);
    assert_eq!(file.apply(good.clone()).unwrap()["changed"], false);
    let saved = fs::read(file.path()).unwrap();

    let mut orphan = zone();
    orphan.overrides.insert("ghost".into(), BTreeMap::new());
    let mut bad_name = zone();
    bad_name
        .suffixes
        .insert("Not A Name".into(), "10.6.0.1".parse().unwrap());
    for bad in [orphan, bad_name] {
        let err = file.apply(published("10.6.0.9", bad)).unwrap_err();
        assert!(err.starts_with("vpn.dns_zone_invalid"), "{err}");
        assert_eq!(
            fs::read(file.path()).unwrap(),
            saved,
            "the file is untouched"
        );
        assert_eq!(file.saved().unwrap(), Some(good.clone()));
    }
}

/// A `vpn/dns.json` and its digest as this agent wrote them before the zone moved to `orbit-vpn-zone` (91abb4f2), with
/// the Hub's private name renamed since.
const PUBLISHED: &str = r#"{"listen":"10.6.0.1","zone":{"records":{"app.test":"10.6.0.9","hub.orbit":"10.6.0.2","shop.example.com":"10.6.0.9"},"suffixes":{"beast":"10.6.0.5","dev.test":"10.6.0.8","test":"10.6.0.7"},"requesters":{"10.6.0.5":"beast","10.6.0.6":"sabre","10.6.0.10":"laptop","fd00::7":"phone"},"overrides":{"beast":{"app.test":"192.168.6.20","test":"192.168.6.20"},"sabre":{"test":"192.168.6.20"}}}}"#;
const PUBLISHED_DIGEST: &str = "08affc421d693365159d138028a3f445c6ae8d9c50e118dfe11a5c1627a055f7";

#[test]
fn the_saved_file_and_its_digest_are_unchanged_by_the_shared_zone() {
    let dir = state();
    let file = ZoneFile::new(&dir.0);
    let published: Published = serde_json::from_str(PUBLISHED).unwrap();
    let out = file.apply(published.clone()).unwrap();
    assert_eq!(out["digest"], PUBLISHED_DIGEST);
    assert_eq!(fs::read(file.path()).unwrap(), PUBLISHED.as_bytes());
    assert_eq!(file.saved().unwrap(), Some(published));
    let again: Published = serde_json::from_slice(&fs::read(file.path()).unwrap()).unwrap();
    assert_eq!(file.apply(again).unwrap()["changed"], false);
    assert_eq!(digest(PUBLISHED.as_bytes()), PUBLISHED_DIGEST);
}

#[test]
fn an_invalid_saved_zone_is_refused_and_left_on_disk() {
    let dir = state();
    let file = ZoneFile::new(&dir.0);
    fs::create_dir_all(file.path().parent().unwrap()).unwrap();
    let invalid = br#"{"listen":"127.0.0.1","zone":{"records":{"Bad Name":"10.6.0.2"},"suffixes":{},"requesters":{},"overrides":{"ghost":{"test":"10.6.0.3"}}}}"#;
    fs::write(file.path(), invalid).unwrap();
    let err = file.saved().unwrap_err();
    assert!(err.contains("vpn.dns_zone_invalid"), "{err}");
    assert!(err.contains("dns.json"), "names the file: {err}");
    assert_eq!(fs::read(file.path()).unwrap(), invalid);
    // A valid zone from the Hub replaces it.
    assert_eq!(
        file.apply(published("127.0.0.1", zone())).unwrap()["changed"],
        true
    );
    assert!(file.saved().unwrap().is_some());
}

#[test]
fn the_wire_format_round_trips_a_query_and_its_answer() {
    let query = wire::query(0x1234, "Hub.Orbit.").unwrap();
    let (id, flags, name, kind, class) = wire::parse_query(&query).unwrap();
    assert_eq!(
        (id, name.as_str(), kind, class),
        (0x1234, "hub.orbit", 1, 1)
    );
    let reply = wire::reply(&query, flags, Some(Some("10.6.0.2".parse().unwrap())), TTL);
    let parsed = wire::Reply::parse(&reply).unwrap();
    assert_eq!(parsed.id, 0x1234);
    assert!(parsed.response && parsed.authoritative);
    assert_eq!(parsed.rcode, 0);
    assert_eq!(parsed.addresses, ["10.6.0.2".parse::<Ipv4Addr>().unwrap()]);
    let refused = wire::Reply::parse(&wire::reply(&query, flags, None, TTL)).unwrap();
    assert!(!refused.authoritative && refused.rcode == 5);
    assert!(wire::query(1, "a..b").is_err());
    assert!(wire::query(1, &"x".repeat(64)).is_err());
    assert!(
        wire::Reply::parse(&reply[..reply.len() - 1]).is_err(),
        "cut short"
    );
}

#[test]
fn the_verifier_accepts_the_published_zone_with_its_split_horizon_over_udp_and_tcp() {
    let server = StandIn::serve(loopback(), Source::Fixed(zone())).unwrap();
    // The asking address 127.0.0.1 is node beast, whose override for `test` the server answers and the verifier expects.
    probe(server.address(), &zone(), Duration::from_secs(5)).unwrap();
    let mut other = zone();
    other.overrides.clear();
    other.requesters.clear();
    let err = probe(server.address(), &other, Duration::from_secs(2)).unwrap_err();
    assert!(err.contains("published zone answers"), "{err}");
}

#[test]
fn the_probe_wants_an_authoritative_answer_on_udp_and_tcp() {
    // A UDP-only responder that is not authoritative fails the probe.
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap();
    let echo = std::thread::spawn(move || {
        let mut buffer = [0u8; 512];
        let (read, from) = socket.recv_from(&mut buffer).unwrap();
        let (_, flags, ..) = wire::parse_query(&buffer[..read]).unwrap();
        socket
            .send_to(&wire::reply(&buffer[..read], flags, None, TTL), from)
            .unwrap();
    });
    let err = probe(address, &zone(), Duration::from_secs(2)).unwrap_err();
    assert!(err.starts_with("dns.probe_udp"), "{err}");
    echo.join().unwrap();

    // Nobody listening: no answer at all.
    let free = UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    assert!(probe(free, &zone(), Duration::from_millis(300)).is_err());
}

#[test]
fn a_stale_answer_fails_verification_of_the_new_zone() {
    let old = zone();
    let server = StandIn::serve(loopback(), Source::Fixed(old.clone())).unwrap();
    let address = server.address();
    let mut new = old.clone();
    new.suffixes
        .insert("test".into(), "10.6.0.70".parse().unwrap());
    new.records
        .insert("hub.orbit".into(), "10.6.0.20".parse().unwrap());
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
        ["docs.orbit", "hub.orbit", "test"]
    );
    assert_eq!(probe_names(&grown, Some(&grown))[0], "docs.orbit");
}

#[test]
fn a_server_reading_the_file_answers_each_published_zone() {
    let dir = state();
    let file = ZoneFile::new(&dir.0);
    let first = published("127.0.0.1", zone());
    file.apply(first.clone()).unwrap();
    let server = StandIn::serve(loopback(), Source::File(file.path().to_owned())).unwrap();
    probe(server.address(), &first.zone, Duration::from_secs(5)).unwrap();
    let mut next = first.clone();
    next.zone
        .records
        .insert("hub.orbit".into(), "10.6.0.99".parse().unwrap());
    file.apply(next.clone()).unwrap();
    verify_answers(
        server.address(),
        &next.zone,
        Some(&first.zone),
        Duration::from_secs(5),
    )
    .unwrap();
}
