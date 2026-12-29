//! The complete private DNS zone built from Hub records.
//!
//! Explicit Routes take precedence over a parent Cluster suffix. Platform names take precedence over other records.
//! `hub.orbit`, and `gateway.orbit` until every fleet has moved to it, are reserved for the Hub's serving host
//! (`ORBIT_SERVING_NODE`): no role, Route, import or node name can claim them. That host is not the WireGuard VPN hub,
//! the holder of the `vpn` role.
//! A node answers `<node>.<domain>` and every name below it that no Route or Cluster has. A Route below it that has no answer
//! of its own is withheld, so the node never stands in for it.
//! The zone omits records and overrides already covered by the same answer from the most specific suffix.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr};

use serde::Serialize;

use crate::db;
use orbit_vpn_zone::suffix_of;
/// The zone's shape, names and lookup, shared with the hub's agent (`orbit-agent-vpn`).
pub use orbit_vpn_zone::{Answer, Published, WITHHELD, Zone, normalize, valid_name};

/// The zone digest an agent answers for a `vpn.converge` (`{"address", "dns"}`) or `dns.converge` ([`Published`])
/// order: SHA-256 of the envelope it saves. `None` when the order carries no zone. The Hub compares the reply with it,
/// and test agents answer it.
#[must_use]
pub fn expected_digest(kind: &str, params: &serde_json::Value) -> Option<String> {
    let published = match kind {
        orbit_proto::action::DNS_CONVERGE => serde_json::from_value(params.clone()).ok()?,
        orbit_proto::action::VPN_CONVERGE => Published {
            listen: params["address"]
                .as_str()?
                .split('/')
                .next()?
                .parse()
                .ok()?,
            lan: None,
            zone: serde_json::from_value(params.get("dns")?.clone()).ok()?,
        },
        _ => return None,
    };
    Some(published.digest())
}

/// A role of a node with its status.
pub type RoleStatus = (String, String);

/// What the zone needs to know about one node.
#[derive(Debug, Clone)]
pub struct NodeFacts {
    pub name: String,
    pub address: Option<Ipv4Addr>,
    pub roles: Vec<RoleStatus>,
}

/// A Cluster's names answered by its Router (see `self::ClusterAnswer`).
#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize)]
pub struct ClusterAnswer {
    pub cluster_id: i64,
    pub tld: Option<String>,
    pub names: Vec<String>,
    pub router_address: Ipv4Addr,
}

/// One proved private name of a Cluster in `direct` mode and its owning member's WireGuard address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct DirectName {
    /// The Route's domain: an exact name, or `*.suffix` for a wildcard Route.
    pub name: String,
    /// The owner's WireGuard address.
    pub address: Ipv4Addr,
}

/// A Cluster's names answered directly by their owning members. Only `cluster:mode:set` stores it, after every name
/// passed its Fleet Root TLS and HTTP access probes on port 443 of each address here: ordinary VPN convergence never
/// derives one from Routes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct DirectAnswer {
    pub cluster_id: i64,
    pub names: Vec<DirectName>,
}

/// An active Route a singleton role owns under a reserved name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedRoute {
    pub domain: String,
    pub node: String,
    /// The active Cluster the node belongs to. That Cluster's stored answer then serves the name; without one the name is
    /// [`WITHHELD`], so no suffix that points at the member answers its unproved address.
    pub cluster: Option<i64>,
}

/// An imported answer: `record` or `suffix`, for everyone (`requester` empty) or one requester.
#[derive(Debug, Clone, PartialEq)]
pub struct Imported {
    pub kind: String,
    pub name: String,
    pub address: Ipv4Addr,
    pub requester: String,
}

/// The Hub's serving host (`ORBIT_SERVING_NODE`), the only answer for [`HUB_NAMES`].
#[derive(Debug, Clone, PartialEq)]
pub struct Serving {
    pub node: String,
    /// `ORBIT_SERVING_ADDRESS`. When absent, the serving node's own VPN address answers.
    pub address: Option<Ipv4Addr>,
}

/// Everything the zone is built from.
#[derive(Debug, Clone, Default)]
pub struct Facts {
    /// The VPN domain: each node answers as `<node>.<domain>`, and every name below that.
    pub domain: String,
    pub nodes: Vec<NodeFacts>,
    /// Hub peers that are no node: name and address.
    pub peers: Vec<(String, Ipv4Addr)>,
    /// Served Routes (pending or active): domain and node.
    pub routes: Vec<(String, String)>,
    /// The domains of the Routes on members of active Clusters. They answer only through the Cluster's stored answers.
    pub through_cluster: Vec<String>,
    /// Active Routes a singleton role owns under a reserved name, such as the fleet's Mailpit. Each name wins over every
    /// wildcard, imported answer and other Cluster.
    pub managed: Vec<ManagedRoute>,
    pub clusters: Vec<ClusterAnswer>,
    /// Proved direct-HTTPS answers of Clusters in `direct` mode.
    pub direct: Vec<DirectAnswer>,
    pub clustered_nodes: BTreeSet<String>,
    pub imported: Vec<Imported>,
    /// The serving host. Without one the zone has none of [`HUB_NAMES`].
    pub serving: Option<Serving>,
}

/// The first name of the node `name` at `address` that somebody else has in `zone`, which was built with it: `<name>.<domain>`,
/// everything below that, or the bare `<name>` that a node answers its sites under. A node without an address has no name in the
/// zone, and nobody else may have one of them either.
#[must_use]
pub fn foreign_name(
    zone: &Zone,
    name: &str,
    domain: &str,
    address: Option<Ipv4Addr>,
) -> Option<String> {
    let (bare, full) = (normalize(name), normalize(&format!("{name}.{domain}")));
    let other = |found: Option<&Ipv4Addr>| found.is_some_and(|found| Some(*found) != address);
    if other(zone.records.get(&full)) {
        return Some(full);
    }
    if other(zone.suffixes.get(&full)) {
        return Some(format!("*.{full}"));
    }
    // Every node with an address has it as a suffix, unless a Router or a wildcard covers the whole domain.
    if zone.suffixes.get(&full).copied() != address {
        return Some(full);
    }
    if other(zone.records.get(&bare)) || other(zone.suffixes.get(&bare)) {
        return Some(bare);
    }
    None
}

/// The Hub's private name, answered only by the serving host.
pub const HUB_NAME: &str = "hub.orbit";

/// The Hub's private name before [`HUB_NAME`]. Older agents, clients and stored links still use it.
pub const LEGACY_HUB_NAME: &str = "gateway.orbit";

/// Every private name of the Hub. The zone answers all of them alike.
pub const HUB_NAMES: [&str; 2] = [HUB_NAME, LEGACY_HUB_NAME];

