use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU16;

use orbit_proto::firewall::TransportPorts;
use orbit_proto::firewall::exposure::{Access, Exposure};

use super::*;

const EDGE: [u8; 4] = [10, 44, 0, 11];
const OTHER: [u8; 4] = [10, 44, 0, 12];
const OWN: [u8; 4] = [10, 44, 0, 10];

/// A strict snapshot that opens a container's port 3000 to `EDGE`, with these operator rules.
fn snapshot(rules: Vec<FirewallRule>) -> Snapshot {
    let ports = TransportPorts::bootstrap(NonZeroU16::new(4222).unwrap());
    let mut snapshot = Snapshot::new(1, rules, ports, Vec::new());
    snapshot.access = Some(Access::Strict);
    snapshot.source_sets = BTreeMap::from([("panel".into(), BTreeSet::from([EDGE.into()]))]);
    snapshot.exposures = vec![Exposure {
        name: "panel".into(),
        zone: Zone::Wireguard,
        source: Source::Set("panel".into()),
        destination: Destination::Address(OWN.into()),
        port: NonZeroU16::new(3000).unwrap(),
        protocol: Protocol::Tcp,
        path: Path::Docker,
    }];
    snapshot
}

fn table(snapshot: Snapshot) -> Table {
    Table {
        snapshot,
        ssh_ports: Some(BTreeSet::from([22])),
    }
}

fn rule(id: u64, action: Verdict, port: &str, source: &str) -> FirewallRule {
    FirewallRule {
        id,
        action,
        port: port.into(),
        protocol: Transport::Tcp,
        source: source.into(),
    }
}

fn opening() -> Opening {
    Opening {
        node: "services".into(),
        consumer: Some("edge".into()),
        service: "process".into(),
        zone: Zone::Wireguard,
        port: 3000,
        protocol: Protocol::Tcp,
        path: Path::Docker,
        at: None,
    }
}

fn judged(rules: Vec<FirewallRule>, opening: &Opening, source: [u8; 4]) -> Result<(), String> {
    admits(
        &table(snapshot(rules)),
        opening,
        &[source.into()],
        Some(OWN.into()),
    )
}

#[test]
fn an_effective_deny_or_a_missing_consumer_is_no_open_path() {
    use Verdict::{Allow, Deny};

    assert_eq!(judged(vec![], &opening(), EDGE), Ok(()));
    let denied = |rules| judged(rules, &opening(), EDGE).unwrap_err();
    for source in ["10.44.0.11", "10.44.0.0/24", "any"] {
        let error = denied(vec![rule(1, Deny, "2000:4000", source)]);
        assert!(error.contains("denies"), "{error}");
    }
    // A deny for someone else, or behind an allow that comes first, stops nothing.
    let other = vec![rule(1, Deny, "3000", "10.44.0.12")];
    assert_eq!(judged(other, &opening(), EDGE), Ok(()));
    let behind = vec![
        rule(1, Deny, "3000", "any"),
        rule(2, Allow, "3000", "10.44.0.11"),
    ];
    assert_eq!(judged(behind, &opening(), EDGE), Ok(()));

    // Nobody named this consumer, unless an operator did.
    assert!(judged(vec![], &opening(), OTHER).is_err());
    let allowed = vec![rule(1, Allow, "3000", "10.44.0.12")];
    assert_eq!(judged(allowed, &opening(), OTHER), Ok(()));
}

#[test]
fn an_exposure_counts_only_for_its_own_zone_port_protocol_path_and_address() {
    let differs: [fn(&mut Opening); 5] = [
        |o| o.zone = Zone::ClusterLan,
        |o| o.port = 3001,
        |o| o.protocol = Protocol::Udp,
        |o| o.path = Path::Host,
        |o| o.at = Some([192, 168, 6, 10].into()),
    ];
    for differ in differs {
        let mut other = opening();
        differ(&mut other);
        assert!(judged(vec![], &other, EDGE).is_err(), "{other:?}");
    }
}

