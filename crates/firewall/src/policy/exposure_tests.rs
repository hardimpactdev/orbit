use std::num::NonZeroU16;

use orbit_proto::firewall::exposure::Protocol as Wire;

use crate::nft::{Ruleset, Verdict as V};
use crate::policy::tests::{Packet, SOMEONE};
use crate::policy::{
    ClusterLanAllow, ClusterLanProtocol, LanDatabase, ServicePort, describe, hash_with_policy,
    render_with_policy,
};
use crate::store::{Firewall, Live, matches};

use super::*;

const LAN: Ipv4Addr = Ipv4Addr::new(192, 168, 6, 10);
/// A member of `callers`, of each family.
const CALLER: [&str; 2] = ["10.44.0.7", "2001:db8::7"];
const ADMIN: [&str; 2] = ["10.44.0.2", "fd44::2"];
const IPS_DST_NAT: u32 = 1 << 5;

fn exposure(name: &str, zone: Zone, path: Path) -> Exposure {
    Exposure {
        name: name.into(),
        zone,
        source: Source::Any,
        destination: Destination::Any,
        port: NonZeroU16::new(8080).unwrap(),
        protocol: Wire::Tcp,
        path,
    }
}

fn members(addresses: [&str; 2]) -> BTreeSet<IpAddr> {
    addresses.map(|ip| ip.parse().unwrap()).into()
}

fn names(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|&name| name.to_owned()).collect()
}

/// A node with everything legacy access opens: a web role, a managed database, Cluster peers and Instances. Its LAN is
/// `eth1`, and it leaves by `eth0` for IPv4 and by `eth2` for IPv6. `eth3` is a private network nobody recorded.
fn legacy() -> HostPolicy {
    let web = |label: &str, port| ServicePort {
        label: label.into(),
        protocol: Protocol::Tcp,
        port,
    };
    HostPolicy {
        wireguard_interface: Some("wg0".into()),
        wireguard_ports: vec![51820],
        incus_bridge: Some("incus0".into()),
        bridge_input_ports: vec![3128, 8443],
        role_ports: vec![web("http", 80), web("https", 443)],
        lan_databases: vec![LanDatabase {
            address: LAN,
            port: NonZeroU16::new(5432).unwrap(),
        }],
        lan_dns: vec![LAN],
        cluster_lan_allows: vec![ClusterLanAllow {
            source: [192, 168, 6, 20].into(),
            protocol: ClusterLanProtocol::Tcp,
            port: NonZeroU16::new(8444).unwrap(),
        }],
        ..HostPolicy::enforce()
    }
}

fn strict(exposures: Vec<Exposure>) -> HostPolicy {
    let mut host = legacy();
    host.bridge_input_ports.extend([80, 443]);
    host.strict = Some(Strict {
        lan_address: Some(LAN),
        source_sets: BTreeMap::from([
            ("admin".into(), members(ADMIN)),
            ("callers".into(), members(CALLER)),
        ]),
        exposures,
        zones: Zones {
            cluster_lan: Some("eth1".into()),
            wan_ipv4: names(&["eth0"]),
            wan_ipv6: names(&["eth2"]),
        },
    });
    host
}

fn table(host: &HostPolicy) -> Ruleset {
    render_with_policy("test", &[], &[], host).unwrap()
}

/// The rules of the exposures alone: what another rule admits does not hide what they match.
fn exposed(exposures: Vec<Exposure>) -> Ruleset {
    let mut table = table(&strict(exposures));
    let ours = |rule: &crate::nft::Rule| rule.comment.starts_with("floor:expose-");
    table.rules.retain(ours);
    table
}