/// The address the zone answers [`HUB_NAMES`] with, for every requester alike: the serving host's configured
/// address, else its own VPN address from `address_of`. `None` without a serving host or an address.
pub fn hub_answer(
    serving: Option<&Serving>,
    address_of: impl FnOnce(&str) -> Option<Ipv4Addr>,
) -> Option<Ipv4Addr> {
    let serving = serving?;
    serving.address.or_else(|| address_of(&serving.node))
}

/// The serving identity from the Hub's `ORBIT_SERVING_NODE` and its private listener (`ORBIT_SERVING_ADDRESS`):
/// an IPv6 listener answers no A record, so it gives no address.
pub fn serving(node: Option<&str>, listener: Option<std::net::SocketAddr>) -> Option<Serving> {
    Some(Serving {
        node: node?.to_owned(),
        address: listener.and_then(|address| match address.ip().to_canonical() {
            IpAddr::V4(address) => Some(address),
            IpAddr::V6(_) => None,
        }),
    })
}

/// The zone, and what only its records say.
pub struct FromRecords {
    pub zone: Zone,
    pub imported_peers: Vec<db::vpn::Peer>,
    pub routes: Vec<db::vpn::PrivateRoute>,
}

/// The one zone of the fleet, from the Hub's records: the `nodes` that stay, the `clusters`, and the rest as it is on
/// record. The DNS publishers send it, and the firewall looks up in it what a Route's name leads to.
///
/// A member of an active Cluster answers its private names only through the Cluster's stored answers: its Router's, or the
/// proved direct answers `cluster:mode:set` recorded. Without either (no Router, a failed or forcibly cleared one), its Routes
/// publish nothing rather than an unproved direct route, and no name of a node that covers them answers instead.
///
/// # Errors
///
/// When a record does not read.
pub async fn read(
    domain: &str,
    nodes: impl Iterator<Item = &db::Node>,
    clusters: &[db::clusters::Cluster],
    serving: Option<Serving>,
) -> db::Result<FromRecords> {
    let imported_peers = db::vpn::peers().await?;
    let routes = db::vpn::private_routes().await?;
    let active = |cluster: &&db::clusters::Cluster| cluster.state == db::clusters::State::Active;
    let answered: BTreeSet<&String> = clusters
        .iter()
        .filter(active)
        .flat_map(|cluster| &cluster.nodes)
        .collect();
    let zone = build(&Facts {
        domain: domain.to_owned(),
        nodes: nodes
            .map(|n| NodeFacts {
                name: n.name.clone(),
                address: n.wireguard_ip.as_deref().and_then(|ip| ip.parse().ok()),
                roles: n
                    .roles
                    .iter()
                    .map(|r| (r.role.clone(), r.status.clone()))
                    .collect(),
            })
            .collect(),
        peers: imported_peers
            .iter()
            .map(|p| (p.name.clone(), p.address))
            .collect(),
        routes: routes
            .iter()
            .filter(|r| !r.fleet_mailpit && !answered.contains(&r.node))
            .map(|r| (r.domain.clone(), r.node.clone()))
            .collect(),
        through_cluster: routes
            .iter()
            .filter(|r| !r.fleet_mailpit && answered.contains(&r.node))
            .map(|r| r.domain.clone())
            .collect(),
        managed: routes
            .iter()
            .filter(|r| r.fleet_mailpit)
            .map(|r| ManagedRoute {
                domain: r.domain.clone(),
                node: r.node.clone(),
                cluster: clusters
                    .iter()
                    .filter(active)
                    .find(|c| c.nodes.contains(&r.node))
                    .map(|c| c.id),
            })
            .collect(),
        clusters: db::vpn::cluster_answers().await?,
        direct: db::vpn::direct_answers().await?,
        clustered_nodes: clusters
            .iter()
            .flat_map(|c| c.nodes.iter().cloned())
            .collect(),
        imported: db::vpn::imported().await?,
        serving,
    });
    Ok(FromRecords {
        zone,
        imported_peers,
        routes,
    })
}

/// The role-derived platform names and the role whose node answers each (Orbit's `WebSocketHostname`).
pub const PLATFORM_NAMES: &[(&str, &str)] = &[("reverb.orbit", "websocket")];

/// The zone entry managed by a Node role.
pub fn role_answer<'a>(node: &'a str, role: &str) -> Option<(&'static str, &'a str)> {
    match role {
        "app-dev" => Some(("suffix", node)),
        _ => PLATFORM_NAMES
            .iter()
            .find_map(|&(name, owner)| (role == owner).then_some(("record", name))),
    }
}

/// What `cluster` itself answers for the exact `name` of its member at `owner`: its Router, or in `direct` mode the
/// owner it proved. An answer proved for an earlier owner does not count.
fn cluster_answer(
    facts: &Facts,
    cluster: i64,
    name: &str,
    owner: Option<Ipv4Addr>,
) -> Option<Ipv4Addr> {
    let router = facts
        .clusters
        .iter()
        .filter(|c| c.cluster_id == cluster)
        .find(|c| c.names.iter().any(|n| normalize(n) == name))
        .map(|c| c.router_address);
    router.or_else(|| {
        facts
            .direct
            .iter()
            .filter(|d| d.cluster_id == cluster)
            .flat_map(|d| &d.names)
            .find(|n| normalize(&n.name) == name && Some(n.address) == owner)
            .map(|n| n.address)
    })
}

