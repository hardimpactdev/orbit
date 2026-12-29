//! What an Instance container may reach on its own node and beyond, as Orbit's container NIC ACLs
//! decide it (`InstanceHostIntent::NicFilters` and `instance-host.yml`).
//!
//! Every container NIC carries `security.port_isolation=true`, `security.ipv4_filtering=true`,
//! `security.mac_filtering=true`, and two network ACLs with default `reject` both ways:
//!
//! - the guard ACL [`guard_acl`] of the container's flavor, in its project's default profile: egress ONLY to the node's bridge gateway
//!   on the explicit bridge service ports (the `orbit-proxy` egress proxy on port 3128, and on `app-dev`
//!   the services door), on `app-dev` to exactly the SMTP listener its mail goes to ([`mailpit::Files::open`]: the
//!   fleet Mailpit's WireGuard address), and ingress ONLY from the node over the bridge (Caddy and the agent).
//!   Containers get no raw internet, no LAN, nothing else over WireGuard, and no direct access to the node's
//!   PostgreSQL or Reverb servers.
//! - the Instance's own ACL [`instance_acl`], on its NIC from its create ([`instance_nic`]): egress
//!   to each attached server's address and port (Orbit's `incus.acl.ensure` on
//!   `instance:database:add` and `instance:websocket:add`), nothing while none is attached. A copy of
//!   another Instance's seed gets its own, never its source's.
//!
//! TODO: Enforce the direct Hub block after accounting for Conn Server's thread filings
//! (`thread_filings.rs`), peer discovery, held sessions and operation reads (`orbit_link.rs`),
//! and annotations in containers without a credential. Host Conn Servers still need direct access.

use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;

use orbit_incus::{AclRequest, AclRule};
use orbit_proto::MailTarget;

use super::{Settings, egress, mailpit, runtime::Flavor};

/// The port of Reverb's listener for Instances (Orbit's `WebSocketFootprint::InstancePort`).
pub const INSTANCE_REVERB_PORT: u16 = 8443;

/// The ACL every container NIC of `flavor` carries: the proxy boundary on the Instance bridge. Each flavor has its own:
/// on a node with both app roles, one shared ACL would open the services door to production, or close it to
/// development, by whichever role converged last.
pub fn guard_acl(prefix: &str, flavor: Flavor) -> String {
    match flavor {
        Flavor::Development => format!("{prefix}-instances"),
        Flavor::Production => format!("{prefix}-releases"),
    }
}

/// The ACL of one Instance container: the servers it attached.
pub fn instance_acl(s: &Settings, instance_id: u64) -> String {
    format!("{}-instance-{instance_id}", s.prefix)
}

/// The NIC of every container of one Instance: its flavor's guard and the Instance's own ACL ([`nic`]).
pub fn instance_nic(s: &Settings, flavor: Flavor, instance_id: u64) -> BTreeMap<String, String> {
    let acls = format!(
        "{},{}",
        guard_acl(&s.prefix, flavor),
        instance_acl(s, instance_id)
    );
    nic(&super::instances::bridge(s), &acls)
}

/// The TCP ports on the Instance bridge's gateway address that every container of `flavor` may
/// reach: the egress proxy on 3128, plus the services door for development Instances.
pub fn bridge_ports(flavor: Flavor) -> BTreeSet<u16> {
    let mut ports = BTreeSet::from([egress::PORT]);
    if flavor == Flavor::Development {
        ports.insert(orbit_ai_forwarder::PORT);
    }
    ports
}

/// What decides the mail listeners containers of `flavor` may reach: none for production, which never gets development
/// mail.
pub fn mail_files(s: &Settings, flavor: Flavor) -> Option<mailpit::Files> {
    (flavor == Flavor::Development).then(|| mailpit::Files::of(s))
}

