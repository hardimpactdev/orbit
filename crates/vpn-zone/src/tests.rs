//! The zone's wire form, lookup and validation, on the fixtures both sides exchange.

use super::*;

/// A `vpn/dns.json` as the agent wrote it before the zone moved here (captured from `orbit-agent-vpn` at
/// 91abb4f2, with the Hub's private name renamed since): exact, suffix, requester (IPv4 and IPv6) and LAN override
/// rules. Its SHA-256, `08affc42…a055f7`, is pinned in `orbit-agent-vpn`'s `dns::tests`.
const PUBLISHED: &str = r#"{"listen":"10.6.0.1","zone":{"records":{"app.test":"10.6.0.9","hub.orbit":"10.6.0.2","shop.example.com":"10.6.0.9"},"suffixes":{"beast":"10.6.0.5","dev.test":"10.6.0.8","test":"10.6.0.7"},"requesters":{"10.6.0.5":"beast","10.6.0.6":"sabre","10.6.0.10":"laptop","fd00::7":"phone"},"overrides":{"beast":{"app.test":"192.168.6.20","test":"192.168.6.20"},"sabre":{"test":"192.168.6.20"}}}}"#;

/// The Hub's bare `dns` payload for a Cluster with a LAN member, as `vpn_zone::build` serialized it before the zone
/// moved here (captured from `orbit-hub-core` at 91abb4f2), with the Hub's private name renamed since.
const HUB_DNS: &str = r#"{"records":{"dev.orbit":"10.44.0.3","docs.example.com":"10.44.0.3","gw.orbit":"10.44.0.2","hub.orbit":"10.44.0.2","member.orbit":"10.44.0.5","reverb.orbit":"10.44.0.3","router.orbit":"10.44.0.4","shop.alt":"10.44.0.3","shop.example.net":"10.44.0.4"},"suffixes":{"dev":"10.44.0.3","member":"10.44.0.5","router":"10.44.0.4","test":"10.44.0.4"},"requesters":{"10.44.0.2":"gw","10.44.0.3":"dev","10.44.0.4":"router","10.44.0.5":"member","10.44.0.9":"prod-1"},"overrides":{"member":{"shop.example.net":"192.168.6.20","test":"192.168.6.20"}}}"#;

fn published() -> Published {
    serde_json::from_str(PUBLISHED).unwrap()
}

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

fn v4(s: &str) -> Ipv4Addr {
    s.parse().unwrap()
}

fn a(z: &Zone, name: &str, from: &str) -> Answer {
    z.answer(name, true, ip(from))
}