/// A new connection from `source` that comes in on `ingress`, of the family of `source`.
fn packet(ingress: &'static str, source: &str, dport: u16) -> Packet<'static> {
    let source: IpAddr = source.parse().unwrap();
    Packet {
        ingress,
        egress: "docker0",
        source,
        destination: if source.is_ipv4() {
            LAN.into()
        } else {
            "2001:db8::10".parse().unwrap()
        },
        protocol: Protocol::Tcp,
        dport,
        state: 8,
        status: 0,
        direction: 0,
        mark: 0,
    }
}

/// The same after Docker's DNAT.
fn published(ingress: &'static str, source: &str, dport: u16) -> Packet<'static> {
    Packet {
        status: IPS_DST_NAT,
        ..packet(ingress, source, dport)
    }
}

const ZONES: [(Zone, &str); 4] = [
    (Zone::Wireguard, "wg0"),
    (Zone::Incus, "incus0"),
    (Zone::ClusterLan, "eth1"),
    (Zone::Wan, "eth0"),
];
const PATHS: [(Path, &str, &str); 2] = [
    (Path::Host, "input", "forward"),
    (Path::Docker, "forward", "input"),
];

#[test]
fn exposure_matches_zone_source_destination_port_protocol_and_path() {
    for (zone, ingress) in ZONES {
        for (path, chain, other) in PATHS {
            let exact = Exposure {
                source: Source::Set("callers".into()),
                destination: Destination::Address(LAN),
                ..exposure("service", zone, path)
            };
            let table = exposed(vec![exact]);
            let declared = published(ingress, CALLER[0], 8080);
            let case = format!("{zone:?} {path:?}");
            assert_eq!(declared.verdict(&table, chain), V::Accept, "{case}");
            assert_eq!(declared.verdict(&table, other), V::Drop, "{case}: the path");
            let differs = |what: &str, change: fn(&mut Packet<'_>)| {
                let mut packet = declared.clone();
                change(&mut packet);
                assert_eq!(packet.verdict(&table, chain), V::Drop, "{case}: {what}");
            };
            differs("an interface in no zone", |p| p.ingress = "eth3");
            differs("another source", |p| p.source = SOMEONE);
            differs("another destination", |p| p.destination = SOMEONE);
            differs("another port", |p| p.dport = 8081);
            differs("another protocol", |p| p.protocol = Protocol::Udp);
            if path == Path::Docker {
                differs("no DNAT", |p| p.status = 0);
                differs("no container", |p| p.egress = "eth1");
                let mut own_network = declared.clone();
                own_network.egress = "br-ci";
                assert_eq!(own_network.verdict(&table, chain), V::Accept, "{case}");
            }
        }
    }
}

#[test]
fn same_source_on_the_wrong_interface_is_dropped() {
    for (path, chain, _) in PATHS {
        for (zone, right) in ZONES {
            let table = exposed(vec![Exposure {
                source: Source::Set("callers".into()),
                ..exposure("service", zone, path)
            }]);
            for ingress in ["wg0", "incus0", "eth0", "eth1", "eth3"] {
                let verdict = published(ingress, CALLER[0], 8080).verdict(&table, chain);
                let expected = if ingress == right { V::Accept } else { V::Drop };
                assert_eq!(verdict, expected, "{zone:?} {path:?} from {ingress}");
            }
        }
    }
    // An administrator's address on another interface is not the administrator.
    let table = table(&strict(Vec::new()));
    for ingress in ["eth0", "eth1", "eth3", "incus0"] {
        let ssh = packet(ingress, ADMIN[0], 22);
        assert_eq!(ssh.verdict(&table, "input"), V::Drop, "{ingress}");
    }
}

#[test]
fn wan_exposures_cover_ipv6() {
    for source in [Source::Any, Source::Set("callers".into())] {
        for (path, chain, _) in PATHS {
            let wan = Exposure {
                source: source.clone(),
                ..exposure("web", Zone::Wan, path)
            };
            let table = exposed(vec![wan.clone()]);
            for (caller, right, wrong) in [(CALLER[0], "eth0", "eth2"), (CALLER[1], "eth2", "eth0")]
            {
                let from = |ingress| published(ingress, caller, 8080).verdict(&table, chain);
                let case = format!("{source:?} {path:?} {caller}");
                assert_eq!(from(right), V::Accept, "{case}");
                assert_eq!(from(wrong), V::Drop, "{case}");
            }
            // With one default interface for both, both come in there.
            let mut host = strict(vec![wan]);
            host.strict.as_mut().unwrap().zones.wan_ipv6 = names(&["eth0"]);
            let single = super::super::render_with_policy("test", &[], &[], &host).unwrap();
            for caller in CALLER {
                let packet = published("eth0", caller, 8080);
                assert_eq!(packet.verdict(&single, chain), V::Accept, "{caller}");
            }
        }
    }
}

#[test]
fn strict_has_no_blanket_wireguard_docker_role_or_database_rule() {
    let (before, table) = (table(&legacy()), table(&strict(Vec::new())));
    let comments = |table: &Ruleset| -> BTreeSet<String> {
        let comments = table.rules.iter().map(|rule| rule.comment.clone());
        comments.collect()
    };
    let gone: Vec<_> = comments(&before)
        .difference(&comments(&table))
        .cloned()
        .collect();
    assert_eq!(
        gone,
        [
            "floor:lan-database",
            "floor:role-dnat-http",
            "floor:role-dnat-https",
            "floor:role-http",
            "floor:role-https",
            "floor:wireguard-docker-dnat",
            "floor:wireguard-if",
        ]
    );
    // All it has instead are two that drop.
    let new: Vec<_> = comments(&table)
        .difference(&comments(&before))
        .cloned()
        .collect();
    assert_eq!(new, ["floor:ssh-closed", "floor:undeclared"]);
    for rule in table.rules.iter().filter(|r| new.contains(&r.comment)) {
        assert_eq!(rule.exprs.last(), Some(&Expr::Verdict(V::Drop)));
    }

    // Nothing undeclared passes, and all of it did.
    for (packet, chain) in [
        (packet("wg0", CALLER[0], 7001), "input"),
        (packet("wg0", CALLER[0], 443), "input"),
        (published("wg0", CALLER[0], 15432), "forward"),
        (packet("eth0", CALLER[0], 443), "input"),
        (published("eth0", CALLER[0], 443), "forward"),
        (packet("eth3", "10.20.0.9", 443), "input"),
        (published("eth1", "192.168.6.9", 5432), "forward"),
        (packet("eth0", CALLER[0], 22), "input"),
        (packet("wg0", CALLER[0], 22), "input"),
    ] {
        let case = format!("{} {} {chain}", packet.ingress, packet.dport);
        assert_eq!(packet.verdict(&before, chain), V::Accept, "{case}");
        assert_eq!(packet.verdict(&table, chain), V::Drop, "{case}");
    }
    // An Instance reaches its own node's Caddy on every port of it, in both.
    for port in [80, 443, 8443, 3128] {
        let visit = packet("incus0", "10.253.0.7", port);
        for table in [&before, &table] {
            assert_eq!(visit.verdict(table, "input"), V::Accept, "{port}");
        }
    }
    // Peers of the Cluster come in on the LAN, to the LAN address.
    let peer = packet("eth1", "192.168.6.20", 8444);
    assert_eq!(peer.verdict(&table, "input"), V::Accept);
    let elsewhere = [
        Packet {
            ingress: "eth0",
            ..peer.clone()
        },
        Packet {
            destination: "192.0.2.10".parse().unwrap(),
            ..peer
        },
    ];
    for packet in elsewhere {
        assert_eq!(packet.verdict(&before, "input"), V::Accept);
        assert_eq!(packet.verdict(&table, "input"), V::Drop);
    }
}

#[test]
fn strict_ssh_only_from_admin_on_wireguard() {
    let mut host = strict(Vec::new());
    host.ssh_ports = vec![22, 2222];
    let table = table(&host);
    for port in [22, 2222] {
        for admin in ADMIN {
            let ssh = packet("wg0", admin, port);
            assert_eq!(ssh.verdict(&table, "input"), V::Accept, "{admin} {port}");
        }
        for ingress in ["wg0", "eth0", "eth1", "eth2", "incus0", "docker0"] {
            for source in CALLER {
                let ssh = packet(ingress, source, port);
                let verdict = ssh.verdict(&table, "input");
                assert_eq!(verdict, V::Drop, "{source} on {ingress}");
            }
        }
    }
}

/// What the Hub counts on when a switch to strict access came to nothing (`orbit_hub_core::firewall::paths`): beside the operator rules a
/// legacy table opens `WireGuard` whole, the role ports everywhere, and a managed database to its LAN. A container's port on the LAN
/// stays closed, and a deny comes before all of these.
#[test]
fn a_legacy_table_opens_wireguard_the_role_ports_and_managed_databases_alone() {
    let verdict =
        |rules: Vec<crate::rules::FirewallRule>, packet: &Packet<'static>, chain: &str| {
            let firewall = Firewall {
                netfilter: (),
                table: "test".into(),
                rules,
                policy: legacy(),
                emergency: None,
                grants: Vec::new(),
            };
            packet.verdict(&firewall.plan().unwrap().0.unwrap(), chain)
        };
    let rule = |action, source: &str| crate::rules::FirewallRule {
        id: 1,
        action,
        port: "1:65535".into(),
        protocol: crate::rules::Transport::Tcp,
        source: source.into(),
    };
    let (wireguard, neighbour) = (CALLER[0], "192.168.6.77");
    for (packet, chain, expected) in [
        (published("wg0", wireguard, 8080), "forward", V::Accept),
        (packet("wg0", wireguard, 9000), "input", V::Accept),
        (packet("eth1", neighbour, 443), "input", V::Accept),
        (packet("eth0", "203.0.113.7", 443), "input", V::Accept),
        (published("eth1", neighbour, 5432), "forward", V::Accept),
        (published("eth1", neighbour, 8080), "forward", V::Drop),
        (packet("eth1", neighbour, 9000), "input", V::Drop),
    ] {
        let case = format!("{} {} {}", packet.ingress, packet.source, packet.dport);
        assert_eq!(verdict(Vec::new(), &packet, chain), expected, "{case}");
        let source = packet.source.to_string();
        let allow = vec![rule(crate::rules::Verdict::Allow, &source)];
        assert_eq!(verdict(allow, &packet, chain), V::Accept, "{case}");
        let deny = vec![rule(crate::rules::Verdict::Deny, &source)];
        assert_eq!(verdict(deny, &packet, chain), V::Drop, "{case}");
    }
}

/// What the rollout guide has an operator check from the outside, in both directions: a public address opens no new SSH connection to
/// a strict node, also on a port of its own, and does to a legacy one. Only something beside this table keeps it closed there.
#[test]
fn public_ssh_closes_with_strict_access_and_opens_again_with_legacy_on_both_families() {
    let mut host = strict(Vec::new());
    host.ssh_ports = vec![22, 2222];
    let closed = table(&host);
    host.strict = None;
    let open = table(&host);
    for port in [22, 2222] {
        for (ingress, source) in [("eth0", "203.0.113.7"), ("eth2", "2001:db8:ffff::7")] {
            let ssh = packet(ingress, source, port);
            assert_eq!(ssh.verdict(&closed, "input"), V::Drop, "{source} {port}");
            assert_eq!(ssh.verdict(&open, "input"), V::Accept, "{source} {port}");
        }
        for admin in ADMIN {
            let ssh = packet("wg0", admin, port);
            for table in [&closed, &open] {
                assert_eq!(ssh.verdict(table, "input"), V::Accept, "{admin} {port}");
            }
        }
    }
}

/// The whole input chain, with an operator's allows and exposures that cover the SSH ports in every way they can.
#[test]
fn nothing_an_operator_or_exposure_allows_opens_strict_ssh_to_another_source() {
    let exposures: Vec<_> = ZONES
        .into_iter()
        .zip(["wireguard", "incus", "lan", "wan"])
        .flat_map(|((zone, _), name)| {
            [22, 2222].map(|port| Exposure {
                port: NonZeroU16::new(port).unwrap(),
                ..exposure(&format!("{name}-{port}"), zone, Path::Host)
            })
        })
        .collect();
    let allow = |id, port: &str, source: &str| crate::rules::FirewallRule {
        id,
        action: crate::rules::Verdict::Allow,
        port: port.into(),
        protocol: crate::rules::Transport::Any,
        source: source.into(),
    };
    let opening = crate::policy::emergency::Opening {
        ssh_ports: vec![22, 2222],
        interface: None,
        left: std::time::Duration::from_secs(60),
    };
    let mut firewall = Firewall {
        netfilter: (),
        table: "test".into(),
        rules: vec![
            allow(1, "22", "any"),
            allow(2, "20:30", CALLER[0]),
            allow(3, "2000:3000", "any"),
            allow(4, "1:65535", CALLER[1]),
        ],
        policy: strict(exposures),
        emergency: None,
        grants: Vec::new(),
    };
    firewall.policy.ssh_ports = vec![22, 2222];
    let (closed, rules) = firewall.plan().unwrap();
    let closed = closed.unwrap();
    firewall.emergency = Some(opening);
    let open = firewall.plan().unwrap().0.unwrap();
    firewall.policy.strict = None;
    firewall.emergency = None;
    let legacy = firewall.plan().unwrap().0.unwrap();
    for port in [22, 2222] {
        for ingress in ["wg0", "incus0", "eth0", "eth1", "eth2", "eth3", "docker0"] {
            for source in CALLER.into_iter().chain(ADMIN) {
                let mut ssh = packet(ingress, source, port);
                let admin = ingress == "wg0" && ADMIN.contains(&source);
                let expected = if admin { V::Accept } else { V::Drop };
                let case = format!("{source} on {ingress} to {port}");
                assert_eq!(ssh.verdict(&closed, "input"), expected, "{case}");
                // An opening on the console and an open connection come first, and legacy access is as it was.
                assert_eq!(ssh.verdict(&open, "input"), V::Accept, "{case}");
                assert_eq!(ssh.verdict(&legacy, "input"), V::Accept, "{case}");
                ssh.state = 2;
                assert_eq!(ssh.verdict(&closed, "input"), V::Accept, "{case}");
            }
        }
        let own = packet("lo", CALLER[0], port);
        assert_eq!(own.verdict(&closed, "input"), V::Accept);
    }
    // The rules stay, and open every other port they name.
    assert_eq!(rules.len(), 4);
    let other = packet("eth0", CALLER[0], 25);
    assert_eq!(other.verdict(&closed, "input"), V::Accept);
}

/// `docker0` and `br-*` are Docker's, unless the node names one of them as its own.
#[test]
fn strict_closes_an_interface_of_the_node_that_is_named_like_a_docker_bridge() {
    let mut host = strict(vec![
        exposure("api", Zone::Wireguard, Path::Docker),
        exposure("lan", Zone::ClusterLan, Path::Docker),
        exposure("wan", Zone::Wan, Path::Docker),
    ]);
    host.wireguard_interface = Some("br-vpn".into());
    let zones = &mut host.strict.as_mut().unwrap().zones;
    zones.cluster_lan = Some("br-lan".into());
    zones.wan_ipv4 = names(&["br-wan"]);
    zones.wan_ipv6 = names(&["br-wan"]);
    let strict = table(&host);
    host.strict = None;
    let legacy = table(&host);
    let to = |mut packet: Packet<'static>, egress, destination: &str| {
        packet.egress = egress;
        packet.destination = destination.parse().unwrap();
        packet
    };
    for ingress in ["br-vpn", "br-lan", "br-wan"] {
        for source in CALLER {
            for egress in ["docker0", "br-ci"] {
                let mut declared = published(ingress, source, 8080);
                declared.egress = egress;
                assert_eq!(declared.verdict(&strict, "forward"), V::Accept);
                for (port, status) in [(15432, IPS_DST_NAT), (5432, 0), (53, IPS_DST_NAT)] {
                    let undeclared = Packet {
                        dport: port,
                        status,
                        ..declared.clone()
                    };
                    let case = format!("{source} {ingress} > {egress} {port}");
                    assert_eq!(undeclared.verdict(&strict, "forward"), V::Drop, "{case}");
                    assert_eq!(undeclared.verdict(&legacy, "forward"), V::Accept, "{case}");
                }
            }
        }
        // Nor does it leave by the node, as a container's traffic does.
        let out = to(packet(ingress, CALLER[0], 443), "eth0", "1.1.1.1");
        assert_eq!(out.verdict(&strict, "forward"), V::Drop, "{ingress}");
    }
    // Docker's own traffic, the Instances' and the hub's between its peers pass as on a legacy node.
    for packet in [
        to(packet("docker0", "172.17.0.2", 5432), "br-ci", "172.18.0.2"),
        to(packet("br-ci", "172.18.0.2", 5432), "docker0", "172.17.0.2"),
        to(packet("br-ci", "172.18.0.2", 443), "eth0", "1.1.1.1"),
        to(packet("br-ci", "172.18.0.2", 53), "br-lan", "192.168.6.1"),
        to(
            packet("incus0", "10.253.0.7", 5432),
            "docker0",
            "172.17.0.2",
        ),
        to(packet("incus0", "10.253.0.7", 5432), "br-vpn", "10.44.0.7"),
        to(packet("br-vpn", CALLER[0], 7001), "br-vpn", "10.44.0.8"),
    ] {
        let case = format!("{} > {}", packet.ingress, packet.egress);
        assert_eq!(packet.verdict(&legacy, "forward"), V::Accept, "{case}");
        assert_eq!(packet.verdict(&strict, "forward"), V::Accept, "{case}");
    }
}

