//! Private DNS: the vpn node's `vpn.converge` input, built whole from Gateway state, and its publication.
//!
//! The vpn node runs the WireGuard hub and serves the private zone (`dev/vpn-contract.md`). Its input is always the
//! whole state, so this is the one place that builds it: the hub address and port, every other node with a WireGuard
//! key and address as a peer, and the zone.
//!
//! The zone follows Orbit's rules (`DevelopmentDnsConfigRenderer`, `ClusterRouterDnsSelection`, ADR 0248, Recall
//! `orbit-private-dns-by-tld`):
//! - an active Cluster with a TLD and a serving Router answers the TLD, and every name below it, with the Router's
//!   WireGuard address;
//! - each private Route answers with the WireGuard address of the node that serves it, or of its Cluster's Router when
//!   it is a Cluster Route; a record its suffix already answers the same way is left out;
//! - an active member with a LAN address gets the Router's LAN address for the TLD and for each Cluster Route outside
//!   it (an override keyed by the member, found through its WireGuard address as the requester).
//!
//! Left for the vpn family: Node TLDs (Omega nodes have none yet), `gateway.orbit`, `reverb.orbit` and the other
//! platform names, and the one-time import of the old catalog.

use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;
use std::time::Duration;

use orbit_proto::action;
use serde_json::{Value, json};

use crate::{
    AppState,
    db::{
        self,
        clusters::{Cluster, DnsNode, PrivateRoute},
    },
    operations::{self, JobResult},
};

/// The DNS answers' TTL is 30 s, so a change has reached every cache once this has passed (Orbit's DNS grace).
pub const GRACE: Duration = Duration::from_secs(31);

/// The WireGuard hub's address with the VPN prefix (`ORBIT_VPN_ADDRESS`, default `10.6.0.1/24`) and its port
/// (`ORBIT_VPN_PORT`, default 51820).
#[derive(Debug, Clone, PartialEq)]
pub struct VpnSettings {
    pub address: Ipv4Addr,
    pub prefix: u8,
    pub listen_port: u16,
}

impl Default for VpnSettings {
    fn default() -> Self {
        Self {
            address: Ipv4Addr::new(10, 6, 0, 1),
            prefix: 24,
            listen_port: 51820,
        }
    }
}

impl VpnSettings {
    pub fn parse(address: &str, port: &str) -> Result<Self, String> {
        let (ip, prefix) = address.split_once('/').ok_or(
            "ORBIT_VPN_ADDRESS must be an IPv4 address with a prefix, such as 10.6.0.1/24",
        )?;
        let address: Ipv4Addr = ip
            .parse()
            .map_err(|_| "ORBIT_VPN_ADDRESS must start with an IPv4 address")?;
        let prefix: u8 = prefix
            .parse()
            .ok()
            .filter(|p| (8..=30).contains(p))
            .ok_or("ORBIT_VPN_ADDRESS needs a prefix from 8 to 30")?;
        let listen_port: u16 = port
            .parse()
            .ok()
            .filter(|p| *p > 0)
            .ok_or("ORBIT_VPN_PORT must be a port from 1 to 65535")?;
        Ok(Self {
            address,
            prefix,
            listen_port,
        })
    }

    /// The VPN subnet, such as `10.6.0.0/24`.
    pub fn subnet(&self) -> String {
        let mask = u32::MAX << (32 - u32::from(self.prefix));
        format!(
            "{}/{}",
            Ipv4Addr::from(u32::from(self.address) & mask),
            self.prefix
        )
    }
}

/// Whether a Route is a Cluster Route of `cluster`: a private Route served by a member of an active Cluster with a
/// serving Router. Custom proxy Routes take Cluster scope too: the Router forwards to the member's Caddy, which still
/// proxies to the node-local upstream (Orbit kept them on their node).
pub fn is_cluster_route(route: &PrivateRoute, cluster: &Cluster) -> bool {
    cluster.is_active() && cluster.serving_router().is_some() && cluster.nodes.contains(&route.node)
}

/// What the zone is built from.
pub struct Fleet {
    pub nodes: Vec<DnsNode>,
    pub routes: Vec<PrivateRoute>,
    pub clusters: Vec<Cluster>,
}

impl Fleet {
    pub async fn load() -> db::Result<Self> {
        Ok(Self {
            nodes: db::clusters::dns_nodes().await?,
            routes: db::clusters::private_routes().await?,
            clusters: db::clusters::list().await?,
        })
    }

    fn node(&self, name: &str) -> Option<&DnsNode> {
        self.nodes.iter().find(|n| n.name == name)
    }