#[test]
fn the_saved_envelope_round_trips_byte_for_byte() {
    let p = published();
    assert_eq!(p.listen, ip("10.6.0.1"));
    assert_eq!(p.zone.requesters[&ip("fd00::7")], "phone");
    assert_eq!(serde_json::to_string(&p).unwrap(), PUBLISHED);
    assert_eq!(serde_json::to_vec(&p).unwrap(), PUBLISHED.as_bytes());
    assert!(p.zone.validate().is_ok());
    // The envelope refuses a field it does not know; the zone inside it keeps its own shape.
    let extra = PUBLISHED.replacen(r#"{"listen""#, r#"{"extra":1,"listen""#, 1);
    assert!(serde_json::from_str::<Published>(&extra).is_err());
}

#[test]
fn an_optional_lan_listener_keeps_the_old_envelope_and_digest() {
    let p = published();
    assert_eq!(p.lan, None);
    assert_eq!(p.listeners(), vec![ip("10.6.0.1")]);
    assert_eq!(p.to_bytes(), PUBLISHED.as_bytes());
    // The digest `orbit-agent-vpn`'s `dns::tests` pins for this file, before `lan` existed.
    assert!(p.digest().starts_with("08affc42"), "{}", p.digest());
    assert!(p.digest().ends_with("a055f7"), "{}", p.digest());

    let with_lan = PUBLISHED.replacen(
        r#"{"listen":"10.6.0.1","#,
        r#"{"listen":"10.6.0.1","lan":"192.168.6.10","#,
        1,
    );
    let dual: Published = serde_json::from_str(&with_lan).unwrap();
    assert_eq!(dual.lan, Some(ip("192.168.6.10")));
    assert_eq!(dual.listeners(), vec![ip("10.6.0.1"), ip("192.168.6.10")]);
    assert_eq!(dual.to_bytes(), with_lan.as_bytes());
    assert_ne!(dual.digest(), p.digest());
    // A LAN address equal to the WireGuard one is one listener.
    let same = Published {
        lan: Some(ip("10.6.0.1")),
        ..p
    };
    assert_eq!(same.listeners(), vec![ip("10.6.0.1")]);
}

#[test]
fn the_hub_payload_round_trips_byte_for_byte_in_field_order() {
    let z: Zone = serde_json::from_str(HUB_DNS).unwrap();
    assert_eq!(serde_json::to_string(&z).unwrap(), HUB_DNS);
    assert!(z.validate().is_ok());
    // Insertion order never shows: the maps are ordered by key, IPv4 requesters numerically.
    let mut rebuilt = Zone::default();
    for (address, node) in z.requesters.iter().rev() {
        rebuilt.requesters.insert(*address, node.clone());
    }
    for (name, address) in z.records.iter().rev() {
        rebuilt.records.insert(name.clone(), *address);
    }
    rebuilt.suffixes.clone_from(&z.suffixes);
    rebuilt.overrides.clone_from(&z.overrides);
    assert_eq!(serde_json::to_string(&rebuilt).unwrap(), HUB_DNS);
}

#[test]
fn missing_maps_default_to_empty_and_serialize_as_empty_objects() {
    let z: Zone = serde_json::from_str("{}").unwrap();
    assert_eq!(z, Zone::default());
    assert_eq!(
        serde_json::to_string(&z).unwrap(),
        r#"{"records":{},"suffixes":{},"requesters":{},"overrides":{}}"#
    );
    let z: Zone = serde_json::from_str(r#"{"records":{"a.test":"10.0.0.1"}}"#).unwrap();
    assert_eq!(z.records["a.test"], v4("10.0.0.1"));
    assert!(z.suffixes.is_empty() && z.requesters.is_empty() && z.overrides.is_empty());
}

#[test]
fn lookups_follow_the_override_record_suffix_precedence() {
    let z = published().zone;
    let lan = Answer::Address(v4("192.168.6.20"));
    // Exact record, any case, with the final dot.
    assert_eq!(
        a(&z, "Hub.Orbit.", "10.6.0.10"),
        Answer::Address(v4("10.6.0.2"))
    );
    // A suffix answers itself and every descendant, never a sibling sharing its last characters.
    assert_eq!(a(&z, "test", "10.6.0.10"), Answer::Address(v4("10.6.0.7")));
    assert_eq!(
        a(&z, "x.y.test", "10.6.0.10"),
        Answer::Address(v4("10.6.0.7"))
    );
    assert_eq!(a(&z, "attest", "10.6.0.10"), Answer::Forward);
    // The most specific suffix wins.
    assert_eq!(
        a(&z, "a.dev.test", "10.6.0.10"),
        Answer::Address(v4("10.6.0.8"))
    );
    // The requester's override for the exact name, then the exact record, then its suffix override.
    assert_eq!(a(&z, "app.test", "10.6.0.5"), lan);
    assert_eq!(
        a(&z, "app.test", "10.6.0.6"),
        Answer::Address(v4("10.6.0.9")),
        "an exact record beats a suffix override"
    );
    assert_eq!(a(&z, "shop.test", "10.6.0.6"), lan);
    assert_eq!(a(&z, "shop.test", "10.6.0.5"), lan);
    // An IPv4-mapped IPv6 source is the IPv4 requester; an IPv6 requester is matched as itself.
    assert_eq!(a(&z, "shop.test", "::ffff:10.6.0.5"), lan);
    assert_eq!(
        a(&z, "shop.test", "fd00::7"),
        Answer::Address(v4("10.6.0.7"))
    );
    // An unknown requester gets the plain answer.
    assert_eq!(
        a(&z, "shop.test", "10.9.9.9"),
        Answer::Address(v4("10.6.0.7"))
    );
    // Other types on zone names are NODATA; other names forward, and an exact record covers no descendant.
    let from = ip("10.6.0.10");
    assert_eq!(z.answer("shop.example.com", false, from), Answer::NoData);
    assert_eq!(z.answer("x.test", false, from), Answer::NoData);
    assert_eq!(
        z.answer("app.test", false, ip("::ffff:10.6.0.5")),
        Answer::NoData
    );
    assert_eq!(z.answer("example.com", true, from), Answer::Forward);
    assert_eq!(
        z.answer("sub.shop.example.com", true, from),
        Answer::Forward
    );
    assert_eq!(z.answer("nowhere.example", false, from), Answer::Forward);
}

#[test]
fn validation_refuses_bad_names_excessive_entries_and_orphan_overrides() {
    let refused = |z: &Zone| z.validate().unwrap_err();
    let base = published().zone;

    let mut z = base.clone();
    z.records.insert("Bad Name".into(), Ipv4Addr::LOCALHOST);
    assert!(refused(&z).starts_with("vpn.dns_zone_invalid: name"));
    let mut z = base.clone();
    z.suffixes.insert("-dash.test".into(), Ipv4Addr::LOCALHOST);
    assert!(refused(&z).contains("-dash.test"));
    let mut z = base.clone();
    z.overrides
        .get_mut("beast")
        .unwrap()
        .insert("_acme.test".into(), Ipv4Addr::LOCALHOST);
    assert!(refused(&z).contains("override name"));

    let mut z = base.clone();
    z.overrides.insert("ghost".into(), BTreeMap::new());
    assert!(refused(&z).contains("ghost"));

    let many = |i: usize| format!("n{i}.test");
    let mut z = base.clone();
    z.records = (0..=MAX_ENTRIES)
        .map(|i| (many(i), Ipv4Addr::LOCALHOST))
        .collect();
    assert_eq!(refused(&z), "vpn.dns_zone_invalid: too many entries");
    let mut z = base.clone();
    z.suffixes = (0..=MAX_ENTRIES)
        .map(|i| (many(i), Ipv4Addr::LOCALHOST))
        .collect();
    assert_eq!(refused(&z), "vpn.dns_zone_invalid: too many entries");
    let mut z = base;
    z.requesters = (0..=MAX_ENTRIES)
        .map(|i| {
            let i = u32::try_from(i).unwrap();
            (IpAddr::V4(Ipv4Addr::from(0x0a00_0000 + i)), many(0))
        })
        .collect();
    assert_eq!(refused(&z), "vpn.dns_zone_invalid: too many requesters");
}

#[test]
fn names_are_normalized_and_checked() {
    assert!(valid_name("shop.alt"));
    assert!(valid_name(&format!("{}.test", "a".repeat(63))));
    assert!(!valid_name(&format!("{}.test", "a".repeat(64))));
    assert!(!valid_name(&"a.".repeat(127)));
    assert!(!valid_name("_acme.example"));
    assert!(!valid_name("-a.example"));
    assert!(!valid_name("a-.example"));
    assert!(!valid_name("Shop.alt"));
    assert!(!valid_name("a..b"));
    assert!(!valid_name("shop.alt."));
    assert!(!valid_name(""));
    assert_eq!(normalize("Docs.Example.COM."), "docs.example.com");
}

#[test]
fn suffix_of_finds_the_most_specific_parent() {
    let suffixes = published().zone.suffixes;
    assert_eq!(suffix_of(&suffixes, "a.b.dev.test"), Some("dev.test"));
    assert_eq!(suffix_of(&suffixes, "test"), Some("test"));
    assert_eq!(suffix_of(&suffixes, "attest"), None);
}

#[test]
fn a_withheld_name_gets_no_address_from_any_suffix() {
    let mut zone = published().zone;
    let member = Ipv4Addr::new(10, 44, 0, 17);
    let asker = IpAddr::V4(Ipv4Addr::new(10, 44, 0, 99));
    zone.suffixes.insert("orbit".into(), member);
    zone.requesters.insert(asker, "asker".into());
    zone.overrides
        .insert("asker".into(), BTreeMap::from([("orbit".into(), member)]));
    zone.records.insert("mailpit.orbit".into(), WITHHELD);
    zone.validate().unwrap();
    for source in [asker, IpAddr::V4(Ipv4Addr::new(10, 44, 0, 98))] {
        assert_eq!(zone.answer("mailpit.orbit", true, source), Answer::NoData);
        assert_eq!(
            zone.answer("other.orbit", true, source),
            Answer::Address(member)
        );
    }
}