/// The `dns` part of `vpn.converge`. Requesters are the IPv4 WireGuard addresses of nodes and hub peers.
pub fn build(facts: &Facts) -> Zone {
    let mut zone = Zone::default();
    let address_of = |node: &str| {
        facts
            .nodes
            .iter()
            .find(|n| n.name == node)
            .and_then(|n| n.address)
    };
    for n in &facts.nodes {
        if let Some(a) = n.address {
            zone.requesters.insert(IpAddr::V4(a), n.name.clone());
        }
    }
    for (name, a) in &facts.peers {
        zone.requesters
            .entry(IpAddr::V4(*a))
            .or_insert_with(|| name.clone());
    }

    for i in &facts.imported {
        let name = normalize(&i.name);
        match (i.kind.as_str(), i.requester.is_empty()) {
            ("suffix", true) => {
                zone.suffixes.insert(name, i.address);
            }
            ("record", true) => {
                zone.records.insert(name, i.address);
            }
            _ => {
                zone.overrides
                    .entry(i.requester.clone())
                    .or_default()
                    .insert(name, i.address);
            }
        }
    }
    let mut node_names = BTreeSet::new();
    for n in &facts.nodes {
        if let Some(a) = n.address {
            let name = normalize(&format!("{}.{}", n.name, facts.domain));
            // The Hub's names are the serving host's alone, and nobody has any below them.
            if !HUB_NAMES.contains(&name.as_str()) {
                zone.suffixes.insert(name.clone(), a);
                node_names.insert(name.clone());
            }
            zone.records.insert(name, a);
        }
    }
    for n in &facts.nodes {
        let tld = normalize(&n.name);
        if let Some(address) = n.address
            && n.roles.iter().any(|(role, status)| {
                status == "active"
                    && (role == "app-dev"
                        || (role == "app-prod" && !facts.clustered_nodes.contains(&n.name)))
            })
        {
            zone.suffixes.insert(tld, address);
        }
    }
    let mut routed_names = BTreeSet::new();
    let mut routed_suffixes = BTreeSet::new();
    for c in &facts.clusters {
        let tld = c.tld.as_deref().map(normalize);
        let (wildcards, exact): (Vec<_>, Vec<_>) =
            c.names.iter().partition(|name| name.starts_with("*."));
        let names: BTreeSet<_> = exact.into_iter().map(|name| normalize(name)).collect();
        let suffixes: BTreeSet<_> = wildcards
            .into_iter()
            .map(|name| normalize(name.trim_start_matches("*.")))
            .chain(tld)
            .collect();
        let covered = |name: &str| {
            suffixes.iter().any(|suffix| {
                name == suffix
                    || name
                        .strip_suffix(suffix)
                        .is_some_and(|prefix| prefix.ends_with('.'))
            })
        };
        let claimed = |name: &str| covered(name) || names.contains(name);
        // The Router owns these names until withdrawal, including more specific imported suffixes.
        zone.records.retain(|name, _| !claimed(name));
        zone.suffixes.retain(|name, _| !covered(name));
        for overrides in zone.overrides.values_mut() {
            overrides.retain(|name, _| !claimed(name));
        }
        for suffix in &suffixes {
            zone.suffixes.insert(suffix.clone(), c.router_address);
        }
        for name in &names {
            zone.records.insert(name.clone(), c.router_address);
        }
        routed_names.extend(names);
        routed_suffixes.extend(suffixes);
    }
    for d in &facts.direct {
        // Each proved name answers its owner; no Router and no Cluster-wide suffix stands in for an unproved name.
        let answers: Vec<_> = d
            .names
            .iter()
            .map(|n| match n.name.strip_prefix("*.") {
                Some(suffix) => (true, normalize(suffix), n),
                None => (false, normalize(&n.name), n),
            })
            .collect();
        let covered = |name: &str| {
            answers.iter().any(|(wildcard, suffix, _)| {
                *wildcard
                    && (name == suffix
                        || name
                            .strip_suffix(suffix.as_str())
                            .is_some_and(|prefix| prefix.ends_with('.')))
            })
        };
        let claimed =
            |name: &str| covered(name) || answers.iter().any(|(w, n, _)| !*w && n == name);
        zone.records.retain(|name, _| !claimed(name));
        zone.suffixes.retain(|name, _| !covered(name));
        for overrides in zone.overrides.values_mut() {
            overrides.retain(|name, _| !claimed(name));
        }
        for (wildcard, name, owner) in &answers {
            if *wildcard {
                zone.suffixes.insert(name.clone(), owner.address);
                routed_suffixes.insert(name.clone());
            } else {
                zone.records.insert(name.clone(), owner.address);
                routed_names.insert(name.clone());
            }
        }
    }
    // A detached Node's explicit Route remains reachable under the Cluster's TLD.
    for (domain, node) in &facts.routes {
        if let Some(address) = address_of(node) {
            if let Some(suffix) = domain.strip_prefix("*.") {
                let suffix = normalize(suffix);
                if !routed_suffixes.contains(&suffix) {
                    zone.suffixes.insert(suffix, address);
                }
            } else {
                let name = normalize(domain);
                if !routed_names.contains(&name) {
                    zone.records.insert(name, address);
                }
            }
        }
    }
    // What only a node's own name covers by now is a Route that nothing stands for yet.
    let covered_by_node = |zone: &Zone, name: &str| {
        suffix_of(&zone.suffixes, name)
            .is_some_and(|suffix| node_names.contains(suffix) && !routed_suffixes.contains(suffix))
    };
    for domain in &facts.through_cluster {
        if let Some(suffix) = domain.strip_prefix("*.").map(normalize) {
            if covered_by_node(&zone, &suffix) {
                zone.suffixes.insert(suffix, WITHHELD);
            }
        } else {
            let name = normalize(domain);
            if !zone.records.contains_key(&name) && covered_by_node(&zone, &name) {
                zone.records.insert(name, WITHHELD);
            }
        }
    }
    for (name, role) in PLATFORM_NAMES {
        // An active holder wins over one being added.
        let holder = ["active", "pending"].iter().find_map(|status| {
            facts.nodes.iter().find(|n| {
                n.address.is_some() && n.roles.iter().any(|(r, s)| r == role && s == status)
            })
        });
        if let Some(a) = holder.and_then(|n| n.address) {
            zone.records.insert((*name).into(), a);
        }
    }
    for route in &facts.managed {
        let name = normalize(&route.domain);
        let owner = address_of(&route.node);
        let address = match route.cluster {
            Some(cluster) => cluster_answer(facts, cluster, &name, owner),
            None => owner,
        };
        for answers in zone.overrides.values_mut() {
            answers.remove(&name);
        }
        zone.records.insert(name, address.unwrap_or(WITHHELD));
    }
    // Only the serving host answers the Hub's names, even without a role or an agent.
    let hub = hub_answer(facts.serving.as_ref(), address_of);
    for name in HUB_NAMES {
        zone.records.remove(name);
        for answers in zone.overrides.values_mut() {
            answers.remove(name);
        }
        if let Some(address) = hub {
            zone.records.insert(name.into(), address);
        }
    }

    // The agent refuses an override for a node it cannot recognise.
    let requesters: BTreeSet<_> = zone.requesters.values().collect();
    zone.overrides
        .retain(|node, answers| requesters.contains(node) && !answers.is_empty());
    zone.records.retain(|name, _| valid_name(name));
    zone.suffixes.retain(|name, _| valid_name(name));
    for answers in zone.overrides.values_mut() {
        answers.retain(|name, _| valid_name(name));
    }
    without_answered(zone)
}