    /// The node that holds the active vpn role.
    pub fn hub(&self) -> Result<&DnsNode, String> {
        let mut hubs = self
            .nodes
            .iter()
            .filter(|n| n.roles.iter().any(|r| r == "vpn"));
        let hub = hubs.next().ok_or(
            "private_dns.unavailable: no node holds an active vpn role, so no private DNS answers a Cluster's names",
        )?;
        if let Some(other) = hubs.next() {
            return Err(format!(
                "private_dns.unavailable: both {} and {} hold the vpn role",
                hub.name, other.name
            ));
        }
        Ok(hub)
    }
}

/// The most specific suffix of `name` in `suffixes`.
fn suffix_answer<'a>(name: &str, suffixes: &'a BTreeMap<String, String>) -> Option<&'a String> {
    let mut rest = name;
    loop {
        if let Some(ip) = suffixes.get(rest) {
            return Some(ip);
        }
        rest = rest.split_once('.')?.1;
    }
}

fn in_tld(domain: &str, tld: &str) -> bool {
    domain == tld || domain.ends_with(&format!(".{tld}"))
}

/// The zone: `{"records", "suffixes", "requesters", "overrides"}`.
pub fn zone(fleet: &Fleet) -> Value {
    let wireguard = |node: &str| fleet.node(node).and_then(|n| n.wireguard_ip.clone());
    let mut suffixes = BTreeMap::new();
    let mut overrides: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut records = BTreeMap::new();
    for c in fleet.clusters.iter().filter(|c| c.is_active()) {
        let Some(router) = c.serving_router().and_then(|r| fleet.node(r)) else {
            continue;
        };
        let Some(router_wireguard) = router.wireguard_ip.clone() else {
            continue;
        };
        let mut lan_names = Vec::new();
        if let Some(tld) = &c.tld {
            suffixes.insert(tld.clone(), router_wireguard.clone());
            lan_names.push(tld.clone());
        }
        for r in fleet.routes.iter().filter(|r| is_cluster_route(r, c)) {
            records.insert(r.domain.clone(), router_wireguard.clone());
            if !c.tld.as_deref().is_some_and(|tld| in_tld(&r.domain, tld)) {
                lan_names.push(r.domain.clone());
            }
        }
        if let Some(router_lan) = &router.lan_ip {
            for member in c.nodes.iter().filter_map(|m| fleet.node(m)) {
                if member.lan_ip.is_some() && member.wireguard_ip.is_some() {
                    let answers = overrides.entry(member.name.clone()).or_default();
                    for name in &lan_names {
                        answers.insert(name.clone(), router_lan.clone());
                    }
                }
            }
        }
    }
    for r in &fleet.routes {
        if records.contains_key(&r.domain) {
            continue;
        }
        if let Some(ip) = wireguard(&r.node) {
            records.insert(r.domain.clone(), ip);
        }
    }
    // A record its most specific suffix answers the same way, for everyone, adds nothing.
    let overridden: BTreeSet<&String> = overrides.values().flat_map(BTreeMap::keys).collect();
    records
        .retain(|name, ip| overridden.contains(name) || suffix_answer(name, &suffixes) != Some(ip));
    let requesters: BTreeMap<String, String> = fleet
        .nodes
        .iter()
        .filter_map(|n| Some((n.wireguard_ip.clone()?, n.name.clone())))
        .collect();
    json!({"records": records, "suffixes": suffixes, "requesters": requesters, "overrides": overrides})
}

/// The whole `vpn.converge` input: the hub, its peers and the zone.
pub fn input(fleet: &Fleet, vpn: &VpnSettings) -> Result<(String, Value), String> {
    let hub = fleet.hub()?;
    let peers: Vec<Value> = fleet
        .nodes
        .iter()
        .filter(|n| n.name != hub.name)
        .filter_map(|n| {
            Some(json!({"name": n.name, "public_key": n.wireguard_public_key.as_ref()?, "address": n.wireguard_ip.as_ref()?}))
        })
        .collect();
    Ok((
        hub.name.clone(),
        json!({
            "address": format!("{}/{}", vpn.address, vpn.prefix),
            "listen_port": vpn.listen_port,
            "peers": peers,
            "dns": zone(fleet),
        }),
    ))
}

