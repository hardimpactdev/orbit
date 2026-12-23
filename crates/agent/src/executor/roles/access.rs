//! What an Instance container may reach on its own node and beyond, as Orbit's container NIC ACLs
//! decide it (`InstanceHostIntent::NicFilters` and `instance-host.yml`).
//!
//! Every container NIC carries `security.port_isolation=true`, `security.ipv4_filtering=true`,
//! `security.mac_filtering=true`, and two network ACLs with default `reject` both ways:
//!
//! - The guard ACL allows the node's bridge egress proxy and ingress from the bridge gateway.
//!   Development also gets the services door and one fleet SMTP endpoint. During a switch the
//!   previous SMTP endpoint stays reachable until the agent has checked the new proxies.
//! - the Instance's own ACL [`instance_acl`], on its NIC from its create ([`instance_nic`]): egress
//!   to each attached server's address and port (Orbit's `incus.acl.ensure` on
//!   `instance:database:add` and `instance:websocket:add`), nothing while none is attached. A copy of
//!   another Instance's seed gets its own, never its source's.
//!
//! TODO: Enforce the direct Hub block after accounting for Conn Server's thread filings
//! (`thread_filings.rs`), peer discovery, held sessions and operation reads (`orbit_link.rs`),
//! and annotations in containers without a credential. Host Stations still need direct access.

use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;

use orbit_incus::{AclRequest, AclRule};

use super::{Settings, egress, runtime::Flavor};

/// The port of Reverb's listener for Instances (Orbit's `WebSocketFootprint::InstancePort`).
pub const INSTANCE_REVERB_PORT: u16 = 8443;

/// The ACL every container NIC carries: the proxy boundary on the Instance bridge.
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

/// Only development profiles get the service door and the fleet SMTP grant.
/// Resolve the persisted target at apply time so attach and forwarder sync preserve it too.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Guard {
    Production,
    Development { state: String, environment: String },
    Cutover(orbit_proto::MailpitTarget),
}

pub fn guard(s: &Settings, flavor: Flavor) -> Guard {
    match flavor {
        Flavor::Development => Guard::Development {
            state: s.state.clone(),
            environment: super::mailpit::environment_file(s),
        },
        Flavor::Production => Guard::Production,
    }
}

impl Guard {
    fn rules(&self, gateway: Ipv4Addr) -> (Vec<AclRule>, Vec<AclRule>) {
        let mut ports = BTreeSet::from([egress::PORT]);
        let mut targets = Vec::new();
        if !matches!(self, Self::Production) {
            ports.insert(orbit_ai_forwarder::PORT);
        }
        if let Self::Cutover(target) = self {
            targets.push(*target);
        }
        if let Self::Development {
            state: dir,
            environment: env,
        } = self
        {
            let state = super::mailpit::State::load(dir);
            if state.is_none_or(|s| !s.ready)
                && let Some(port) = super::mailpit::local_port(env, gateway)
            {
                ports.insert(port);
            }
            if let Some(state) = state {
                targets.push(state.target);
                if !state.ready {
                    targets.extend(state.previous);
                }
            }
        }
        let (mut egress, ingress) = guard_rules(gateway, &ports);
        for target in targets {
            egress.push(allow_tcp(
                "Orbit: fleet Mailpit",
                &format!("{}/32", target.address),
                target.port,
            ));
        }
        (egress, ingress)
    }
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

/// The guard ACL's rules: egress ONLY to `bridge_ports` on `gateway/32`, ingress ONLY from
/// `gateway/32`. Everything else is rejected by the NIC's default reject policy.
pub fn guard_rules(
    gateway: Ipv4Addr,
    bridge_ports: &BTreeSet<u16>,
) -> (Vec<AclRule>, Vec<AclRule>) {
    let gw = format!("{gateway}/32");
    let egress = bridge_ports
        .iter()
        .map(|port| {
            let desc = if *port == egress::PORT {
                "Orbit: the node's egress proxy"
            } else {
                "Orbit: a bridge service on the node"
            };
            allow_tcp(desc, &gw, *port)
        })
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

/// Ensure the guard ACL on this bridge.
pub fn guard_ensure(name: &str, guard: &Guard, gateway: Ipv4Addr) -> Result<u32, String> {
    let (egress, ingress) = guard.rules(gateway);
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
        let (egress, ingress) =
            guard_rules("10.253.2.1".parse().unwrap(), &BTreeSet::from([1125, 3128]));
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
        let gateway = Ipv4Addr::new(10, 253, 2, 1);
        let mut dev = guard(&s, Flavor::Development);
        let path = dir.path().join("mailpit.env");
        std::fs::write(&path, "MP_SMTP_BIND_ADDR=10.253.2.1:1125\n").unwrap();
        let Guard::Development { environment, .. } = &mut dev else {
            panic!()
        };
        *environment = path.display().to_string();
        assert!(!super::super::ai_forwarder::enabled(&s));
        let before = dev.rules(gateway).0;
        assert!(before.contains(&allow_tcp(
            "Orbit: a bridge service on the node",
            "10.253.2.1/32",
            8319
        )));
        assert!(before.iter().any(|r| r.destination_port == "1125"));
        super::super::ai_forwarder::save(&s, super::super::ai_forwarder::Activation::Enabled)
            .unwrap();
        assert_eq!(dev.rules(gateway).0, before);
        let target = orbit_proto::MailpitTarget::new(Ipv4Addr::new(10, 44, 0, 9)).unwrap();
        super::super::mailpit::State {
            target,
            previous: None,
            ready: true,
            proxies_pending: false,
        }
        .save(&s.state)
        .unwrap();
        let rules = dev.rules(gateway).0;
        assert_eq!(rules, Guard::Cutover(target).rules(gateway).0);
        assert!(!rules.iter().any(|r| r.destination_port == "1125"));
        assert_eq!(rules.len(), 3);
        assert_eq!(
            rules[2],
            allow_tcp("Orbit: fleet Mailpit", "10.44.0.9/32", 1025)
        );
        assert_eq!(
            guard(&s, Flavor::Production).rules(gateway).0,
            vec![allow_tcp(
                "Orbit: the node's egress proxy",
                "10.253.2.1/32",
                3128
            )]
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
