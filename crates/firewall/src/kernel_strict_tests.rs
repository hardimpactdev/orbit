//! Strict access in a real kernel, inside a network namespace of its own: a `peer` behind `wg0`, a machine `outside`
//! behind the default route of `eth9`, an `instance` behind `incus0`, and a `container` behind `docker0` whose port 5432
//! Docker publishes as 15432 and 15433.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::num::NonZeroU16;
use std::time::Duration;

use orbit_proto::firewall::exposure::{Destination, Exposure, Path, Protocol, Source, Zone};

use super::observe_tests::{Namespace, run};
use super::*;
use crate::policy::exposure::Strict;
use crate::policy::{HostPolicy, ServicePort};
use crate::store::Firewall;
use crate::{netread, policy, rules};

const LAN: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);

fn exposure(name: &str, zone: Zone, source: Source, port: u16, path: Path) -> Exposure {
    Exposure {
        name: name.into(),
        zone,
        source,
        destination: Destination::Any,
        port: NonZeroU16::new(port).unwrap(),
        protocol: Protocol::Tcp,
        path,
    }
}

fn reaches(from: &Namespace, to: &str) -> bool {
    let to: SocketAddr = to.parse().unwrap();
    from.enter(|| TcpStream::connect_timeout(&to, Duration::from_millis(300)).is_ok())
}

/// Checks each address from `from`, and names the one that is not as expected.
fn assert_reaches(from: &Namespace, expected: &[(&str, bool)]) {
    for (to, open) in expected {
        assert_eq!(reaches(from, to), *open, "{to}");
    }
}

#[test]
#[ignore = "requires root, ip and nft, and makes disposable network namespaces"]
fn a_strict_table_closes_wireguard_except_for_what_is_declared() {
    closes_wireguard("wg0");
}

#[test]
#[ignore = "requires root, ip and nft, and makes disposable network namespaces"]
fn a_strict_table_closes_a_wireguard_interface_named_like_a_docker_bridge() {
    closes_wireguard("br-vpn");
}