#[test]
fn strict_opens_nothing_on_ipv6_that_it_closes_on_ipv4() {
    let table = table(&strict(vec![
        exposure("web", Zone::Wan, Path::Host),
        exposure("admin-ui", Zone::Wireguard, Path::Docker),
    ]));
    // The interface each family leaves by stands for the other's.
    let pairs = [
        ("eth0", "eth2"),
        ("eth2", "eth0"),
        ("eth1", "eth1"),
        ("eth3", "eth3"),
        ("wg0", "wg0"),
        ("incus0", "incus0"),
    ];
    for (ipv4, ipv6) in pairs {
        for port in [22, 80, 443, 3128, 5432, 7001, 8080, 8443, 51820] {
            for protocol in [Protocol::Tcp, Protocol::Udp] {
                for (chain, status) in [("input", 0), ("forward", IPS_DST_NAT), ("forward", 0)] {
                    let verdict = |ingress, source: &str| {
                        let packet = Packet {
                            protocol,
                            status,
                            ..packet(ingress, source, port)
                        };
                        packet.verdict(&table, chain)
                    };
                    if verdict(ipv6, CALLER[1]) == V::Accept {
                        let same = verdict(ipv4, CALLER[0]);
                        assert_eq!(same, V::Accept, "{ipv6} {port} {protocol:?} {chain}");
                    }
                }
            }
        }
    }
}