/// Sends the vpn node the whole state. The agent answers once its DNS server serves the new zone.
pub async fn publish(state: &AppState) -> JobResult {
    let fleet = Fleet::load().await.map_err(|e| {
        tracing::error!(%e, "load the private DNS state");
        "database error".to_string()
    })?;
    let (hub, input) = input(&fleet, &state.vpn)?;
    let out = operations::send_action(state, &hub, action::VPN_CONVERGE, input).await?;
    Ok(json!({"node": hub, "dns": out["dns"]}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn node(name: &str, lan: Option<&str>, wg: Option<&str>, roles: &[&str]) -> DnsNode {
        DnsNode {
            name: name.into(),
            lan_ip: lan.map(Into::into),
            wireguard_ip: wg.map(Into::into),
            wireguard_public_key: wg.map(|_| format!("{name}-key")),
            roles: roles.iter().map(|r| (*r).to_owned()).collect(),
        }
    }

    fn route(id: i64, domain: &str, node: &str) -> PrivateRoute {
        PrivateRoute {
            id,
            domain: domain.into(),
            node: node.into(),
        }
    }

    fn cluster(state: &str, router_status: &str) -> Cluster {
        Cluster {
            id: 1,
            name: "lab".into(),
            tld: Some("test".into()),
            state: state.into(),
            router: Some("router".into()),
            router_status: Some(router_status.into()),
            retiring_router: None,
            old_orbit_upstream: None,
            transition: None,
            nodes: vec!["router".into(), "m1".into(), "m2".into()],
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn fleet(c: Cluster) -> Fleet {
        Fleet {
            nodes: vec![
                node("hub", None, Some("10.6.0.1"), &["vpn"]),
                node(
                    "router",
                    Some("192.168.6.20"),
                    Some("10.6.0.7"),
                    &["app-dev"],
                ),
                node("m1", Some("192.168.6.30"), Some("10.6.0.8"), &["app-dev"]),
                node("m2", None, Some("10.6.0.9"), &["app-dev"]),
                node(
                    "other",
                    Some("192.168.6.50"),
                    Some("10.6.0.10"),
                    &["app-dev"],
                ),
            ],
            routes: vec![
                route(1, "shop.test", "m1"),
                route(2, "blog.omega", "m2"),
                route(3, "mail.test", "m1"),
                route(4, "own.omega", "other"),
            ],
            clusters: vec![c],
        }
    }

    #[test]
    fn an_active_cluster_answers_its_names_with_the_router() {
        let z = zone(&fleet(cluster("active", "active")));
        assert_eq!(z["suffixes"], json!({"test": "10.6.0.7"}));
        // shop.test and the custom proxy mail.test are answered by the suffix; blog.omega lies outside the TLD; a
        // non-member's Route keeps its node.
        assert_eq!(
            z["records"],
            json!({"blog.omega": "10.6.0.7", "own.omega": "10.6.0.10"})
        );
        // Members with a LAN address get the Router's LAN address; m2 has none, the non-member gets nothing.
        assert_eq!(
            z["overrides"],
            json!({
                "m1": {"blog.omega": "192.168.6.20", "test": "192.168.6.20"},
                "router": {"blog.omega": "192.168.6.20", "test": "192.168.6.20"},
            })
        );
        assert_eq!(z["requesters"]["10.6.0.8"], "m1");
    }

    #[test]
    fn an_inactive_cluster_or_one_without_a_serving_router_answers_nothing() {
        for c in [cluster("inactive", "active"), cluster("active", "pending")] {
            let z = zone(&fleet(c));
            assert_eq!(z["suffixes"], json!({}));
            assert_eq!(z["overrides"], json!({}));
            assert_eq!(z["records"]["shop.test"], "10.6.0.8");
            assert_eq!(z["records"]["blog.omega"], "10.6.0.9");
            assert_eq!(z["records"]["mail.test"], "10.6.0.8");
        }
    }

    #[test]
    fn the_input_holds_every_peer_but_the_hub() {
        let f = fleet(cluster("active", "active"));
        let (hub, input) = input(&f, &VpnSettings::default()).unwrap();
        assert_eq!(hub, "hub");
        assert_eq!(input["address"], "10.6.0.1/24");
        assert_eq!(input["listen_port"], 51820);
        let peers: Vec<&str> = input["peers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].as_str().unwrap())
            .collect();
        assert_eq!(peers, ["router", "m1", "m2", "other"]);
        let mut f = f;
        f.nodes.retain(|n| n.name != "hub");
        assert!(
            super::input(&f, &VpnSettings::default())
                .unwrap_err()
                .starts_with("private_dns.unavailable")
        );
    }

    #[test]
    fn vpn_settings_parse() {
        let v = VpnSettings::parse("10.6.0.1/24", "51820").unwrap();
        assert_eq!(v, VpnSettings::default());
        assert_eq!(v.subnet(), "10.6.0.0/24");
        assert!(VpnSettings::parse("10.6.0.1", "51820").is_err());
        assert!(VpnSettings::parse("10.6.0.1/31", "51820").is_err());
        assert!(VpnSettings::parse("10.6.0.1/24", "0").is_err());
    }
}