/// Leaves out a record every requester already gets from its suffix, then an override its requester already gets
/// from its suffix override (Orbit's `withoutAnsweredRecords` and `withoutAnsweredOverrides`).
fn without_answered(mut zone: Zone) -> Zone {
    let Zone {
        records,
        suffixes,
        overrides,
        ..
    } = &mut zone;
    records.retain(|name, address| {
        let Some(suffix) = suffix_of(suffixes, name) else {
            return true;
        };
        let default = suffixes[suffix];
        let same_for_all = default == *address
            && overrides.values().all(|answers| {
                answers.contains_key(name)
                    || answers.get(suffix).copied().unwrap_or(default) == *address
            });
        !same_for_all
    });
    for answers in overrides.values_mut() {
        let given: Vec<String> = answers
            .iter()
            .filter(|(name, address)| {
                if suffixes.contains_key(*name) || records.contains_key(*name) {
                    return false;
                }
                suffix_of(suffixes, name).is_some_and(|suffix| {
                    answers.get(suffix).copied().unwrap_or(suffixes[suffix]) == **address
                })
            })
            .map(|(name, _)| name.clone())
            .collect();
        for name in given {
            answers.remove(&name);
        }
    }
    zone.overrides.retain(|_, answers| !answers.is_empty());
    zone
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn vpn_zone_expected_digest_matches_what_the_agent_saves_for_both_orders() {
        let zone = serde_json::json!({"records": {"gateway.orbit": "10.44.0.2"}});
        let published = Published {
            listen: "10.44.0.1".parse().unwrap(),
            lan: None,
            zone: serde_json::from_value(zone.clone()).unwrap(),
        };
        // `vpn.converge` from an older agent's path: the hub address without its prefix, no LAN.
        let hub = serde_json::json!({"address": "10.44.0.1/24", "listen_port": 51820, "peers": [], "dns": zone});
        assert_eq!(
            expected_digest(orbit_proto::action::VPN_CONVERGE, &hub),
            Some(published.digest())
        );
        // A `vpn.converge` without the zone expects none.
        let bare =
            serde_json::json!({"address": "10.44.0.1/24", "listen_port": 51820, "peers": []});
        assert_eq!(
            expected_digest(orbit_proto::action::VPN_CONVERGE, &bare),
            None
        );
        // `dns.converge` is the envelope itself, and the LAN address changes the digest.
        let dual = Published {
            lan: Some("192.168.6.9".parse().unwrap()),
            ..published.clone()
        };
        let order = serde_json::to_value(&dual).unwrap();
        assert_eq!(
            expected_digest(orbit_proto::action::DNS_CONVERGE, &order),
            Some(dual.digest())
        );
        assert_ne!(dual.digest(), published.digest());
        assert_eq!(expected_digest("ping", &order), None);
    }

    fn ip(s: &str) -> Ipv4Addr {
        s.parse().unwrap()
    }

    fn node(name: &str, address: &str, roles: &[(&str, &str)]) -> NodeFacts {
        NodeFacts {
            name: name.into(),
            address: Some(ip(address)),
            roles: roles
                .iter()
                .map(|(r, s)| ((*r).into(), (*s).into()))
                .collect(),
        }
    }

    fn facts() -> Facts {
        Facts {
            domain: "orbit".into(),
            nodes: vec![
                node("gw", "10.44.0.2", &[("gateway", "active")]),
                node(
                    "dev",
                    "10.44.0.3",
                    &[("app-dev", "active"), ("websocket", "active")],
                ),
                node("router", "10.44.0.4", &[("app-prod", "active")]),
                node("member", "10.44.0.5", &[("app-prod", "active")]),
                NodeFacts {
                    name: "fresh".into(),
                    address: None,
                    roles: vec![],
                },
            ],
            peers: vec![("prod-1".into(), ip("10.44.0.9"))],
            routes: vec![
                ("shop.alt".into(), "dev".into()),
                ("Docs.Example.com.".into(), "dev".into()),
                ("gone.alt".into(), "fresh".into()),
            ],
            through_cluster: vec![],
            managed: vec![],
            clusters: vec![],
            direct: vec![],
            clustered_nodes: BTreeSet::new(),
            imported: vec![],
            serving: Some(Serving {
                node: "gw".into(),
                address: None,
            }),
        }
    }

    #[test]
    fn nodes_routes_and_platform_names_answer_with_wireguard_addresses() {
        let z = build(&facts());
        assert_eq!(z.suffixes["gw.orbit"], ip("10.44.0.2"));
        assert_eq!(z.suffixes["dev.orbit"], ip("10.44.0.3"));
        assert_eq!(z.records["gateway.orbit"], ip("10.44.0.2"));
        assert_eq!(z.records["reverb.orbit"], ip("10.44.0.3"));
        assert_eq!(z.records["shop.alt"], ip("10.44.0.3"));
        assert_eq!(z.records["docs.example.com"], ip("10.44.0.3"));
        // A node without an address answers nothing, and neither do its Routes.
        assert!(!z.records.contains_key("fresh.orbit"));
        assert!(!z.records.contains_key("gone.alt"));
        // Every node and hub peer with an address is a requester.
        assert_eq!(z.requesters[&IpAddr::V4(ip("10.44.0.9"))], "prod-1");
        assert_eq!(z.requesters.len(), 5);
        assert_eq!(z.suffixes["dev"], ip("10.44.0.3"));
        assert!(z.overrides.is_empty());
    }

    #[test]
    fn cluster_members_get_the_router_wireguard_answer() {
        let mut f = facts();
        f.routes.push(("detached.test".into(), "dev".into()));
        f.routes.push(("*.direct.test".into(), "dev".into()));
        f.clusters.push(ClusterAnswer {
            cluster_id: 3,
            tld: Some("test".into()),
            names: vec!["shop.example.net".into()],
            router_address: ip("10.44.0.4"),
        });
        let z = build(&f);
        assert_eq!(z.suffixes["test"], ip("10.44.0.4"));
        assert_eq!(z.records["shop.example.net"], ip("10.44.0.4"));
        // Cluster members resolve Cluster names to the Router's WireGuard address (direct LAN
        // WireGuard peers carry LAN traffic inside WireGuard, and roaming members keep working).
        assert!(z.overrides.is_empty(), "{:?}", z.overrides);
        assert_eq!(
            z.answer("app.test", true, IpAddr::V4(ip("10.44.0.5"))),
            orbit_vpn_zone::Answer::Address(ip("10.44.0.4"))
        );
        assert_eq!(
            z.answer("shop.example.net", true, IpAddr::V4(ip("10.44.0.5"))),
            orbit_vpn_zone::Answer::Address(ip("10.44.0.4"))
        );
        assert_eq!(z.records["detached.test"], ip("10.44.0.3"));
        assert_eq!(z.suffixes["direct.test"], ip("10.44.0.3"));
    }

    const ASKING: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 44, 0, 250));

    #[test]
    fn a_node_answers_every_name_below_its_own_that_nobody_else_has() {
        let edge = Answer::Address(ip("10.44.0.5"));
        let other = Answer::Address(ip("10.44.0.6"));
        let mut f = Facts {
            domain: "orbit".into(),
            nodes: vec![
                node("Edge", "10.44.0.5", &[("app-prod", "active")]),
                node("other", "10.44.0.6", &[]),
                node("hub", "10.44.0.7", &[]),
            ],
            routes: vec![("api.edge.orbit".into(), "other".into())],
            ..Facts::default()
        };
        let z = build(&f);
        for name in [
            "edge.orbit",
            "site.edge.orbit",
            "a.b.edge.orbit",
            "site.edge",
        ] {
            assert_eq!(z.answer(name, true, ASKING), edge, "{name}");
        }
        assert_eq!(z.answer("api.edge.orbit", true, ASKING), other);
        assert_eq!(z.answer("site.other.orbit", true, ASKING), other);
        // The Hub's name is the serving host's, and there is none.
        for name in ["hub.orbit", "site.hub.orbit"] {
            assert_eq!(z.answer(name, true, ASKING), Answer::Forward, "{name}");
        }

        // The same in a Cluster, whatever its roles. Only its Routes answer through the Cluster, or not at all: neither its own
        // name nor another node's stands in for one.
        f.clustered_nodes.insert("Edge".into());
        f.through_cluster = [
            "app.edge.orbit",
            "*.apps.edge.orbit",
            "app.other.orbit",
            "app.example.com",
        ]
        .map(String::from)
        .into();
        for roles in [&["app-prod"][..], &["app-prod", "app-dev"], &[]] {
            f.nodes[0].roles = roles
                .iter()
                .map(|role| ((*role).into(), "active".into()))
                .collect();
            let z = build(&f);
            for name in ["edge.orbit", "site.edge.orbit"] {
                assert_eq!(z.answer(name, true, ASKING), edge, "{name}: {roles:?}");
            }
            for name in [
                "app.edge.orbit",
                "apps.edge.orbit",
                "x.apps.edge.orbit",
                "app.other.orbit",
            ] {
                assert_eq!(z.answer(name, true, ASKING), Answer::NoData, "{name}");
            }
            assert_eq!(z.answer("api.edge.orbit", true, ASKING), other);
            assert_eq!(z.answer("app.example.com", true, ASKING), Answer::Forward);
            assert_eq!(
                foreign_name(&z, "Edge", "orbit", Some(ip("10.44.0.5"))),
                None
            );
            z.validate().unwrap();
        }
        // The Router stands for them once it is there.
        let router = Answer::Address(ip("10.44.0.9"));
        f.clusters.push(ClusterAnswer {
            cluster_id: 1,
            tld: Some("lab".into()),
            names: vec!["app.edge.orbit".into(), "*.apps.edge.orbit".into()],
            router_address: ip("10.44.0.9"),
        });
        let z = build(&f);
        for name in ["app.edge.orbit", "x.apps.edge.orbit"] {
            assert_eq!(z.answer(name, true, ASKING), router, "{name}");
        }
        for name in ["edge.orbit", "site.edge.orbit"] {
            assert_eq!(z.answer(name, true, ASKING), edge, "{name}");
        }
    }

    /// A wildcard Route of a member for everything below the member itself withholds all of that, and leaves the node its name.
    #[test]
    fn a_withheld_wildcard_on_a_nodes_own_name_leaves_the_name() {
        let z = build(&Facts {
            domain: "orbit".into(),
            nodes: vec![node("edge", "10.44.0.5", &[])],
            clustered_nodes: ["edge".into()].into(),
            through_cluster: vec!["*.edge.orbit".into()],
            ..Facts::default()
        });
        let own = Answer::Address(ip("10.44.0.5"));
        assert_eq!(z.answer("edge.orbit", true, ASKING), own);
        assert_eq!(z.answer("site.edge.orbit", true, ASKING), Answer::NoData);
    }

    #[test]
    fn a_name_in_the_zone_is_foreign_when_anybody_else_answers_it() {
        let named = |name: &str| Facts {
            domain: "orbit".into(),
            nodes: vec![
                node(name, "10.44.0.5", &[("app-prod", "active")]),
                node("services", "10.44.0.6", &[("websocket", "pending")]),
            ],
            ..Facts::default()
        };
        let router = |tld: &str, names: &[&str]| ClusterAnswer {
            cluster_id: 1,
            tld: Some(tld.into()),
            names: names.iter().map(|name| (*name).into()).collect(),
            router_address: ip("10.44.0.9"),
        };
        let foreign = |facts: &Facts| {
            let node = &facts.nodes[0];
            foreign_name(&build(facts), &node.name, "orbit", node.address)
        };
        assert_eq!(foreign(&named("Edge")), None);
        assert_eq!(foreign(&named("Reverb")).as_deref(), Some("reverb.orbit"));
        assert_eq!(foreign(&named("hub")).as_deref(), Some("hub.orbit"));
        for (tld, names, name) in [
            ("edge", &[][..], "edge"),
            ("edge.orbit", &[], "*.edge.orbit"),
            ("orbit", &[], "edge.orbit"),
            ("test", &["edge.orbit"], "edge.orbit"),
            ("test", &["*.edge.orbit"], "*.edge.orbit"),
        ] {
            let mut facts = named("edge");
            facts.clusters.push(router(tld, names));
            assert_eq!(foreign(&facts).as_deref(), Some(name), "{tld} {names:?}");
        }
        // A node without an address claims nothing, and takes nothing of anybody.
        let mut facts = named("edge");
        facts.nodes[0].address = None;
        assert_eq!(foreign(&facts), None);
        facts.nodes[0].name = "reverb".into();
        assert_eq!(foreign(&facts).as_deref(), Some("reverb.orbit"));
    }

    #[test]
    fn a_record_stays_when_a_requester_would_get_another_answer() {
        // The branch Hub's keeps_exact_records_when_a_requester_or_dnsmasq_would_answer_differently.
        let f = Facts {
            domain: "orbit".into(),
            nodes: vec![node("seven", "10.0.0.2", &[])],
            clustered_nodes: BTreeSet::new(),
            imported: vec![
                Imported {
                    kind: "suffix".into(),
                    name: "example.test".into(),
                    address: ip("10.0.0.1"),
                    requester: String::new(),
                },
                Imported {
                    kind: "suffix".into(),
                    name: "specific.example.test".into(),
                    address: ip("10.0.0.3"),
                    requester: String::new(),
                },
                Imported {
                    kind: "record".into(),
                    name: "omit.example.test".into(),
                    address: ip("10.0.0.1"),
                    requester: String::new(),
                },
                Imported {
                    kind: "record".into(),
                    name: "keep.example.test".into(),
                    address: ip("10.0.0.1"),
                    requester: String::new(),
                },
                Imported {
                    kind: "record".into(),
                    name: "specific.example.test".into(),
                    address: ip("10.0.0.1"),
                    requester: String::new(),
                },
                Imported {
                    kind: "suffix".into(),
                    name: "example.test".into(),
                    address: ip("192.168.0.1"),
                    requester: "seven".into(),
                },
                Imported {
                    kind: "record".into(),
                    name: "omit.example.test".into(),
                    address: ip("192.168.0.1"),
                    requester: "seven".into(),
                },
            ],
            ..Facts::default()
        };
        let z = build(&f);
        // keep: seven gets 192.168.0.1 from its suffix override, so the record matters.
        // specific: its own suffix answers 10.0.0.3, so the record matters.
        // omit: seven names it itself, everyone else gets the suffix's 10.0.0.1.
        assert_eq!(
            z.records.keys().collect::<Vec<_>>(),
            ["keep.example.test", "specific.example.test"]
        );
        // seven's own override for omit equals its suffix override: dropped.
        assert_eq!(
            z.overrides["seven"],
            BTreeMap::from([("example.test".to_string(), ip("192.168.0.1"))])
        );
    }

    #[test]
    fn later_sources_win_and_an_active_platform_holder_beats_a_pending_one() {
        let mut f = facts();
        // Neither a pending nor an active `gateway` role takes `gateway.orbit` from the serving host.
        f.nodes
            .push(node("gw2", "10.44.0.7", &[("gateway", "pending")]));
        f.nodes
            .push(node("gw3", "10.44.0.8", &[("gateway", "active")]));
        // An active websocket holder still beats a pending one for `reverb.orbit`.
        f.nodes
            .push(node("ws2", "10.44.0.6", &[("websocket", "pending")]));
        f.imported.push(Imported {
            kind: "record".into(),
            name: "shop.alt".into(),
            address: ip("10.44.0.99"),
            requester: String::new(),
        });
        f.imported.push(Imported {
            kind: "record".into(),
            name: "legacy.example".into(),
            address: ip("10.44.0.99"),
            requester: String::new(),
        });
        let z = build(&f);
        assert_eq!(z.records["shop.alt"], ip("10.44.0.3"));
        assert_eq!(z.records["legacy.example"], ip("10.44.0.99"));
        assert_eq!(z.records["gateway.orbit"], ip("10.44.0.2"));
        assert_eq!(z.records["reverb.orbit"], ip("10.44.0.3"));

        // Without an active holder, the pending websocket node answers `reverb.orbit`; a pending `gateway` role
        // still answers nothing once the serving host is gone.
        f.nodes.retain(|n| n.name != "dev");
        f.serving = None;
        let z = build(&f);
        assert_eq!(z.records["reverb.orbit"], ip("10.44.0.6"));
        assert!(!z.records.contains_key("gateway.orbit"));
    }

    #[test]
    fn the_serving_host_answers_hub_orbit_without_a_role_from_its_configured_address() {
        let serving = |address: Option<&str>| {
            build(&Facts {
                domain: "orbit".into(),
                nodes: vec![
                    node("hub", "10.44.0.10", &[]),
                    node("old-gw", "10.44.0.11", &[("gateway", "active")]),
                ],
                imported: vec![
                    Imported {
                        kind: "record".into(),
                        name: "gateway.orbit".into(),
                        address: ip("10.44.0.99"),
                        requester: String::new(),
                    },
                    Imported {
                        kind: "record".into(),
                        name: "gateway.orbit".into(),
                        address: ip("10.44.0.98"),
                        requester: "old-gw".into(),
                    },
                ],
                serving: Some(Serving {
                    node: "hub".into(),
                    address: address.map(ip),
                }),
                ..Facts::default()
            })
        };
        // A roleless serving node answers from its VPN address.
        let z = serving(None);
        assert_eq!(z.records["gateway.orbit"], ip("10.44.0.10"));
        assert!(z.overrides.is_empty());
        // An agentless serving host, with no node record, answers from `ORBIT_SERVING_ADDRESS`.
        let mut f = Facts {
            domain: "orbit".into(),
            nodes: vec![node("old-gw", "10.44.0.11", &[("gateway", "active")])],
            serving: Some(Serving {
                node: "hub".into(),
                address: Some(ip("10.44.0.12")),
            }),
            ..Facts::default()
        };
        assert_eq!(build(&f).records["gateway.orbit"], ip("10.44.0.12"));
        assert_eq!(
            serving(Some("10.44.0.12")).records["gateway.orbit"],
            ip("10.44.0.12")
        );
        // A serving host with no address answers nothing, and no role fills in.
        f.serving = Some(Serving {
            node: "hub".into(),
            address: None,
        });
        assert!(!build(&f).records.contains_key("gateway.orbit"));
    }

    /// Both names of the Hub answer its serving host for every requester, whatever node, Route or import claims either:
    /// not the node called `hub`, and not the WireGuard VPN hub.
    #[test]
    fn both_hub_names_answer_the_serving_host_and_nothing_else_claims_them() {
        let facts = |serving: Option<Serving>| Facts {
            domain: "orbit".into(),
            nodes: vec![
                node("hub", "10.44.0.7", &[("vpn", "active")]),
                node("control", "10.44.0.8", &[("hub", "active")]),
                node("web", "10.44.0.9", &[("app-dev", "active")]),
            ],
            routes: vec![("hub.orbit".into(), "web".into())],
            imported: ["", "web"]
                .map(|requester| Imported {
                    kind: "record".into(),
                    name: "hub.orbit".into(),
                    address: ip("10.44.0.99"),
                    requester: requester.into(),
                })
                .into(),
            serving,
            ..Facts::default()
        };
        let zone = build(&facts(Some(Serving {
            node: "control".into(),
            address: None,
        })));
        for name in HUB_NAMES {
            assert_eq!(zone.records[name], ip("10.44.0.8"), "{name}");
        }
        assert!(zone.overrides.is_empty());
        let without = build(&facts(None));
        for name in HUB_NAMES {
            assert!(!without.records.contains_key(name), "{name}");
        }
    }

    #[test]
    fn names_are_checked_as_the_agent_checks_them() {
        // The Hub's checks are the agent's own (`orbit_vpn_zone`), so a built zone always passes its validation.
        for name in [
            "shop.alt",
            "_acme.example",
            "-a.example",
            "Shop.alt",
            "a..b",
            "",
        ] {
            assert_eq!(
                valid_name(name),
                orbit_vpn_zone::valid_name(name),
                "{name:?}"
            );
            assert_eq!(
                valid_name(name),
                orbit_vpn_zone::valid_domain(name),
                "{name:?}"
            );
        }
        assert!(valid_name("shop.alt"));
        assert!(!valid_name("_acme.example"));
        assert!(!valid_name("Shop.alt"));
        assert_eq!(normalize("Docs.Example.COM."), "docs.example.com");
        assert_eq!(
            normalize("Docs.Example.COM."),
            orbit_vpn_zone::normalize("Docs.Example.COM.")
        );
    }

    #[test]
    fn the_built_zone_serializes_as_before_and_passes_the_agents_validation() {
        // Captured from `build` before the zone moved to `orbit-vpn-zone` (91abb4f2), with `hub.orbit` added and the nodes'
        // names answered with everything below them since: IPv4
        // requesters, same bytes.
        let mut f = facts();
        f.clusters.push(ClusterAnswer {
            cluster_id: 3,
            tld: Some("test".into()),
            names: vec!["shop.example.net".into()],
            router_address: ip("10.44.0.4"),
        });
        let z = build(&f);
        assert_eq!(
            serde_json::to_string(&z).unwrap(),
            r#"{"records":{"docs.example.com":"10.44.0.3","gateway.orbit":"10.44.0.2","hub.orbit":"10.44.0.2","reverb.orbit":"10.44.0.3","shop.alt":"10.44.0.3","shop.example.net":"10.44.0.4"},"suffixes":{"dev":"10.44.0.3","dev.orbit":"10.44.0.3","gw.orbit":"10.44.0.2","member":"10.44.0.5","member.orbit":"10.44.0.5","router":"10.44.0.4","router.orbit":"10.44.0.4","test":"10.44.0.4"},"requesters":{"10.44.0.2":"gw","10.44.0.3":"dev","10.44.0.4":"router","10.44.0.5":"member","10.44.0.9":"prod-1"},"overrides":{}}"#
        );
        assert!(z.validate().is_ok());
        assert!(z.requesters.keys().all(IpAddr::is_ipv4));
    }

    #[test]
    fn ordinary_host_named_hub_cannot_be_mistaken_for_a_role_derived_answer() {
        // An ordinary role-less host literally named `gateway` under domain `orbit` cannot claim `gateway.orbit`:
        // without a serving host the name is absent.
        let masked = build(&Facts {
            domain: "orbit".into(),
            nodes: vec![
                node("gateway", "10.44.0.7", &[]),
                node("vpn", "10.44.0.1", &[("vpn", "active")]),
                node("services", "10.44.0.20", &[("websocket", "active")]),
            ],
            ..Facts::default()
        });
        assert!(!masked.records.contains_key("gateway.orbit"));
        assert_eq!(masked.suffixes["vpn.orbit"], ip("10.44.0.1"));
        assert_eq!(masked.records["reverb.orbit"], ip("10.44.0.20"));

        // With a distinct domain (`mesh`), ordinary host answers (`<node>.mesh`) stay separate from the platform
        // answers (`reverb.orbit`, `gateway.orbit`), and only the roleless serving host answers `gateway.orbit`.
        let split = build(&Facts {
            domain: "mesh".into(),
            nodes: vec![
                node("gateway", "10.44.0.7", &[]),
                node("control-host", "10.44.0.8", &[]),
                node("vpn", "10.44.0.1", &[("vpn", "active")]),
                node("services", "10.44.0.20", &[("websocket", "active")]),
                node("beast", "10.44.0.5", &[("app-dev", "active")]),
            ],
            clusters: vec![ClusterAnswer {
                cluster_id: 1,
                tld: Some("lab".into()),
                names: vec!["app.internal".into()],
                router_address: ip("10.44.0.20"),
            }],
            serving: Some(Serving {
                node: "control-host".into(),
                address: None,
            }),
            ..Facts::default()
        });
        assert_eq!(split.suffixes["gateway.mesh"], ip("10.44.0.7"));
        assert_eq!(split.suffixes["control-host.mesh"], ip("10.44.0.8"));
        assert_eq!(split.suffixes["vpn.mesh"], ip("10.44.0.1"));
        assert_eq!(split.suffixes["services.mesh"], ip("10.44.0.20"));
        assert_eq!(split.suffixes["beast.mesh"], ip("10.44.0.5"));
        assert_eq!(split.records["reverb.orbit"], ip("10.44.0.20"));
        assert_eq!(split.records["gateway.orbit"], ip("10.44.0.8"));
        assert_eq!(split.suffixes["lab"], ip("10.44.0.20"));
        assert_eq!(split.records["app.internal"], ip("10.44.0.20"));
        assert!(split.overrides.is_empty());

        // An active `gateway` role confers no `gateway.orbit`: the serving host answers it, even over a colliding
        // ordinary host record named `gateway` on domain `orbit`.
        let facts = |serving: Option<&str>| Facts {
            domain: "orbit".into(),
            nodes: vec![
                node("gateway", "10.44.0.7", &[]),
                node("control", "10.44.0.9", &[("gateway", "active")]),
                node("hub", "10.44.0.10", &[]),
            ],
            serving: serving.map(|node| Serving {
                node: node.into(),
                address: None,
            }),
            ..Facts::default()
        };
        let role_only = build(&facts(None));
        assert_eq!(role_only.suffixes["control.orbit"], ip("10.44.0.9"));
        assert!(!role_only.records.contains_key("gateway.orbit"));
        assert_eq!(
            build(&facts(Some("hub"))).records["gateway.orbit"],
            ip("10.44.0.10")
        );
    }

    /// `mailpit.orbit` on the holder `services` (10.44.0.17), member of the active Cluster `cluster`, where everything
    /// else that can claim the suffix or the name points at `beast` (10.44.0.3).
    fn mailpit_zone(
        cluster: Option<i64>,
        clusters: Vec<ClusterAnswer>,
        direct: Vec<DirectAnswer>,
    ) -> Zone {
        build(&Facts {
            domain: "mesh".into(),
            nodes: vec![
                node("beast", "10.44.0.3", &[("app-dev", "active")]),
                node("ingress", "10.44.0.16", &[("ingress", "active")]),
                node("services", "10.44.0.17", &[("mail-dev", "active")]),
            ],
            managed: vec![ManagedRoute {
                domain: "mailpit.orbit".into(),
                node: "services".into(),
                cluster,
            }],
            clustered_nodes: cluster.map(|_| "services".to_owned()).into_iter().collect(),
            imported: [
                ("suffix", "orbit", ""),
                ("record", "mailpit.orbit", ""),
                ("record", "mailpit.orbit", "beast"),
            ]
            .map(|(kind, name, requester)| Imported {
                kind: kind.into(),
                name: name.into(),
                address: ip("10.44.0.3"),
                requester: requester.into(),
            })
            .into(),
            clusters,
            direct,
            ..Facts::default()
        })
    }

    fn routed(cluster_id: i64, tld: Option<&str>, names: &[&str], router: &str) -> ClusterAnswer {
        ClusterAnswer {
            cluster_id,
            tld: tld.map(Into::into),
            names: names.iter().map(|&n| n.into()).collect(),
            router_address: ip(router),
        }
    }

    fn proved(cluster_id: i64, name: &str, address: &str) -> DirectAnswer {
        DirectAnswer {
            cluster_id,
            names: vec![DirectName {
                name: name.into(),
                address: ip(address),
            }],
        }
    }

    #[test]
    fn a_clustered_fleet_mailpit_answers_its_clusters_router_over_every_wildcard() {
        let own = || routed(2, None, &["mailpit.orbit", "vault.orbit"], "10.44.0.16");
        let dev = || routed(1, Some("orbit"), &["*.orbit"], "10.44.0.3");
        for (clusters, direct) in [
            (vec![own()], vec![]),
            (vec![dev(), own()], vec![]),
            (vec![own(), dev()], vec![]),
            (vec![own()], vec![proved(1, "*.orbit", "10.44.0.3")]),
        ] {
            let zone = mailpit_zone(Some(2), clusters, direct);
            assert_eq!(zone.suffixes["orbit"], ip("10.44.0.3"));
            assert_eq!(zone.records["mailpit.orbit"], ip("10.44.0.16"));
            assert!(zone.overrides.is_empty(), "{:?}", zone.overrides);
        }
        // In direct mode the owner the Cluster proved answers.
        let zone = mailpit_zone(
            Some(2),
            vec![dev()],
            vec![proved(2, "mailpit.orbit", "10.44.0.17")],
        );
        assert_eq!(zone.records["mailpit.orbit"], ip("10.44.0.17"));
    }

    #[test]
    fn an_unclustered_fleet_mailpit_answers_its_holder_over_every_wildcard() {
        for (clusters, direct) in [
            (vec![], vec![]),
            (vec![routed(1, Some("orbit"), &[], "10.44.0.3")], vec![]),
            (vec![], vec![proved(1, "*.orbit", "10.44.0.3")]),
        ] {
            let zone = mailpit_zone(None, clusters, direct);
            assert_eq!(zone.suffixes["orbit"], ip("10.44.0.3"));
            assert_eq!(zone.records["mailpit.orbit"], ip("10.44.0.17"));
            assert!(zone.overrides.is_empty(), "{:?}", zone.overrides);
        }
    }

    /// A Cluster that answers nothing for the name withholds it: the member's address is not proved, and no suffix that
    /// points at the member, another Cluster's claim or a proof for an earlier holder stands in. The answers are the ones
    /// both DNS servers give.
    #[test]
    fn a_clustered_fleet_mailpit_without_a_cluster_answer_does_not_resolve() {
        use orbit_vpn_zone::Answer;

        let holder = ip("10.44.0.17");
        let askers = [ip("10.44.0.3"), ip("10.44.0.16"), ip("10.44.0.99")].map(IpAddr::V4);
        let zone = |clusters, direct| {
            build(&Facts {
                domain: "mesh".into(),
                nodes: vec![
                    node("beast", "10.44.0.3", &[("app-dev", "active")]),
                    node("ingress", "10.44.0.16", &[("ingress", "active")]),
                    node("services", "10.44.0.17", &[("mail-dev", "active")]),
                ],
                managed: vec![ManagedRoute {
                    domain: "mailpit.orbit".into(),
                    node: "services".into(),
                    cluster: Some(2),
                }],
                // Everyone's suffix points at the holder, and `beast` has its own answers that do too.
                imported: [
                    ("suffix", "orbit", ""),
                    ("suffix", "orbit", "beast"),
                    ("record", "mailpit.orbit", "beast"),
                ]
                .map(|(kind, name, requester)| Imported {
                    kind: kind.into(),
                    name: name.into(),
                    address: holder,
                    requester: requester.into(),
                })
                .into(),
                clusters,
                direct,
                ..Facts::default()
            })
        };
        for (clusters, direct) in [
            (vec![], vec![]),
            (
                vec![routed(2, None, &["vault.orbit"], "10.44.0.16")],
                vec![],
            ),
            (
                vec![routed(1, None, &["mailpit.orbit"], "10.44.0.3")],
                vec![],
            ),
            (vec![], vec![proved(2, "mailpit.orbit", "10.44.0.3")]),
        ] {
            let zone = zone(clusters, direct);
            for asker in askers {
                assert_eq!(zone.answer("mailpit.orbit", true, asker), Answer::NoData);
                assert_eq!(
                    zone.answer("other.orbit", true, asker),
                    Answer::Address(holder)
                );
            }
        }
        for (clusters, direct, serving) in [
            (
                vec![routed(2, None, &["mailpit.orbit"], "10.44.0.16")],
                vec![],
                ip("10.44.0.16"),
            ),
            (
                vec![],
                vec![proved(2, "mailpit.orbit", "10.44.0.17")],
                holder,
            ),
        ] {
            let zone = zone(clusters, direct);
            for asker in askers {
                assert_eq!(
                    zone.answer("mailpit.orbit", true, asker),
                    Answer::Address(serving)
                );
            }
        }
    }

    #[test]
    fn only_websocket_roles_carry_a_role_answer() {
        assert_eq!(role_answer("hub", "gateway"), None);
        assert_eq!(
            role_answer("hub", "websocket"),
            Some(("record", "reverb.orbit"))
        );
        assert_eq!(role_answer("hub", "app-dev"), Some(("suffix", "hub")));
    }

    #[test]
    fn the_hub_answer_is_the_serving_address_else_its_vpn_address() {
        let listener = |ip: &str| Some(std::net::SocketAddr::new(ip.parse().unwrap(), 8080));
        let configured = serving(Some("hub"), listener("10.44.0.12"));
        assert_eq!(
            hub_answer(configured.as_ref(), |_| unreachable!(
                "a configured address wins"
            )),
            Some(ip("10.44.0.12"))
        );
        let unaddressed = serving(Some("hub"), listener("fd00::2"));
        assert_eq!(unaddressed.as_ref().unwrap().address, None);
        assert_eq!(
            hub_answer(unaddressed.as_ref(), |node| (node == "hub")
                .then(|| ip("10.44.0.2"))),
            Some(ip("10.44.0.2"))
        );
        assert_eq!(serving(None, listener("10.44.0.12")), None);
        assert_eq!(hub_answer(None, |_| Some(ip("10.44.0.2"))), None);
        // The zone answers it with the same address.
        let mut f = facts();
        f.serving = configured;
        assert_eq!(build(&f).records[HUB_NAME], ip("10.44.0.12"));
    }
}