#[test]
fn an_operators_deny_comes_before_an_exposure() {
    let mut firewall = Firewall {
        netfilter: (),
        table: "test".into(),
        rules: Vec::new(),
        policy: strict(vec![exposure("web", Zone::Wan, Path::Host)]),
        emergency: None,
        grants: Vec::new(),
    };
    let verdict = |firewall: &Firewall<()>| {
        let table = firewall.plan().unwrap().0.unwrap();
        packet("eth0", CALLER[0], 8080).verdict(&table, "input")
    };
    assert_eq!(verdict(&firewall), V::Accept);
    firewall.rules.push(crate::rules::FirewallRule {
        id: 1,
        action: crate::rules::Verdict::Deny,
        port: "8080".into(),
        protocol: crate::rules::Transport::Any,
        source: "any".into(),
    });
    assert_eq!(verdict(&firewall), V::Drop);
}

#[test]
fn strict_refuses_an_empty_admin_set_an_unknown_set_and_an_unresolvable_zone() {
    let code = |change: &dyn Fn(&mut HostPolicy, &mut Strict)| {
        let mut host = strict(vec![exposure("web", Zone::Wan, Path::Host)]);
        let mut access = host.strict.take().unwrap();
        change(&mut host, &mut access);
        host.strict = Some(access);
        render_with_policy("test", &[], &[], &host).err()
    };
    assert_eq!(code(&|_, _| {}), None);
    let admin = Some("firewall.admin_set_empty");
    assert_eq!(
        code(&|_, s| s.source_sets.get_mut("admin").unwrap().clear()),
        admin
    );
    assert_eq!(code(&|_, s| drop(s.source_sets.remove("admin"))), admin);
    assert_eq!(
        code(&|_, s| s.exposures[0].source = Source::Set("nobody".into())),
        Some("firewall.source_set_unknown")
    );

    let zone = Some("firewall.zone_unresolved");
    assert_eq!(
        code(&|_, s| {
            s.zones.wan_ipv4.clear();
            s.zones.wan_ipv6.clear();
        }),
        zone
    );
    // One family is enough, unless the exposure is for an IPv4 address.
    assert_eq!(code(&|_, s| s.zones.wan_ipv4.clear()), None);
    assert_eq!(
        code(&|_, s| {
            s.zones.wan_ipv4.clear();
            s.exposures[0].destination = Destination::Address(LAN);
        }),
        zone
    );
    // Cluster peers need the LAN too, and SSH needs WireGuard.
    assert_eq!(code(&|_, s| s.zones.cluster_lan = None), zone);
    assert_eq!(
        code(&|host, s| {
            host.cluster_lan_allows.clear();
            s.zones.cluster_lan = None;
        }),
        None
    );
    assert_eq!(code(&|host, _| host.wireguard_interface = None), zone);
    assert_eq!(
        code(&|host, s| {
            host.incus_bridge = None;
            s.exposures[0].zone = Zone::Incus;
        }),
        zone
    );

    let invalid = Some(INVALID);
    for name in ["", "Web", "a_b", "-web", &"x".repeat(64)] {
        assert_eq!(code(&|_, s| s.exposures[0].name = name.into()), invalid);
    }
    assert_eq!(
        code(&|_, s| s.exposures.push(s.exposures[0].clone())),
        invalid
    );
    assert_eq!(
        code(&|_, s| drop(s.source_sets.insert("a_b".into(), BTreeSet::new()))),
        invalid
    );
}

