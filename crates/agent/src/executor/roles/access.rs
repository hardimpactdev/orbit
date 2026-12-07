//! What an Instance container may reach on its own node, as Orbit's container ACLs decide it.
//!
//! The node's servers for Instances listen on the node's addresses: PostgreSQL on its port (`database:server:create`)
//! and Reverb's Instance listener on [`INSTANCE_REVERB_PORT`] (`websocket.registry_apply`). Every container NIC carries
//! two network ACLs, with default `reject` both ways:
//!
//! - the guard ACL [`guard_acl`], in the default profile: egress to everything except those ports on the node's own
//!   addresses, and ingress from the node over the bridge (Caddy and the agent).
//! - the Instance's own ACL [`instance_acl`], on its NIC from its create ([`instance_nic`]): egress to each attached
//!   server's address and port (Orbit's `incus.acl.ensure` on `instance:database:add` and `instance:websocket:add`),
//!   nothing while none is attached. A copy of another Instance's seed gets its own, never its source's.
//!
//! Incus applies a `reject` rule before an `allow` rule, so the guard is a set of `allow` rules around the guarded
//! endpoints rather than a `reject` of them; the Instance's own `allow` rule then opens one endpoint. Incus matches the
//! rules before Docker's port forwarding rewrites the destination.

use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;

use serde_json::{Value, json};

use super::Settings;

/// The port of Reverb's listener for Instances (Orbit's `WebSocketFootprint::InstancePort`).
pub const INSTANCE_REVERB_PORT: u16 = 8443;

/// The ACL every container NIC carries: the guard around the node's servers.
pub fn guard_acl(s: &Settings) -> String {
    format!("{}-instances", s.prefix)
}

/// The ACL of one Instance container: the servers it attached.
pub fn instance_acl(s: &Settings, instance_id: u64) -> String {
    format!("{}-instance-{instance_id}", s.prefix)
}

/// The NIC of every container of one Instance: the guard and the Instance's own ACL ([`nic`]).
pub fn instance_nic(s: &Settings, instance_id: u64) -> BTreeMap<String, String> {
    let acls = format!("{},{}", guard_acl(s), instance_acl(s, instance_id));
    nic(&super::instances::bridge(s), &acls)
}

/// The ports the guard closes on the node's addresses: default PostgreSQL, MySQL, Valkey and Reverb Instance listener ports.
pub fn guarded_ports(s: &Settings) -> BTreeSet<u16> {
    BTreeSet::from([s.postgres_port, 3306, 6379, INSTANCE_REVERB_PORT])
}