#[test]
fn a_public_port_is_open_until_a_rule_denies_it_to_everyone() {
    use Verdict::Deny;

    let mut web = opening();
    (web.consumer, web.zone, web.path) = (None, Zone::Wan, Path::Host);
    let public = |rules| {
        let mut snapshot = snapshot(rules);
        let exposure = &mut snapshot.exposures[0];
        (exposure.zone, exposure.path) = (Zone::Wan, Path::Host);
        (exposure.source, exposure.destination) = (Source::Any, Destination::Any);
        admits(&table(snapshot), &web, &[], None)
    };
    assert_eq!(public(vec![]), Ok(()));
    assert_eq!(
        public(vec![rule(1, Deny, "3000", "203.0.113.0/24")]),
        Ok(())
    );
    for source in ["any", "0.0.0.0/0"] {
        assert!(
            public(vec![rule(1, Deny, "3000", source)]).is_err(),
            "{source}"
        );
    }
    // The deny is narrower than the allow, so it comes first and drops all of IPv4.
    let behind = vec![
        rule(1, Verdict::Allow, "3000", "any"),
        rule(2, Deny, "3000", "0.0.0.0/0"),
    ];
    assert!(public(behind).is_err());
    // An exposure for some is none for everyone.
    assert!(admits(&table(snapshot(vec![])), &web, &[], None).is_err());
}

/// A caller whose address nobody knows gets in only where nobody is denied first, in the family it can come from.
#[test]
fn an_unknown_source_is_admitted_only_when_every_source_is() {
    use Verdict::{Allow, Deny};

    let judged = |rules, at: Option<&str>, public: bool| {
        let mut snapshot = snapshot(rules);
        let exposure = &mut snapshot.exposures[0];
        (exposure.zone, exposure.path) = (Zone::Wan, Path::Host);
        if public {
            (exposure.source, exposure.destination) = (Source::Any, Destination::Any);
        }
        let mut way = opening();
        (way.consumer, way.zone, way.path) = (None, Zone::Wan, Path::Host);
        way.at = at.map(|at| at.parse().unwrap());
        admits_any_source(&table(snapshot), &way)
    };
    let (v4, v6) = (Some("203.0.113.9"), Some("2001:db8::9"));
    let allow = |source| rule(1, Allow, "3000", source);
    let deny = |source| rule(2, Deny, "2000:4000", source);
    for at in [v4, v6, None] {
        assert!(judged(vec![], at, false).is_err());
        assert_eq!(judged(vec![], at, true), Ok(()));
        assert_eq!(judged(vec![allow("any")], at, false), Ok(()));
        assert!(judged(vec![allow("any"), deny("any")], at, false).is_ok());
        assert!(judged(vec![deny("any")], at, true).is_err());
        // One allow for some is none for all.
        assert!(judged(vec![allow("198.51.100.0/24")], at, false).is_err());
    }
    for (family, narrow, inside, outside) in [
        ("0.0.0.0/0", "198.51.100.7", v4, v6),
        ("::/0", "2001:db8:1::/48", v6, v4),
    ] {
        assert_eq!(judged(vec![allow(family)], inside, false), Ok(()));
        for other in [outside, None] {
            assert!(judged(vec![allow(family)], other, false).is_err());
        }
        for at in [inside, None] {
            for public in [false, true] {
                let denied = judged(vec![allow("any"), deny(narrow)], at, public);
                assert!(denied.unwrap_err().contains(narrow), "{at:?}");
            }
        }
        assert_eq!(
            judged(vec![allow("any"), deny(narrow)], outside, false),
            Ok(())
        );
    }
    let ssh = vec![rule(1, Allow, "22", "any")];
    let mut way = opening();
    (way.consumer, way.port, way.path) = (None, 22, Path::Host);
    assert!(admits_any_source(&table(snapshot(ssh)), &way).is_err());
}