#[test]
fn the_live_table_must_hold_each_fixed_element_in_its_own_set() {
    let wanted = table(&strict(Vec::new()));
    let live = |change: &dyn Fn(&mut Live)| {
        let mut live = Live {
            present: true,
            comment: Some(wanted.comment.clone()),
            sets: wanted.sets.clone(),
            elements: wanted.elements.clone(),
            chains: wanted.chains.clone(),
            rules: wanted.rules.clone(),
            packets: Vec::new(),
        };
        change(&mut live);
        matches(&live, &wanted)
    };
    assert!(live(&|_| {}));
    // The kernel lists them in any order, and can list one twice.
    assert!(live(&|live| {
        live.elements.reverse();
        live.elements.push(live.elements[0].clone());
    }));
    assert!(!live(&|live| drop(live.elements.pop())));
    assert!(!live(&|live| {
        let mut more = live.elements[0].clone();
        more.1.key = vec![10, 44, 0, 99];
        live.elements.push(more);
    }));
    assert!(!live(
        &|live| live.elements[0].0 = "source_callers_ipv4".into()
    ));
    let source = |live: &mut Live| {
        let set = |set: &&mut Set| set.name == "source_admin_ipv4";
        live.sets.iter_mut().find(set).unwrap().kind = SetKind::Timed;
    };
    assert!(!live(&source));
}