/// A container NIC on `bridge` with `acls`, isolated from the bridge's other ports, rejecting what no rule allows.
pub fn nic(bridge: &str, acls: &str) -> BTreeMap<String, String> {
    [
        ("type", "nic"),
        ("name", "eth0"),
        ("network", bridge),
        ("security.port_isolation", "true"),
        ("security.acls", acls),
        ("security.acls.default.egress.action", "reject"),
        ("security.acls.default.ingress.action", "reject"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect()
}

/// The ranges of `min..=max` outside `taken`, in Incus's `a-b` form (a single value stands alone).
fn outside(taken: &BTreeSet<u32>, min: u32, max: u32, show: impl Fn(u32) -> String) -> String {
    let mut ranges = Vec::new();
    let mut start = u64::from(min);
    for &t in taken.iter().filter(|t| (min..=max).contains(*t)) {
        if u64::from(t) > start {
            ranges.push((start, u64::from(t) - 1));
        }
        start = u64::from(t) + 1;
    }
    if start <= u64::from(max) {
        ranges.push((start, u64::from(max)));
    }
    // Every bound lies in `min..=max`, so it fits a u32.
    let show = |n: u64| show(u32::try_from(n).expect("a bound inside min..=max"));
    ranges
        .into_iter()
        .map(|(a, b)| {
            if a == b {
                show(a)
            } else {
                format!("{}-{}", show(a), show(b))
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn rule(description: &str, fields: &[(&str, &str)]) -> Value {
    let mut rule = json!({"action": "allow", "state": "enabled", "description": description});
    for (k, v) in fields {
        rule[*k] = json!(v);
    }
    rule
}

/// The guard ACL's rules: egress anywhere except the guarded ports on `addresses`, ingress from `gateway` only.
pub fn guard_rules(
    addresses: &BTreeSet<Ipv4Addr>,
    ports: &BTreeSet<u16>,
    gateway: Ipv4Addr,
) -> (Vec<Value>, Vec<Value>) {
    let taken: BTreeSet<u32> = addresses.iter().map(|a| u32::from(*a)).collect();
    let others = outside(&taken, 0, u32::MAX, |n| Ipv4Addr::from(n).to_string());
    let node = addresses
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let ports: BTreeSet<u32> = ports.iter().map(|p| u32::from(*p)).collect();
    let open_ports = outside(&ports, 1, 65_535, |n| n.to_string());
    let egress = vec![
        rule("Orbit: anywhere but the node", &[("destination", &others)]),
        rule("Orbit: IPv6", &[("destination", "::/0")]),
        rule(
            "Orbit: the node, but not its servers for Instances",
            &[
                ("destination", &node),
                ("protocol", "tcp"),
                ("destination_port", &open_ports),
            ],
        ),
        rule(
            "Orbit: the node over UDP",
            &[("destination", &node), ("protocol", "udp")],
        ),
        rule(
            "Orbit: the node over ICMP",
            &[("destination", &node), ("protocol", "icmp4")],
        ),
    ];
    let ingress = vec![rule(
        "Orbit: the node over the bridge",
        &[("source", &gateway.to_string())],
    )];
    (egress, ingress)
}

/// One server an Instance attached: its address and port.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Endpoint {
    pub address: Ipv4Addr,
    pub port: u16,
}

/// The Instance ACL's egress rules: one per attached server.
pub fn instance_rules(endpoints: &BTreeSet<Endpoint>) -> Vec<Value> {
    endpoints
        .iter()
        .map(|e| {
            rule(
                "Orbit: an attached server",
                &[
                    ("destination", &e.address.to_string()),
                    ("protocol", "tcp"),
                    ("destination_port", &e.port.to_string()),
                ],
            )
        })
        .collect()
}

/// A host name: lowercase labels of letters, digits and inner hyphens, joined by dots.
pub fn valid_hostname(name: &str) -> bool {
    (1..=253).contains(&name.len())
        && name.split('.').all(|l| {
            (1..=63).contains(&l.len())
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

/// The node's own global IPv4 addresses (`ip -4 -o addr show scope global`).
pub fn node_addresses() -> Result<BTreeSet<Ipv4Addr>, String> {
    let out = std::process::Command::new("ip")
        .args(["-4", "-o", "addr", "show", "scope", "global"])
        .output()
        .map_err(|e| format!("ip: {e}"))?;
    if !out.status.success() {
        return Err(format!("ip exited with {}", out.status));
    }
    Ok(parse_addresses(&String::from_utf8_lossy(&out.stdout)))
}

fn parse_addresses(listing: &str) -> BTreeSet<Ipv4Addr> {
    listing
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            words.find(|w| *w == "inet")?;
            words.next()?.split('/').next()?.parse().ok()
        })
        .collect()
}

/// Ensures the guard ACL `name` for the node's current addresses. `gateway` is the bridge's address, one of them.
pub fn guard_ensure(name: &str, ports: &BTreeSet<u16>, gateway: Ipv4Addr) -> Result<u32, String> {
    let mut addresses = node_addresses()?;
    addresses.insert(gateway);
    let (egress, ingress) = guard_rules(&addresses, ports, gateway);
    orbit_incus::acl_ensure(&json!({
        "project": "default", "name": name, "state": "present", "timeout_ms": 60_000,
        "description": "Orbit: Instance containers reach the node's servers only through their own ACL",
        "egress": egress, "ingress": ingress,
    }))
    .map_err(|f| format!("{}: {}", f.code, f.detail))
}

/// The Instance bridge's address on this node, when the node has the bridge.
pub fn bridge_gateway(s: &Settings) -> Result<Option<Ipv4Addr>, String> {
    bridge_gateway_for(&super::instances::bridge(s))
}

/// The IPv4 gateway address of `bridge` on this node, or `None` when Incus is absent or the bridge does not exist.
pub fn bridge_gateway_for(bridge: &str) -> Result<Option<Ipv4Addr>, String> {
    if !std::path::Path::new(orbit_incus::DEFAULT_SOCKET).exists() {
        return Ok(None);
    }
    let incus = |f: orbit_incus::Failure| format!("{}: {}", f.code, f.detail);
    let node = orbit_incus::Inner::node(None).map_err(incus)?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let Some(cidr) = node.network_address(bridge, deadline).map_err(incus)? else {
        return Ok(None);
    };
    cidr.split('/')
        .next()
        .and_then(|a| a.parse().ok())
        .map(Some)
        .ok_or_else(|| format!("the bridge address {cidr} is not IPv4"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ips(list: &[&str]) -> BTreeSet<Ipv4Addr> {
        list.iter().map(|a| a.parse().unwrap()).collect()
    }

    #[test]
    fn the_guard_allows_everything_but_the_servers_on_the_node() {
        let (egress, ingress) = guard_rules(
            &ips(&["10.253.0.1", "10.254.45.108"]),
            &BTreeSet::from([5432, 8443]),
            "10.253.0.1".parse().unwrap(),
        );
        assert_eq!(
            egress[0]["destination"],
            "0.0.0.0-10.253.0.0,10.253.0.2-10.254.45.107,10.254.45.109-255.255.255.255"
        );
        assert_eq!(egress[2]["destination"], "10.253.0.1,10.254.45.108");
        assert_eq!(egress[2]["destination_port"], "1-5431,5433-8442,8444-65535");
        assert_eq!(egress[2]["protocol"], "tcp");
        assert!(egress.iter().all(|r| r["action"] == "allow"));
        assert_eq!(
            ingress,
            vec![json!({"action": "allow", "state": "enabled",
            "description": "Orbit: the node over the bridge", "source": "10.253.0.1"})]
        );
    }

    #[test]
    fn ranges_leave_out_the_ends_they_touch() {
        let show = |n: u32| n.to_string();
        assert_eq!(
            outside(&BTreeSet::from([1, 65_535]), 1, 65_535, show),
            "2-65534"
        );
        assert_eq!(outside(&BTreeSet::from([3]), 1, 5, show), "1-2,4-5");
        assert_eq!(outside(&BTreeSet::from([4]), 1, 5, show), "1-3,5");
        assert_eq!(outside(&BTreeSet::new(), 1, 5, show), "1-5");
        let ip = |n: u32| Ipv4Addr::from(n).to_string();
        assert_eq!(
            outside(&BTreeSet::from([0, u32::MAX]), 0, u32::MAX, ip),
            "0.0.0.1-255.255.255.254"
        );
    }

    #[test]
    fn an_instance_opens_exactly_its_servers() {
        let endpoints = BTreeSet::from([
            Endpoint {
                address: "10.253.0.1".parse().unwrap(),
                port: 5432,
            },
            Endpoint {
                address: "10.0.0.7".parse().unwrap(),
                port: 8443,
            },
        ]);
        let rules = instance_rules(&endpoints);
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0]["destination"], "10.0.0.7");
        assert_eq!(rules[0]["destination_port"], "8443");
        assert_eq!(rules[1]["destination"], "10.253.0.1");
        assert_eq!(rules[1]["protocol"], "tcp");
    }

    #[test]
    fn the_nic_rejects_what_no_rule_allows() {
        let n = nic("orbitinst0", "orbit-instances,orbit-instance-3");
        assert_eq!(n["security.acls"], "orbit-instances,orbit-instance-3");
        assert_eq!(n["security.acls.default.egress.action"], "reject");
        assert_eq!(n["security.acls.default.ingress.action"], "reject");
        assert_eq!(n["security.port_isolation"], "true");
    }

    #[test]
    fn node_addresses_come_from_ip() {
        let listing = "2: eth0    inet 10.254.45.108/24 metric 100 brd 10.254.45.255 scope global dynamic eth0\\       valid_lft 3000sec\n\
                       4: orbitinst0    inet 10.253.0.1/24 scope global orbitinst0\\       valid_lft forever\n";
        assert_eq!(
            parse_addresses(listing),
            ips(&["10.253.0.1", "10.254.45.108"])
        );
    }
}