/// The node drops SSH for everyone but the `admin` set before it looks at a rule or an exposure, on each port `sshd` has.
#[test]
fn every_ssh_port_is_the_admin_sets_alone() {
    let mut held = snapshot(vec![rule(1, Verdict::Allow, "2000:4000", "any")]);
    held.source_sets
        .insert(ADMIN_SET.into(), BTreeSet::from([OTHER.into()]));
    held.exposures[0].path = Path::Host;
    held.exposures[0].port = NonZeroU16::new(2222).unwrap();
    let table = |ports: Option<&[u16]>| Table {
        snapshot: held.clone(),
        ssh_ports: ports.map(|ports| ports.iter().copied().collect()),
    };
    let reaches = |table: &Table, port, zone, path, source: [u8; 4]| {
        let opening = Opening {
            port,
            zone,
            path,
            ..opening()
        };
        admits(table, &opening, &[source.into()], Some(OWN.into()))
    };
    let both = table(Some(&[22, 2222]));
    for port in [22, 2222] {
        let refused = reaches(&both, port, Zone::Wireguard, Path::Host, EDGE);
        assert!(refused.unwrap_err().contains("SSH"));
        assert_eq!(
            reaches(&both, port, Zone::Wireguard, Path::Host, OTHER),
            Ok(())
        );
        assert!(reaches(&both, port, Zone::ClusterLan, Path::Host, OTHER).is_err());
    }
    // Any other port, and a container's, keep the usual order. So does 2222 where `sshd` does not have it.
    assert_eq!(
        reaches(&both, 3000, Zone::Wireguard, Path::Host, EDGE),
        Ok(())
    );
    assert_eq!(
        reaches(&both, 2222, Zone::Wireguard, Path::Docker, EDGE),
        Ok(())
    );
    let one = table(Some(&[22]));
    assert_eq!(
        reaches(&one, 2222, Zone::Wireguard, Path::Host, EDGE),
        Ok(())
    );
    // Without the node's word nobody knows.
    let unsaid = reaches(&table(None), 3000, Zone::Wireguard, Path::Host, EDGE);
    assert!(unsaid.unwrap_err().contains("agent"));
}

/// The rules of a legacy table come before what it opens by itself, the narrower source first, as in a strict one.
#[test]
fn a_legacy_table_is_judged_by_its_rules_and_then_by_what_it_opens() {
    let deny = |id, port, source| rule(id, Verdict::Deny, port, source);
    let allow = |id, port, source| rule(id, Verdict::Allow, port, source);
    let judged = |rules: &[FirewallRule], sources: &[[u8; 4]], opens: bool| {
        let sources: Vec<IpAddr> = sources.iter().map(|ip| (*ip).into()).collect();
        legacy_admits(rules, &opening(), &sources, false, |_| opens)
    };
    let from = |rules: &[FirewallRule], sources: &[[u8; 4]]| judged(rules, sources, true);
    assert_eq!(from(&[], &[EDGE, OTHER]), Ok(()));
    assert_eq!(from(&[], &[]), Ok(()));
    let edge = [deny(1, "3000", "10.44.0.11")];
    let refused = from(&edge, &[OTHER, EDGE]).unwrap_err();
    assert_eq!(refused, "an operator rule denies 3000/tcp to 10.44.0.11");
    assert_eq!(from(&edge, &[OTHER]), Ok(()));
    // One for some of everyone leaves the port open, and one for all of them does not.
    assert_eq!(from(&edge, &[]), Ok(()));
    assert!(from(&[deny(1, "2000:4000", "any")], &[]).is_err());
    let excepted = [deny(1, "3000", "any"), allow(2, "3000", "10.44.0.11")];
    assert_eq!(from(&excepted, &[EDGE]), Ok(()));
    assert!(from(&excepted, &[EDGE, OTHER]).is_err());
    assert_eq!(from(&[deny(1, "3001", "any")], &[EDGE]), Ok(()));

    // What the table does not open by itself needs an allow for each of them.
    let one = [allow(1, "3000", "10.44.0.11")];
    assert!(
        judged(&[], &[EDGE], false)
            .unwrap_err()
            .contains("nothing opens 3000/tcp")
    );
    assert_eq!(judged(&one, &[EDGE], false), Ok(()));
    assert!(judged(&one, &[EDGE, OTHER], false).is_err());
    assert!(judged(&one, &[], false).is_err());
    assert_eq!(judged(&[allow(1, "3000", "any")], &[], false), Ok(()));

    // Nobody knows where this caller comes from, so a deny for anyone can meet it.
    let any = |rules: &[FirewallRule], opens: bool| {
        legacy_admits(rules, &opening(), &[], true, |_| opens)
    };
    assert_eq!(any(&[], true), Ok(()));
    assert!(any(&edge, true).unwrap_err().contains("10.44.0.11"));
    assert_eq!(any(&[deny(1, "3001", "any")], true), Ok(()));
    assert!(any(&one, false).is_err());
    let all = [allow(1, "3000", "any")];
    assert_eq!(any(&all, false), Ok(()));
}