#[test]
fn legacy_keeps_todays_access_and_its_identity() {
    let host = legacy();
    let table = table(&host);
    assert_eq!(table.elements, []);
    assert!(!table.sets.iter().any(|set| set.name.starts_with("source_")));
    for (packet, chain) in [
        (packet("wg0", CALLER[0], 7001), "input"),
        (packet("wg0", CALLER[1], 7001), "input"),
        (packet("eth3", CALLER[0], 22), "input"),
        (packet("eth3", CALLER[1], 443), "input"),
        (published("wg0", CALLER[0], 15432), "forward"),
        (published("eth3", CALLER[0], 443), "forward"),
        (published("eth3", "192.168.6.9", 5432), "forward"),
        (packet("eth3", "192.168.6.20", 8444), "input"),
    ] {
        let case = format!("{} {} {chain}", packet.ingress, packet.dport);
        assert_eq!(packet.verdict(&table, chain), V::Accept, "{case}");
    }
    // The policy an earlier release saved is this one, and so is its table: nothing is loaded again.
    let saved = serde_json::to_value(&host).unwrap();
    for member in ["strict", "isolates_peers"] {
        assert!(saved.get(member).is_none(), "{member}");
    }
    let read: HostPolicy = serde_json::from_value(saved).unwrap();
    assert_eq!(read, host);

    let mut member = host.clone();
    member.isolates_peers = true;
    let forwards = |host: &HostPolicy| {
        let table = render_with_policy("test", &[], &[], host).unwrap();
        let mut peer = packet("wg0", CALLER[0], 7001);
        peer.egress = "wg0";
        peer.verdict(&table, "forward")
    };
    assert_eq!((forwards(&host), forwards(&member)), (V::Accept, V::Drop));
    assert_ne!(
        hash_with_policy(&[], &[], &host),
        hash_with_policy(&[], &[], &member)
    );
}