fn closes_wireguard(wireguard: &str) {
    // SAFETY: unshare takes only flags and changes the calling test thread's namespace.
    let rc = unsafe { libc::unshare(libc::CLONE_NEWNET) };
    assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
    let [peer, outside, instance, container] = [(); 4].map(|()| Namespace::new());
    peer.link(wireguard, "10.44.0.1/24", "10.44.0.2/24");
    outside.link("eth9", "192.0.2.1/24", "192.0.2.2/24");
    instance.link("incus0", "10.253.0.1/24", "10.253.0.2/24");
    container.link("docker0", "172.17.0.1/16", "172.17.0.2/16");
    run("ip", &["route", "add", "default", "via", "192.0.2.2"]);
    let ipv6 = |address: &str, device| {
        run("ip", &["address", "add", address, "dev", device, "nodad"]);
    };
    ipv6("2001:db8::1/64", "eth9");
    outside.enter(|| ipv6("2001:db8::2/64", "eth0"));
    run("ip", &["route", "add", "default", "via", "2001:db8::2"]);
    std::fs::write("/proc/sys/net/ipv4/ip_forward", "1").unwrap();
    run(
        "nft",
        &[
            "add table ip nat; add chain ip nat pre { type nat hook prerouting priority -100; }; \
           add rule ip nat pre tcp dport { 15432, 15433 } dnat to 172.17.0.2:5432",
        ],
    );
    let _published = container.enter(|| TcpListener::bind("172.17.0.2:5432").unwrap());
    let _listeners =
        [22, 443, 7001, 7002, 8443].map(|port| TcpListener::bind(("::", port)).unwrap());

    let mut policy = HostPolicy::enforce();
    policy.wireguard_interface = Some(wireguard.into());
    policy.incus_bridge = Some("incus0".into());
    policy.bridge_input_ports = vec![443, 8443];
    policy.role_ports.push(ServicePort {
        label: "https".into(),
        protocol: policy::Protocol::Tcp,
        port: 443,
    });
    let mut firewall = Firewall {
        netfilter: NodeNetfilter,
        table: "test_firewall".into(),
        // An operator's allow that covers SSH among other ports.
        rules: vec![rules::FirewallRule {
            id: 1,
            action: rules::Verdict::Allow,
            port: "20:30".into(),
            protocol: rules::Transport::Tcp,
            source: "any".into(),
        }],
        policy,
        emergency: None,
        grants: Ok(Vec::new()),
    };
    assert!(firewall.sync().unwrap());
    let everything = [
        ("10.44.0.1:22", true),
        ("10.44.0.1:7001", true),
        ("10.44.0.1:7002", true),
        ("10.44.0.1:15432", true),
        ("10.44.0.1:15433", true),
    ];
    assert_reaches(&peer, &everything);
    // The Instance visits its own node's Caddy, at the bridge and at the node's WireGuard address.
    let caddy = [
        ("10.253.0.1:443", true),
        ("10.253.0.1:8443", true),
        ("10.44.0.1:443", true),
    ];
    assert_reaches(&instance, &caddy);

    let zones = netread::zones(Some(LAN)).unwrap();
    assert_eq!(zones.cluster_lan.as_deref(), Some("eth9"));
    let wan = BTreeSet::from(["eth9".to_owned()]);
    assert_eq!((&zones.wan_ipv4, &zones.wan_ipv6), (&wan, &wan));
    let callers = || Source::Set("callers".into());
    let member = |ip: [u8; 4]| BTreeSet::from([ip.into()]);
    firewall.policy.strict = Some(Strict {
        lan_address: Some(LAN),
        source_sets: BTreeMap::from([
            ("admin".into(), member([10, 44, 0, 9])),
            ("callers".into(), member([10, 44, 0, 2])),
        ]),
        exposures: vec![
            exposure("api", Zone::Wireguard, callers(), 7002, Path::Host),
            exposure("database", Zone::Wireguard, callers(), 15433, Path::Docker),
            exposure("web", Zone::Wan, Source::Any, 443, Path::Host),
        ],
        zones,
    });
    assert!(firewall.sync().unwrap());
    assert!(!firewall.sync().unwrap(), "it reads back as it was loaded");
    let declared = [
        ("10.44.0.1:22", false),
        ("10.44.0.1:443", false),
        ("10.44.0.1:7001", false),
        ("10.44.0.1:7002", true),
        ("10.44.0.1:15432", false),
        ("10.44.0.1:15433", true),
    ];
    assert_reaches(&peer, &declared);
    assert_reaches(&instance, &caddy);
    assert_reaches(
        &instance,
        &[("10.253.0.1:22", false), ("10.44.0.1:7002", false)],
    );
    assert_reaches(
        &outside,
        &[
            ("192.0.2.1:443", true),
            ("[2001:db8::1]:443", true),
            ("192.0.2.1:22", false),
            ("[2001:db8::1]:22", false),
            ("192.0.2.1:7002", false),
            ("192.0.2.1:15433", false),
        ],
    );

    // Someone lets the peer in as an administrator. The next check sees the element and takes it out.
    let element = "add element inet test_firewall source_admin_ipv4 { 10.44.0.2 }";
    run("nft", &[element]);
    assert!(reaches(&peer, "10.44.0.1:22"));
    let observed = firewall.observe().unwrap();
    assert!(!observed.in_sync && !observed.emergency, "{observed:?}");
    assert!(firewall.sync().unwrap());
    assert_reaches(&peer, &declared);

    let listed = std::process::Command::new("nft")
        .args(["list", "table", "inet", "test_firewall"])
        .output()
        .unwrap();
    let listed = String::from_utf8(listed.stdout).unwrap();
    for line in [
        "elements = { 10.44.0.9 }",
        "ip saddr @source_callers_ipv4 tcp dport 7002",
        "ct original ip saddr @source_callers_ipv4",
    ] {
        assert!(listed.contains(line), "missing {line} in {listed}");
    }
}