/// A container NIC on `bridge` with `acls`, isolated from the bridge's other ports, filtered to
/// its own IPv4 and MAC address (`InstanceHostIntent::NicFilters`), rejecting what no rule allows.
pub fn nic(bridge: &str, acls: &str) -> BTreeMap<String, String> {
    [
        ("type", "nic"),
        ("name", "eth0"),
        ("network", bridge),
        ("security.port_isolation", "true"),
        ("security.ipv4_filtering", "true"),
        ("security.mac_filtering", "true"),
        ("security.acls", acls),
        ("security.acls.default.egress.action", "reject"),
        ("security.acls.default.ingress.action", "reject"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect()
}

fn allow(description: &str) -> AclRule {
    AclRule {
        action: "allow".into(),
        state: "enabled".into(),
        description: description.into(),
        ..AclRule::default()
    }
}

fn allow_tcp(description: &str, destination: &str, port: u16) -> AclRule {
    AclRule {
        destination: destination.into(),
        protocol: "tcp".into(),
        destination_port: port.to_string(),
        ..allow(description)
    }
}

/// The guard ACL's rules: egress ONLY to `bridge_ports` on `gateway/32` and to each of `mail`, ingress ONLY from
/// `gateway/32`. Everything else is rejected by the NIC's default reject policy.
pub fn guard_rules(
    gateway: Ipv4Addr,
    bridge_ports: &BTreeSet<u16>,
    mail: &[MailTarget],
) -> (Vec<AclRule>, Vec<AclRule>) {
    let gw = format!("{gateway}/32");
    // A node's own Mailpit listens on the bridge, like the other bridge services.
    let (own, fleet): (Vec<&MailTarget>, Vec<&MailTarget>) =
        mail.iter().partition(|m| m.address == gateway);
    let mut ports = bridge_ports.clone();
    ports.extend(own.iter().map(|m| m.port));
    let egress = ports
        .iter()
        .map(|port| {
            let desc = if *port == egress::PORT {
                "Orbit: the node's egress proxy"
            } else {
                "Orbit: a bridge service on the node"
            };
            allow_tcp(desc, &gw, *port)
        })
        .chain(fleet.iter().map(|m| {
            allow_tcp(
                "Orbit: the fleet's development mail",
                &format!("{}/32", m.address),
                m.port,
            )
        }))
        .collect();
    let ingress = vec![AclRule {
        source: gw,
        ..allow("Orbit: the node over the bridge")
    }];
    (egress, ingress)
}

/// One server an Instance attached: its address and port.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Deserialize)]
pub struct Endpoint {
    pub address: Ipv4Addr,
    pub port: u16,
}

/// The Instance ACL's egress rules: one per attached server.
pub fn instance_rules(endpoints: &BTreeSet<Endpoint>) -> Vec<AclRule> {
    endpoints
        .iter()
        .map(|e| allow_tcp("Orbit: an attached server", &e.address.to_string(), e.port))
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

/// Ensures the guard ACL for containers of `flavor` on the bridge at `gateway`.
pub fn guard_converge(s: &Settings, flavor: Flavor, gateway: Ipv4Addr) -> Result<u32, String> {
    let mail = mail_files(s, flavor);
    guard_ensure(
        &guard_acl(&s.prefix, flavor),
        &bridge_ports(flavor),
        mail.as_ref(),
        gateway,
    )
}

/// Ensures the guard ACL `name` for `gateway`, `bridge_ports` and the mail listeners `mail` opens now.
pub fn guard_ensure(
    name: &str,
    bridge_ports: &BTreeSet<u16>,
    mail: Option<&mailpit::Files>,
    gateway: Ipv4Addr,
) -> Result<u32, String> {
    let mail = mail.map(mailpit::Files::open).unwrap_or_default();
    let (egress, ingress) = guard_rules(gateway, bridge_ports, &mail);
    orbit_incus::acl_ensure(&AclRequest {
        project: "default".into(),
        name: name.into(),
        timeout_ms: 60_000,
        description: "Orbit: Instance proxy boundary".into(),
        egress,
        ingress,
        ..AclRequest::default()
    })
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
    use crate::executor::roles::tests::settings;

    #[test]
    fn the_guard_allows_only_the_bridge_proxy_and_services() {
        let (egress, ingress) = guard_rules(
            "10.253.2.1".parse().unwrap(),
            &BTreeSet::from([1125, 3128]),
            &[],
        );
        assert_eq!(egress.len(), 2);
        assert_eq!(egress[0].destination, "10.253.2.1/32");
        assert_eq!(egress[0].destination_port, "1125");
        assert_eq!(egress[0].protocol, "tcp");
        assert_eq!(egress[1].destination, "10.253.2.1/32");
        assert_eq!(egress[1].destination_port, "3128");
        assert_eq!(egress[1].protocol, "tcp");
        assert!(egress.iter().all(|r| r.action == "allow"));
        assert_eq!(
            ingress,
            vec![AclRule {
                action: "allow".into(),
                state: "enabled".into(),
                description: "Orbit: the node over the bridge".into(),
                source: "10.253.2.1/32".into(),
                ..AclRule::default()
            }]
        );
        // No destination_port restriction on ingress: Caddy on the bridge gateway reaches FrankenPHP (8080), which
        // proxies the dev server on the container's loopback itself.
        assert!(ingress[0].destination_port.is_empty());
    }

    #[test]
    fn services_route_bridge_port_open_with_model_forwarding_off() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = settings("orbit-alt");
        s.state = dir.path().to_str().unwrap().into();
        assert!(!super::super::ai_forwarder::enabled(&s));
        let gateway = Ipv4Addr::new(10, 253, 2, 1);
        let (egress, _) = guard_rules(gateway, &bridge_ports(Flavor::Development), &[]);
        assert!(egress.iter().any(|rule| rule.destination == "10.253.2.1/32"
            && rule.destination_port == "8319"
            && rule.protocol == "tcp"
            && rule.action == "allow"));
        assert_eq!(
            bridge_ports(Flavor::Development),
            BTreeSet::from([3128, orbit_ai_forwarder::PORT])
        );
        super::super::ai_forwarder::save(&s, super::super::ai_forwarder::Activation::Enabled)
            .unwrap();
        assert_eq!(
            bridge_ports(Flavor::Development),
            BTreeSet::from([3128, orbit_ai_forwarder::PORT])
        );
        assert_eq!(bridge_ports(Flavor::Production), BTreeSet::from([3128]));
    }

    /// Devices use the services door the guard already opens. No rule names a Mac, its device relay or the Hub.
    #[test]
    fn devices_wiring_opens_no_wireguard_route_to_a_mac() {
        let bridge = Ipv4Addr::new(10, 253, 2, 1);
        let (egress, _) = guard_rules(bridge, &bridge_ports(Flavor::Development), &[]);
        let opened: BTreeSet<_> = egress
            .iter()
            .map(|rule| (rule.destination.as_str(), rule.destination_port.as_str()))
            .collect();
        assert_eq!(
            opened,
            BTreeSet::from([("10.253.2.1/32", "3128"), ("10.253.2.1/32", "8319")])
        );
        assert!(instance_rules(&BTreeSet::new()).is_empty());
        let nic = nic("orbitinst0", "orbit-instances,orbit-instance-3");
        assert_eq!(nic["security.acls.default.egress.action"], "reject");
        assert!(!bridge_ports(Flavor::Development).contains(&orbit_proto::device_relay::PORT));
    }

    #[test]
    fn the_development_guard_opens_exactly_the_mail_listener_in_use() {
        use mailpit::tests::{own_mailpit, target};
        let dir = tempfile::tempdir().unwrap();
        let files = mailpit::Files::in_folder(dir.path());
        let gateway = Ipv4Addr::new(10, 253, 2, 1);
        let ports = bridge_ports(Flavor::Development);
        let rules = |files: &mailpit::Files| -> Vec<(String, String)> {
            guard_rules(gateway, &ports, &files.open())
                .0
                .into_iter()
                .map(|r| (r.destination, r.destination_port))
                .collect()
        };
        let base = [("10.253.2.1/32", "3128"), ("10.253.2.1/32", "8319")]
            .map(|(a, p)| (a.to_owned(), p.to_owned()));
        assert_eq!(rules(&files), base, "no Mailpit to reach");

        // Before the switch: the node's own Mailpit on the bridge, as the guard always opened it.
        own_mailpit(dir.path(), "10.253.2.1:1125");
        assert_eq!(
            rules(&files)[0],
            ("10.253.2.1/32".to_owned(), "1125".to_owned())
        );
        assert_eq!(rules(&files)[1..], base);

        // Switched: exactly the holder's SMTP listener over WireGuard.
        std::fs::remove_file(dir.path().join("mailpit.env")).unwrap();
        files
            .store(mailpit::tests::settled(target("10.44.0.17", 1025)))
            .unwrap();
        assert_eq!(rules(&files)[..2], base);
        assert_eq!(
            rules(&files)[2..],
            [("10.44.0.17/32".to_owned(), "1025".to_owned())]
        );
    }

    #[test]
    fn the_production_guard_never_opens_development_mail() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = settings("orbit");
        s.state = dir.path().to_str().unwrap().into();
        mailpit::Files::of(&s)
            .store(mailpit::tests::settled(mailpit::tests::target(
                "10.44.0.17",
                1025,
            )))
            .unwrap();
        assert!(mail_files(&s, Flavor::Development).is_some());
        assert_eq!(mail_files(&s, Flavor::Production), None);
        let (egress, _) = guard_rules(
            Ipv4Addr::new(10, 253, 2, 1),
            &bridge_ports(Flavor::Production),
            &mail_files(&s, Flavor::Production)
                .map(|f| f.open())
                .unwrap_or_default(),
        );
        assert_eq!(egress.len(), 1);
        assert_eq!(egress[0].destination_port, "3128");
    }

    /// A node with both app roles converges them in either order, and the roles' other steps (a mail switch, an attached
    /// server) write a guard on their own. No order opens the services door to production or closes it to development.
    #[test]
    fn co_located_flavors_keep_their_own_guard_in_every_order() {
        let s = settings("orbit");
        let bridge = Ipv4Addr::new(10, 253, 2, 1);
        let (dev, prod) = (Flavor::Development, Flavor::Production);
        for order in [[dev, prod], [prod, dev]] {
            let mut acls = BTreeMap::new();
            let mut converge = |flavor| {
                let rules = guard_rules(bridge, &bridge_ports(flavor), &[]).0;
                let before = acls.insert(guard_acl(&s.prefix, flavor), rules.clone());
                before != Some(rules)
            };
            assert_eq!(order.map(&mut converge), [true, true]);
            assert_eq!(order.map(&mut converge), [false, false], "no drift");
            let opens = |flavor| {
                let nic = instance_nic(&s, flavor, 7);
                let guard = nic["security.acls"].split(',').next().unwrap().to_owned();
                acls[&guard]
                    .iter()
                    .any(|rule| rule.destination_port == orbit_ai_forwarder::PORT.to_string())
            };
            assert!(opens(dev));
            assert!(!opens(prod));
        }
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
        assert_eq!(rules[0].destination, "10.0.0.7");
        assert_eq!(rules[0].destination_port, "8443");
        assert_eq!(rules[1].destination, "10.253.0.1");
        assert_eq!(rules[1].protocol, "tcp");
    }

    #[test]
    fn the_nic_carries_orbit_filters_and_default_reject_policy() {
        let n = nic("orbitinst0", "orbit-instances,orbit-instance-3");
        assert_eq!(n["security.acls"], "orbit-instances,orbit-instance-3");
        assert_eq!(n["security.acls.default.egress.action"], "reject");
        assert_eq!(n["security.acls.default.ingress.action"], "reject");
        assert_eq!(n["security.port_isolation"], "true");
        assert_eq!(n["security.ipv4_filtering"], "true");
        assert_eq!(n["security.mac_filtering"], "true");
    }
}