#[test]
fn the_floor_of_a_strict_node_stays_out_of_the_operators_rules() {
    let rules = [crate::rules::FirewallRule {
        id: 7,
        action: crate::rules::Verdict::Allow,
        port: "9000".into(),
        protocol: crate::rules::Transport::Tcp,
        source: "any".into(),
    }];
    let live = |policy: HostPolicy| -> Vec<_> {
        let (input, forward) = crate::rules::table_rules(&rules);
        let table = render_with_policy("test", &input, &forward, &policy).unwrap();
        let read = table.rules.iter();
        read.filter_map(|rule| describe(&rule.chain, &rule.comment, &rule.exprs))
            .collect()
    };
    let exposures: Vec<_> = ZONES
        .into_iter()
        .zip(["wireguard", "incus", "lan", "wan"])
        .flat_map(|((zone, _), name)| {
            PATHS.map(|(path, chain, _)| exposure(&format!("{name}-{chain}"), zone, path))
        })
        .collect();
    let listed = live(strict(exposures));
    assert_eq!(listed, live(legacy()));
    assert_eq!(listed.len(), 1);
}

#[test]
fn a_strict_node_opens_no_port_to_everyone_for_an_operator() {
    let (legacy, strict) = (legacy(), strict(Vec::new()));
    let open = |host: &HostPolicy, port, protocol| host.opens_to_any(port, &[protocol]);
    assert!(open(&legacy, "443", Protocol::Tcp) && !open(&strict, "443", Protocol::Tcp));
    let mut plain = strict.clone();
    plain.incus_bridge = None;
    assert!(!open(&plain, "22", Protocol::Tcp));
    assert!(open(&strict, "51820", Protocol::Udp));
}

#[test]
fn a_strict_table_formats_without_unknown_expressions() {
    let exact = |name, zone, path| Exposure {
        source: Source::Set("callers".into()),
        destination: Destination::Address(LAN),
        ..exposure(name, zone, path)
    };
    let text = crate::format::ruleset(&table(&strict(vec![
        exact("api", Zone::Wireguard, Path::Host),
        exact("database", Zone::ClusterLan, Path::Docker),
        exposure("web", Zone::Wan, Path::Host),
    ])));
    for raw in ["Meta {", "Cmp {", "Payload {", "Ct {", "Lookup {"] {
        assert!(!text.contains(raw), "{text}");
    }
    for line in [
        "\tset source_admin_ipv4 {\n\t\ttype ipv4_addr\n\t\telements = { 10.44.0.2 }\n\t}",
        "\tset source_callers_ipv6 {\n\t\ttype ipv6_addr\n\t\telements = { 2001:db8::7 }\n\t}",
        "\tset emergency_ssh {\n\t\ttype inet_service\n\t\tflags timeout\n\t}",
        "iifname \"wg0\" ip saddr @source_admin_ipv4 tcp dport 22 counter accept comment \"floor:ssh\"",
        "iifname \"wg0\" ip saddr @source_callers_ipv4 ip daddr 192.168.6.10 tcp dport 8080 counter accept comment \"floor:expose-api\"",
        "iifname \"eth1\" oifname \"docker0\" ct status dnat ct protocol tcp ct original proto-dst 8080 ct original ip saddr @source_callers_ipv4 ct original ip daddr 192.168.6.10 counter accept comment \"floor:expose-database\"",
        "iifname \"eth2\" meta nfproto ipv6 tcp dport 8080 counter accept comment \"floor:expose-web\"",
        "iifname \"eth1\" ip saddr 192.168.6.20 ip daddr 192.168.6.10 tcp dport 8444 counter accept comment \"floor:cluster-lan\"",
    ] {
        assert!(text.contains(line), "missing {line}\nin {text}");
    }
}
