//! WireGuard peer and private DNS state sent by the Hub to the fleet.
//!
//! Two publishers, each with its own lock and applied state:
//!
//! - The WireGuard publisher sends `vpn.converge` to the `vpn` hub ([`publish_claimed`]) and the peer policy to every
//!   node.
//! - The DNS publisher sends the canonical zone ([`canonical_zone`]) to the active `dns` role holder in `dns.converge`
//!   ([`publish_dns_to`]), for its WireGuard address and its recorded `lan_ip`. Its applied state is keyed by the
//!   destination, the listen addresses, the zone and the agent release, and the digest the agent answers must be the
//!   one the Hub expects.
//!
//! An agent that has not reported the `dns.converge` capability still gets the zone inside `vpn.converge` when it is
//! both hub and `dns` holder, so no node loses private DNS during a rolling upgrade.

mod address;
pub use orbit_hub_core::vpn_zone as zone;

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr};
use std::num::NonZeroU16;

use chrono::Utc;
use futures::future::join_all;
use orbit_proto::action;
use orbit_proto::firewall::{ClusterLanAllow, ClusterLanProtocol, ClusterLanRules};
use orbit_proto::lan_route::{LanPeer, WireGuardLanPeers};
use orbit_proto::role_settings::{DEFAULT_CADDY_HTTP_PORT, DEFAULT_CADDY_HTTPS_PORT};
use orbit_proto::state::wireguard_peer_input_digest;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    AppState,
    converge::NodeStates,
    db::{self, Operation, vpn as store},
    locks::{Claim, Key, ResourceKind},
    operations::{self, JobError, JobResult, db_err},
};
pub use address::HubAddress;
pub(crate) use address::valid_endpoint;

pub const KIND: &str = "vpn.converge";
pub const MAX_PEERS: usize = 4096;
pub const MAX_DOMAINS: usize = 512;

struct Hub {
    node: db::Node,
    address: HubAddress,
    settings: store::Settings,
}

impl Hub {
    fn endpoint(&self) -> String {
        self.settings.endpoint.clone().unwrap_or_else(|| {
            let host = &self.node.host;
            let port = self.settings.listen_port;
            if host.parse::<std::net::Ipv6Addr>().is_ok() {
                format!("[{host}]:{port}")
            } else {
                format!("{host}:{port}")
            }
        })
    }
}

/// One snapshot at a time. Later sends always read the latest committed records.
pub async fn claim(state: &AppState) -> Claim {
    state
        .locks
        .claim([Key::new(ResourceKind::VpnSend, "hub")], None)
        .await
        .expect("an untimed VPN claim waits until free")
}

async fn hub() -> db::Result<Option<Hub>> {
    let Some(settings) = store::settings().await? else {
        return Ok(None);
    };
    let Some(name) = store::active_hub().await? else {
        return Ok(None);
    };
    if settings
        .hub_node
        .as_ref()
        .is_some_and(|expected| expected != &name)
    {
        return Ok(None);
    }
    let Some(node) = db::get_node(&name).await? else {
        return Ok(None);
    };
    let address = settings
        .address
        .parse::<HubAddress>()
        .map_err(|()| laravel::Error::msg("invalid stored hub address"))?;
    Ok(Some(Hub {
        node,
        address,
        settings,
    }))
}

#[derive(Serialize)]
struct HubInput {
    address: String,
    listen_port: u16,
    peers: Vec<store::Peer>,
    /// Only for a hub that is the `dns` holder and has not reported `dns.converge`: the older agent's DNS path.
    #[serde(skip_serializing_if = "Option::is_none")]
    dns: Option<zone::Zone>,
}

#[derive(Serialize)]
struct PeerInput {
    address: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    listen_port: Option<u16>,
    #[serde(flatten)]
    policy: PeerPolicy,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    lan_peers: Vec<LanPeer>,
}

#[derive(Serialize)]
struct PeerPolicy {
    hub: PeerHub,
    dns: PeerDns,
}

#[derive(Serialize)]
struct PeerHub {
    public_key: String,
    endpoint: String,
    allowed_ips: String,
}

#[derive(Serialize)]
struct PeerDns {
    server: Ipv4Addr,
    domains: Vec<String>,
    /// Only for a node whose resolver is the `dns` holder's `lan_ip`: the proof that it answers there.
    #[serde(skip_serializing_if = "Option::is_none")]
    check: Option<PeerDnsCheck>,
}

/// The names the peer resolves after applying its policy (`peer_dns::check` on the agent).
#[derive(Serialize)]
struct PeerDnsCheck {
    /// Must resolve through the WireGuard link's resolver: the `dns` holder's own name.
    private: String,
    /// Must resolve outside the link: private resolution never becomes the peer's default route.
    public: String,
}

/// A public name the peer resolves outside the tunnel after a `lan_ip` resolver is applied.
const PUBLIC_CHECK_NAME: &str = "example.com";

#[derive(Deserialize)]
struct HubReply {
    wireguard: KeyReply,
    #[serde(default)]
    dns: Option<DnsReply>,
}

#[derive(Deserialize)]
struct KeyReply {
    public_key: String,
}

#[derive(Deserialize)]
struct DnsReply {
    digest: String,
}

struct Desired {
    peers: Vec<store::Peer>,
    zone: zone::Zone,
    domains: Vec<String>,
    /// Non-hub Cluster members with a private `lan_ip`: each gets the fleet's fixed WireGuard listen port.
    lan_listen_nodes: BTreeSet<String>,
    /// Reciprocal LAN WireGuard peers per Cluster member where both nodes have a `lan_ip`.
    lan_peers: BTreeMap<String, Vec<LanPeer>>,
    /// Inbound LAN allow rules per Cluster member with a `lan_ip` (WireGuard UDP from cluster peers, Caddy TCP from
    /// cluster Router).
    cluster_lan_allows: BTreeMap<String, Vec<ClusterLanAllow>>,
}

impl Desired {
    fn lan_input(&self, node: &str, port: u16) -> (Option<u16>, Vec<LanPeer>) {
        let listen_port = self.lan_listen_nodes.contains(node).then_some(port);
        let peers = self.lan_peers.get(node).cloned().unwrap_or_default();
        (listen_port, peers)
    }

    fn macos_order(&self, node: &db::Node, port: u16) -> WireGuardLanPeers {
        let (listen_port, lan_peers) = self.lan_input(&node.name, port);
        WireGuardLanPeers {
            lan_ip: node.lan_ip.as_deref().and_then(crate::lan::private_host),
            listen_port,
            lan_peers,
        }
    }
}

fn macos_order_eligible(state: &AppState, hub: &Hub, node: &db::Node, removing: bool) -> bool {
    node.agent
        && node.platform == "macos"
        && node.wireguard_ip.is_some()
        && !state.is_serving_node(&node.name)
        && state.presence.is_online(&node.name)
        && hub.node.name != node.name
        && !removing
}

/// The Hub's serving host (`ORBIT_SERVING_NODE` at `ORBIT_SERVING_ADDRESS`), independent of the VPN hub.
pub fn serving(state: &AppState) -> Option<zone::Serving> {
    zone::serving(state.serving_node.as_deref(), state.node_http_address)
}

/// The private destination the zone answers the Hub's names ([`zone::HUB_NAMES`]) with ([`zone::hub_answer`]): what a Node's private
/// route should resolve to.
pub async fn hub_destination(state: &AppState) -> db::Result<Option<Ipv4Addr>> {
    let Some(serving) = serving(state) else {
        return Ok(None);
    };
    if let Some(address) = serving.address {
        return Ok(Some(address));
    }
    let node = db::get_node(&serving.node).await?;
    Ok(zone::hub_answer(Some(&serving), |_| {
        node.and_then(|n| n.wireguard_ip?.parse().ok())
    }))
}

/// The canonical zone and the records it came from, read in one snapshot.
struct ZoneSnapshot {
    zone: zone::Zone,
    nodes: Vec<db::Node>,
    imported_peers: Vec<store::Peer>,
    routes: Vec<store::PrivateRoute>,
    clusters: Vec<db::clusters::Cluster>,
}

/// The canonical private DNS zone, the one both publishers send: the Hub's names from the serving identity, node and
/// imported records, private Routes, requester LAN overrides, Router answers and direct-cluster answers.
pub async fn canonical_zone(
    settings: &store::Settings,
    serving: Option<zone::Serving>,
) -> db::Result<zone::Zone> {
    Ok(zone_snapshot(settings, serving).await?.zone)
}

async fn zone_snapshot(
    settings: &store::Settings,
    serving: Option<zone::Serving>,
) -> db::Result<ZoneSnapshot> {
    let mut nodes = db::list_nodes(None, usize::MAX >> 1).await?;
    let removing = store::removing_nodes().await?;
    nodes.retain(|node| !removing.contains(&node.name));
    let imported_peers = store::peers().await?;
    let routes = store::private_routes().await?;
    let clusters = db::clusters::list().await?;
    // A member of an active Cluster answers its private names only through the Cluster's stored answers: its Router's,
    // or the proved direct answers `cluster:mode:set` recorded. Without either (no Router, a failed or forcibly
    // cleared one), its Routes publish nothing rather than an unproved direct route.
    let routed_members = cluster_members(&clusters);
    let answers = store::cluster_answers().await?;
    let direct = store::direct_answers().await?;
    let dns = zone::build(&zone::Facts {
        domain: settings.domain.clone(),
        nodes: nodes
            .iter()
            .map(|n| zone::NodeFacts {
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
            .filter(|r| !r.fleet_mailpit && !routed_members.contains(&r.node))
            .map(|r| (r.domain.clone(), r.node.clone()))
            .collect(),
        managed: routes
            .iter()
            .filter(|r| r.fleet_mailpit)
            .map(|r| zone::ManagedRoute {
                domain: r.domain.clone(),
                node: r.node.clone(),
                cluster: clusters
                    .iter()
                    .find(|c| c.state == db::clusters::State::Active && c.nodes.contains(&r.node))
                    .map(|c| c.id),
            })
            .collect(),
        clusters: answers,
        direct,
        clustered_nodes: clusters
            .iter()
            .flat_map(|c| c.nodes.iter().cloned())
            .collect(),
        imported: store::imported().await?,
        serving,
    });
    Ok(ZoneSnapshot {
        zone: dns,
        nodes,
        imported_peers,
        routes,
        clusters,
    })
}

async fn desired(
    settings: &store::Settings,
    hub_name: Option<&str>,
    serving: Option<zone::Serving>,
    node_states: Option<&NodeStates>,
) -> db::Result<Desired> {
    let ZoneSnapshot {
        zone: dns,
        nodes,
        mut imported_peers,
        routes,
        clusters,
    } = zone_snapshot(settings, serving).await?;
    let domains = peer_domains(
        [settings.domain.as_str(), "orbit"]
            .into_iter()
            .chain(routes.iter().map(|r| r.domain.as_str()))
            .chain(clusters.iter().filter_map(|c| c.tld.as_deref()))
            .chain(dns.suffixes.keys().map(String::as_str))
            .chain(settings.imported_domains.iter().map(String::as_str)),
    )
    .map_err(laravel::Error::msg)?;
    // Keep an imported peer staged until check-in, but use the bootstrapped key while enrolling.
    let keyed_nodes: BTreeSet<_> = nodes
        .iter()
        .filter(|node| node.wireguard_public_key.is_some())
        .map(|node| node.name.as_str())
        .collect();
    imported_peers.retain(|peer| !keyed_nodes.contains(peer.name.as_str()));
    let subnet = settings
        .address
        .parse::<HubAddress>()
        .ok()
        .map(|hub| hub.subnet);
    let lan_listen_nodes = cluster_lan_listen_nodes(&nodes, &clusters, hub_name);
    let lan_peers = cluster_lan_peers(
        &nodes,
        &clusters,
        hub_name,
        subnet,
        settings.listen_port,
        node_states,
    );
    let departing = db::clusters::departing_nodes().await?;
    let cluster_lan_allows =
        cluster_lan_allows(&nodes, &clusters, &departing, settings.listen_port);
    let peers = imported_peers
        .into_iter()
        .chain(nodes.into_iter().filter_map(|n| {
            if hub_name == Some(n.name.as_str()) {
                return None;
            }
            Some(store::Peer {
                name: n.name,
                public_key: n.wireguard_public_key?,
                address: n.wireguard_ip?.parse().ok()?,
            })
        }))
        .collect();
    Ok(Desired {
        peers,
        zone: dns,
        domains,
        lan_listen_nodes,
        lan_peers,
        cluster_lan_allows,
    })
}

/// Non-hub Cluster members with a valid private `lan_ip`: each needs a fixed WireGuard listen port.
fn cluster_lan_listen_nodes(
    nodes: &[db::Node],
    clusters: &[db::clusters::Cluster],
    hub_name: Option<&str>,
) -> BTreeSet<String> {
    let by_name: BTreeMap<&str, &db::Node> = nodes.iter().map(|n| (n.name.as_str(), n)).collect();
    let mut out = BTreeSet::new();
    for cluster in clusters {
        for member in &cluster.nodes {
            if hub_name == Some(member.as_str()) {
                continue;
            }
            if by_name
                .get(member.as_str())
                .and_then(|n| n.lan_ip.as_deref())
                .and_then(crate::lan::private_host)
                .is_some()
            {
                out.insert(member.clone());
            }
        }
    }
    out
}

/// WireGuard LAN peers for every same-Cluster member with a valid private `lan_ip`, a WireGuard IP
/// inside `subnet`, and a recorded public key. Excludes the VPN hub itself, which is already
/// configured through `hub`.
///
/// Presence gating: a member appears in **other** members' `lan_peers` only while it is on its
/// LAN — always for Linux members, and for macOS (non-Linux) members only while their latest
/// reported `NodeState.lan_addresses` includes their recorded `lan_ip`.
fn cluster_lan_peers(
    nodes: &[db::Node],
    clusters: &[db::clusters::Cluster],
    hub_name: Option<&str>,
    subnet: Option<ipnet::Ipv4Net>,
    listen_port: u16,
    node_states: Option<&NodeStates>,
) -> BTreeMap<String, Vec<LanPeer>> {
    let by_name: BTreeMap<&str, &db::Node> = nodes.iter().map(|n| (n.name.as_str(), n)).collect();
    let mut out = BTreeMap::new();
    for cluster in clusters {
        let mut eligible: Vec<(&str, Ipv4Addr, Ipv4Addr, &str, bool)> = cluster
            .nodes
            .iter()
            .filter_map(|name| {
                if hub_name == Some(name.as_str()) {
                    return None;
                }
                let node = *by_name.get(name.as_str())?;
                let lan = crate::lan::private_host(node.lan_ip.as_deref()?)?;
                let wg: Ipv4Addr = node.wireguard_ip.as_deref()?.parse().ok()?;
                if subnet.is_some_and(|net| !net.contains(&wg)) {
                    return None;
                }
                let key = node.wireguard_public_key.as_deref()?;
                let present_on_lan = node.platform == "linux"
                    || node_states.is_some_and(|states| states.has_lan_address(&node.name, lan));
                Some((node.name.as_str(), lan, wg, key, present_on_lan))
            })
            .collect();
        eligible.sort_unstable_by_key(|(name, _, _, _, _)| *name);
        if eligible.len() < 2 {
            continue;
        }
        for &(name, _, _, _, _) in &eligible {
            let peers: Vec<LanPeer> = eligible
                .iter()
                .filter(|&&(other, _, _, _, other_present)| other != name && other_present)
                .map(|&(other, lan, wg, key, _)| LanPeer {
                    name: other.to_owned(),
                    public_key: key.to_owned(),
                    endpoint: format!("{lan}:{listen_port}"),
                    allowed_ips: format!("{wg}/32"),
                })
                .collect();
            if !peers.is_empty() {
                out.insert(name.to_owned(), peers);
            }
        }
    }
    out
}

/// Inbound LAN allow rules for each Cluster member with a private `lan_ip`:
/// - UDP on `listen_port` from every other Cluster member's `lan_ip`;
/// - TCP on the member's effective Caddy HTTP and HTTPS ports from the Cluster Router's `lan_ip`.
///
/// A node in `departing` (with the Cluster) is no member, but the Router may still bring it visitors: it keeps the TCP
/// rules until its departure ends.
fn cluster_lan_allows(
    nodes: &[db::Node],
    clusters: &[db::clusters::Cluster],
    departing: &[(String, i64)],
    listen_port: u16,
) -> BTreeMap<String, Vec<ClusterLanAllow>> {
    let by_name: BTreeMap<&str, &db::Node> = nodes.iter().map(|n| (n.name.as_str(), n)).collect();
    let mut out: BTreeMap<String, BTreeSet<ClusterLanAllow>> = BTreeMap::new();
    let wg_port = NonZeroU16::new(listen_port);
    for cluster in clusters {
        let members: Vec<(&db::Node, Ipv4Addr)> = cluster
            .nodes
            .iter()
            .filter_map(|name| {
                let node = *by_name.get(name.as_str())?;
                let lan = crate::lan::private_host(node.lan_ip.as_deref()?)?;
                Some((node, lan))
            })
            .collect();
        let routers: Vec<(&str, Ipv4Addr)> = cluster
            .router
            .iter()
            .chain(cluster.retiring_router.iter())
            .filter_map(|name| {
                let node = *by_name.get(name.as_str())?;
                let lan = crate::lan::private_host(node.lan_ip.as_deref()?)?;
                Some((name.as_str(), lan))
            })
            .collect();
        for &(member, _) in &members {
            if let Some(port) = wg_port {
                for &(other, other_lan) in &members {
                    if other.name != member.name {
                        out.entry(member.name.clone())
                            .or_default()
                            .insert(ClusterLanAllow {
                                source: other_lan,
                                protocol: ClusterLanProtocol::Udp,
                                port,
                            });
                    }
                }
            }
        }
        let departing = departing
            .iter()
            .filter(|(_, id)| *id == cluster.id)
            .filter_map(|(name, _)| by_name.get(name.as_str()).copied())
            .filter(|node| {
                node.lan_ip
                    .as_deref()
                    .and_then(crate::lan::private_host)
                    .is_some()
            });
        for member in members.iter().map(|&(member, _)| member).chain(departing) {
            let caddy_http = member
                .settings
                .caddy_http_port
                .unwrap_or(DEFAULT_CADDY_HTTP_PORT);
            let caddy_https = member
                .settings
                .caddy_https_port
                .unwrap_or(DEFAULT_CADDY_HTTPS_PORT);
            for &(router_name, router_lan) in &routers {
                if router_name != member.name {
                    for port in [caddy_http, caddy_https]
                        .into_iter()
                        .filter_map(NonZeroU16::new)
                    {
                        out.entry(member.name.clone())
                            .or_default()
                            .insert(ClusterLanAllow {
                                source: router_lan,
                                protocol: ClusterLanProtocol::Tcp,
                                port,
                            });
                    }
                }
            }
        }
    }
    out.into_iter()
        .map(|(node, allows)| (node, allows.into_iter().collect()))
        .collect()
}

/// The members of active Clusters, whose private Routes only a stored Cluster answer may publish.
fn cluster_members(clusters: &[db::clusters::Cluster]) -> BTreeSet<&String> {
    clusters
        .iter()
        .filter(|cluster| cluster.state == db::clusters::State::Active)
        .flat_map(|cluster| &cluster.nodes)
        .collect()
}

/// The active `dns` holder. Zero or several holders are refused, never replaced by the hub's address.
async fn dns_owner() -> Result<store::DnsOwner, JobError> {
    store::active_dns_owner()
        .await
        .map_err(db_err)?
        .map_err(|error| JobError::coded(error.code(), error.message()))
}

/// The fleet's shared policy. Its resolver is the default one, the `dns` holder's WireGuard address; a node's override
/// is applied in [`peer_input`] only.
fn peer_policy_with_domains(
    hub: &Hub,
    owner: &store::DnsOwner,
    domains: Vec<String>,
) -> Result<PeerPolicy, JobError> {
    let Some(server) = owner
        .wireguard_ip
        .filter(|address| hub.address.subnet.contains(address))
    else {
        return Err(JobError::coded(
            "dns.owner_address_missing",
            format_args!(
                "The dns node {} has no WireGuard address in the VPN network.",
                owner.node
            ),
        ));
    };
    let Some(public_key) = hub.node.wireguard_public_key.clone() else {
        return Err(JobError::coded(
            "vpn.hub_key_unknown",
            "The hub has no recorded public key.",
        ));
    };
    Ok(PeerPolicy {
        hub: PeerHub {
            public_key,
            endpoint: hub.endpoint(),
            allowed_ips: hub.address.subnet.to_string(),
        },
        dns: PeerDns {
            server,
            domains,
            check: None,
        },
    })
}

async fn peer_input(
    hub: &Hub,
    node: &db::Node,
    node_states: Option<&NodeStates>,
) -> Result<Option<Value>, JobError> {
    let Some(address) = node
        .wireguard_ip
        .as_deref()
        .and_then(|a| a.parse::<Ipv4Addr>().ok())
    else {
        return Ok(None);
    };
    if !hub.address.peer(address) {
        return Err(JobError::coded(
            "vpn.peer_address_invalid",
            "The Node address is outside the VPN peer network.",
        ));
    }
    let owner = dns_owner().await?;
    let desired = desired(&hub.settings, Some(&hub.node.name), None, node_states)
        .await
        .map_err(db_err)?;
    let (listen_port, lan_peers) = desired.lan_input(&node.name, hub.settings.listen_port);
    let mut policy = peer_policy_with_domains(hub, &owner, desired.domains)?;
    if let Some(server) = resolver_override(node, &owner)? {
        policy.dns.check = (Some(server) != owner.wireguard_ip).then(|| PeerDnsCheck {
            private: zone::normalize(&format!("{}.{}", owner.node, hub.settings.domain)),
            public: PUBLIC_CHECK_NAME.into(),
        });
        policy.dns.server = server;
    }
    params(PeerInput {
        address: format!("{address}/{}", hub.address.subnet.prefix_len()),
        listen_port,
        policy,
        lan_peers,
    })
    .map(Some)
}

/// The node's stored resolver override, refused unless the active `dns` holder still serves at it: split DNS for
/// Orbit names never goes to an unrelated resolver.
fn resolver_override(
    node: &db::Node,
    owner: &store::DnsOwner,
) -> Result<Option<Ipv4Addr>, JobError> {
    let Some(raw) = node.dns_server_override.as_deref() else {
        return Ok(None);
    };
    match raw.parse::<Ipv4Addr>() {
        Ok(server) if owner.serves(server) => Ok(Some(server)),
        _ => Err(JobError::coded(
            "node.dns_server_override_invalid",
            format_args!(
                "The resolver override {raw} of node {} is not an address of the dns node {}.",
                node.name, owner.node
            ),
        )),
    }
}

/// The resolver of a node without an override: the active `dns` holder's WireGuard address. `None` when no single node
/// holds `dns`.
pub async fn default_resolver() -> db::Result<Option<Ipv4Addr>> {
    Ok(store::active_dns_owner()
        .await?
        .ok()
        .and_then(|owner| owner.wireguard_ip))
}

/// The initial peer configuration for a managed Linux node joining a converged VPN.
pub async fn bootstrap_peer_input(node: &str) -> Result<Option<Value>, JobError> {
    let Some(hub) = hub()
        .await
        .map_err(db_err)?
        .filter(|hub| hub.settings.converged_at.is_some())
    else {
        return Ok(None);
    };
    let Some(node) = db::get_node(node).await.map_err(db_err)? else {
        return Ok(None);
    };
    if !node.agent
        || node.platform != "linux"
        || node.name == hub.node.name
        || node.roles.iter().any(|role| role.role == "vpn")
    {
        return Ok(None);
    }
    let input = peer_input(&hub, &node, None).await?.ok_or_else(|| {
        JobError::coded(
            "vpn.peer_address_invalid",
            "The Node needs an IPv4 address in the VPN peer network.",
        )
    })?;
    Ok(Some(input))
}

/// Remove names that a parent routing domain already covers.
fn peer_domains<'a>(names: impl IntoIterator<Item = &'a str>) -> Result<Vec<String>, String> {
    let names: BTreeSet<_> = names
        .into_iter()
        .map(zone::normalize)
        .filter(|name| zone::valid_name(name))
        .collect();
    let domains: Vec<_> = names
        .iter()
        .filter(|name| {
            let mut tail = name.as_str();
            while let Some((_, parent)) = tail.split_once('.') {
                if names.contains(parent) {
                    return false;
                }
                tail = parent;
            }
            true
        })
        .cloned()
        .collect();
    if domains.len() > MAX_DOMAINS {
        return Err(format!(
            "vpn.peer_dns_policy_invalid: more than {MAX_DOMAINS} routing domains"
        ));
    }
    Ok(domains)
}

pub async fn view(state: &AppState) -> db::Result<serde_json::Value> {
    let serving = serving(state);
    db::transaction(async |_| {
        let Some(settings) = store::settings().await? else {
            return Ok(serde_json::Value::Null);
        };
        let hub = hub().await?;
        let name = hub
            .as_ref()
            .map(|h| h.node.name.as_str())
            .or(settings.hub_node.as_deref());
        let desired = desired(&settings, name, serving, Some(&state.node_states)).await?;
        Ok(json!({
            "address": settings.address,
            "listen_port": settings.listen_port,
            "endpoint": hub.as_ref().map(Hub::endpoint).or(settings.endpoint),
            "domain": settings.domain,
            "hub": name,
            "peers": desired.peers,
            "lan_peers": desired.lan_peers,
            "peer_dns_domains": desired.domains,
            "dns": desired.zone,
            "zone_digest": settings.zone_digest,
            "converged_at": settings.converged_at,
        }))
    })
    .await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Push {
    Changed,
    Repair,
    Explicit,
}

impl Push {
    /// How a push converges each peer: an explicit one resends the full input, an automatic one skips a peer whose
    /// fresh report already shows it.
    fn peer_mode(self) -> PeerConverge {
        if self == Push::Explicit {
            PeerConverge::Full
        } else {
            PeerConverge::IfChanged
        }
    }
}

/// Automatic pushes are gated by the first acknowledged explicit VPN converge.
/// Takes `claim_dns` before `claim` (`hub`) so a legacy hub that carries private DNS inside `vpn.converge` never
/// interleaves between a `cluster_dns_*` write and its publication.
async fn publish_hub(state: &AppState, push: Push) -> JobResult {
    let _dns = claim_dns(state).await;
    publish_hub_under_dns(state, push).await
}

async fn publish_hub_under_dns(state: &AppState, push: Push) -> JobResult {
    let _claim = claim(state).await;
    publish_claimed(state, push).await
}

/// Authorizes a newly bootstrapped peer on the hub before its first heartbeat.
pub async fn publish_hub_changed(state: &AppState) -> JobResult {
    publish_hub(state, Push::Changed).await
}

async fn publish_claimed(state: &AppState, push: Push) -> JobResult {
    let snapshot = db::transaction(async |_| {
        let Some(hub) = hub().await? else {
            return Ok(None);
        };
        if push == Push::Changed && hub.settings.converged_at.is_none() {
            return Ok(None);
        }
        let desired = desired(
            &hub.settings,
            Some(&hub.node.name),
            serving(state),
            Some(&state.node_states),
        )
        .await?;
        Ok(Some((hub, desired)))
    })
    .await
    .map_err(db_err)?;
    let Some((hub, desired)) = snapshot else {
        return if push != Push::Changed {
            Err(JobError::coded(
                "vpn.hub_missing",
                "Configure a VPN and enroll its hub Node.",
            ))
        } else {
            Ok(json!({"skipped": "vpn.inactive"}))
        };
    };
    if hub.node.wireguard_ip.as_deref() != Some(&hub.address.address.to_string()) {
        return Err(JobError::coded(
            "vpn.hub_address_mismatch",
            "The configured hub address differs from the hub Node's address.",
        ));
    }
    if desired.peers.len() > MAX_PEERS || desired.peers.iter().any(|p| !hub.address.peer(p.address))
    {
        return Err(JobError::coded(
            "vpn.input_invalid",
            "The VPN has too many peers or an address outside its network.",
        ));
    }
    // The older agent's path: a hub that holds `dns` and has not reported `dns.converge` gets the zone here.
    let carries_dns = dns_inside_vpn_converge(state, &hub.node.name).await?;
    let input = params(HubInput {
        address: hub.address.to_string(),
        listen_port: hub.settings.listen_port,
        peers: desired.peers,
        dns: carries_dns.then_some(desired.zone),
    })?;
    let expected_dns = zone::expected_digest(action::VPN_CONVERGE, &input);
    let digest = digest(&input)?;
    if push == Push::Changed && hub.settings.applied_input.as_deref() == Some(&digest) {
        return Ok(json!({"skipped": "vpn.unchanged"}));
    }
    let mut out = operations::send_step(
        state,
        &hub.node.name,
        action::VPN_CONVERGE,
        &digest[..32],
        input,
    )
    .await?;
    let result: HubReply = serde_json::from_value(out.clone()).map_err(|_| {
        JobError::coded(
            "vpn.reply_invalid",
            "The hub reply is missing its public key or DNS digest.",
        )
    })?;
    let dns_digest = match (expected_dns, &result.dns) {
        (Some(expected), Some(reply)) => {
            check_dns_digest(&reply.digest, &expected, &hub.node.name)?;
            Some(expected)
        }
        (Some(_), None) => {
            return Err(JobError::coded(
                "vpn.reply_invalid",
                "The hub reply is missing its DNS digest.",
            ));
        }
        (None, _) => None,
    };
    db::transaction(async |_| {
        record_key(&hub.node.name, &result.wireguard.public_key).await?;
        match &dns_digest {
            Some(dns) => store::set_converged(dns, &digest, Utc::now()).await,
            None => store::set_hub_converged(&digest, Utc::now()).await,
        }
    })
    .await
    .map_err(db_err)?;
    out["hub"] = json!(hub.node.name);
    Ok(out)
}

/// Whether `vpn.converge` to `hub` carries the zone: only when the hub is the active `dns` holder and its agent has not
/// reported `dns.converge`. Any other hub never serves the zone, so separate VPN and DNS owners stay separate.
async fn dns_inside_vpn_converge(state: &AppState, hub: &str) -> Result<bool, JobError> {
    let owner = store::active_dns_owner().await.map_err(db_err)?;
    Ok(owner.is_ok_and(|owner| owner.node == hub) && !supports_dns_converge(state, hub))
}

/// Whether `node`'s agent said it carries out `dns.converge` ([`orbit_proto::DNS_CONVERGE_CAPABILITY`]), in its last
/// state report. An agent that never said is an older one: it gets DNS only inside `vpn.converge`.
pub fn supports_dns_converge(state: &AppState, node: &str) -> bool {
    state
        .node_states
        .known_roles(node)
        .supports(orbit_proto::DNS_CONVERGE_CAPABILITY)
}

/// Refuses a reply whose zone digest is not the digest of the envelope the Hub sent: the agent saved another zone.
fn check_dns_digest(got: &str, expected: &str, node: &str) -> Result<(), JobError> {
    if got.len() != 64 || !got.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(JobError::coded(
            "vpn.reply_invalid",
            "The reply has an invalid DNS digest.",
        ));
    }
    if !got.eq_ignore_ascii_case(expected) {
        return Err(JobError::coded(
            "dns.digest_mismatch",
            format_args!("Node {node} saved another private DNS zone than the one sent."),
        ));
    }
    Ok(())
}

/// Where the DNS publisher sends the zone: a `dns` role holder, its WireGuard address and its optional LAN address.
/// Explicit so a relocation can stage a candidate before it holds the role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DnsDestination {
    pub node: String,
    pub listen: Ipv4Addr,
    pub lan: Option<Ipv4Addr>,
}

impl DnsDestination {
    /// The active `dns` holder, at its WireGuard address and recorded `lan_ip`.
    ///
    /// # Errors
    ///
    /// `dns.owner_missing`, `dns.owner_ambiguous`, or `dns.owner_address_missing` without a WireGuard address.
    pub async fn active() -> Result<Self, JobError> {
        let owner = dns_owner().await?;
        let Some(listen) = owner.wireguard_ip else {
            return Err(JobError::coded(
                "dns.owner_address_missing",
                format_args!("The dns node {} has no WireGuard address.", owner.node),
            ));
        };
        Ok(Self {
            node: owner.node,
            listen,
            lan: owner.lan_ip.filter(|lan| *lan != listen),
        })
    }

    fn published(&self, zone: zone::Zone) -> zone::Published {
        zone::Published {
            listen: IpAddr::V4(self.listen),
            lan: self.lan.map(IpAddr::V4),
            zone,
        }
    }
}

/// One DNS publication at a time, apart from hub sends.
async fn claim_dns(state: &AppState) -> Claim {
    state
        .locks
        .claim([Key::new(ResourceKind::VpnSend, "dns")], None)
        .await
        .expect("an untimed DNS claim waits until free")
}

/// What the `dns` holder should have applied, and what identifies it.
struct DesiredDns {
    published: zone::Published,
    /// The zone digest the holder answers.
    expected: String,
    /// The destination, its addresses, the zone and the agent release.
    key: String,
    outstanding: bool,
}

/// `None` without VPN settings.
async fn desired_dns(
    state: &AppState,
    destination: &DnsDestination,
) -> Result<Option<DesiredDns>, JobError> {
    let snapshot = db::transaction(async |_| {
        let Some(settings) = store::settings().await? else {
            return Ok(None);
        };
        let zone = canonical_zone(&settings, serving(state)).await?;
        let release = db::get_node(&destination.node)
            .await?
            .and_then(|node| node.version);
        Ok(Some((zone, release, store::dns_applied().await?)))
    })
    .await
    .map_err(db_err)?;
    let Some((zone, release, applied)) = snapshot else {
        return Ok(None);
    };
    let published = destination.published(zone);
    let expected = published.digest();
    let key = digest(&json!({
        "node": destination.node,
        "published": expected,
        "release": release,
    }))?;
    Ok(Some(DesiredDns {
        outstanding: applied.as_deref() != Some(&key),
        published,
        expected,
        key,
    }))
}

/// Whether the active `dns` holder has yet to apply the zone as the records give it now, such as after a publication it
/// refused. An older agent takes the zone in `vpn.converge`, whose own applied input every node converge checks.
pub async fn dns_outstanding(state: &AppState) -> db::Result<bool> {
    if store::settings()
        .await?
        .is_none_or(|settings| settings.converged_at.is_none())
    {
        return Ok(false);
    }
    let failed = |error: JobError| laravel::Error::msg(error.message().to_owned());
    let destination = match DnsDestination::active().await {
        Ok(destination) => destination,
        // No holder to have applied anything: the publication reports why.
        Err(_) => return Ok(true),
    };
    if !supports_dns_converge(state, &destination.node) {
        return Ok(false);
    }
    Ok(desired_dns(state, &destination)
        .await
        .map_err(failed)?
        .is_some_and(|dns| dns.outstanding))
}

/// Publishes the canonical zone to `destination` in `dns.converge`. Skips (`dns.unchanged`) when the applied key, made
/// of the destination, its addresses, the zone and the agent release, is the one recorded, unless `force`. The reply's
/// digest must be the digest of what was sent. Never touches the hub's applied input or its convergence.
///
/// # Errors
///
/// `dns.agent_unsupported` when the agent has not reported `dns.converge`; the order's error; `vpn.reply_invalid` or
/// `dns.digest_mismatch` for a wrong reply.
pub async fn publish_dns_to(
    state: &AppState,
    destination: &DnsDestination,
    force: bool,
) -> JobResult {
    if !supports_dns_converge(state, &destination.node) {
        return Err(JobError::coded(
            "dns.agent_unsupported",
            format_args!(
                "The agent on {} does not carry out dns.converge yet.",
                destination.node
            ),
        ));
    }
    let Some(DesiredDns {
        published,
        expected,
        key,
        outstanding,
    }) = desired_dns(state, destination).await?
    else {
        return Ok(json!({"skipped": "vpn.inactive"}));
    };
    if !force && !outstanding {
        return Ok(json!({"skipped": "dns.unchanged", "node": destination.node}));
    }
    let mut out = operations::send_step(
        state,
        &destination.node,
        action::DNS_CONVERGE,
        &key[..32],
        params(&published)?,
    )
    .await?;
    let reply: DnsReply = serde_json::from_value(out.clone()).map_err(|_| {
        JobError::coded(
            "vpn.reply_invalid",
            "The dns node reply is missing its DNS digest.",
        )
    })?;
    check_dns_digest(&reply.digest, &expected, &destination.node)?;
    store::set_dns_applied(&key, &expected)
        .await
        .map_err(db_err)?;
    out["node"] = json!(destination.node);
    Ok(out)
}

/// Stages the canonical zone on a `dns` relocation's target, which does not hold the role yet: `dns.converge` as the
/// job's step `step`, under the DNS claim, so no other publication interleaves. The reply's digest must be the digest
/// of the whole zone sent (records, suffixes and every requester-specific answer). Records nothing as applied: the
/// active holder's applied key stays, and the first publication after the cutover sends the zone again.
///
/// # Errors
///
/// `dns.agent_unsupported`, `vpn.hub_missing` without VPN settings, the order's error, `vpn.reply_invalid` or
/// `dns.digest_mismatch`.
pub async fn publish_dns_candidate(
    state: &AppState,
    destination: &DnsDestination,
    step: &str,
) -> JobResult {
    if !supports_dns_converge(state, &destination.node) {
        return Err(JobError::coded(
            "dns.agent_unsupported",
            format_args!(
                "The agent on {} does not carry out dns.converge yet.",
                destination.node
            ),
        ));
    }
    let _claim = claim_dns(state).await;
    let zone = db::transaction(async |_| {
        let Some(settings) = store::settings().await? else {
            return Ok(None);
        };
        canonical_zone(&settings, serving(state)).await.map(Some)
    })
    .await
    .map_err(db_err)?
    .ok_or_else(|| JobError::coded("vpn.hub_missing", "Configure a VPN before moving its DNS."))?;
    let published = destination.published(zone);
    let expected = published.digest();
    let mut out = operations::send_step(
        state,
        &destination.node,
        action::DNS_CONVERGE,
        step,
        params(&published)?,
    )
    .await?;
    let reply: DnsReply = serde_json::from_value(out.clone()).map_err(|_| {
        JobError::coded(
            "vpn.reply_invalid",
            "The dns node reply is missing its DNS digest.",
        )
    })?;
    check_dns_digest(&reply.digest, &expected, &destination.node)?;
    out["node"] = json!(destination.node);
    out["requesters"] = json!(published.zone.requesters.len());
    Ok(out)
}

/// After a `dns` relocation's cutover: publishes the zone to the new holder and resends every managed Linux peer its
/// full peer input, whose default resolver is now the new holder's WireGuard address; an explicit `dns_server_override`
/// stays as it is ([`peer_input`]). Fails unless every managed Linux VPN peer took its input: an offline peer or a
/// failed one would still resolve at the source the relocation retires next.
///
/// # Errors
///
/// The hub's or DNS publisher's error, or `dns.resolver_unconverged` naming the peers that did not converge.
pub async fn converge_after_dns_move(state: &AppState) -> JobResult {
    let mut out = publish(state, Push::Explicit).await?;
    let hub = store::active_hub().await.map_err(db_err)?;
    let mut missing = Vec::new();
    for node in db::list_nodes(None, usize::MAX >> 1)
        .await
        .map_err(db_err)?
    {
        if !node.agent
            || node.platform != "linux"
            || state.is_serving_node(&node.name)
            || node.wireguard_ip.is_none()
            || hub.as_deref() == Some(node.name.as_str())
            || db::node_removal::claimed(&node.name)
                .await
                .map_err(db_err)?
        {
            continue;
        }
        let converged = &out["peers_converged"][&node.name];
        if converged.is_null() || converged.get("error").is_some() {
            missing.push(node.name);
        }
    }
    if !missing.is_empty() {
        return Err(JobError::coded(
            "dns.resolver_unconverged",
            format_args!(
                "Peers {} did not take the new private resolver; bring them online and send the request again.",
                missing.join(", ")
            ),
        ));
    }
    out["resolver"] = json!(default_resolver().await.map_err(db_err)?);
    Ok(out)
}

/// Publishes the private DNS to the active `dns` holder, the claim held: in `dns.converge` when its agent supports it,
/// else inside `vpn.converge` when it is also the hub (an older agent). An automatic push (`Changed`) waits for the
/// first explicit converge and skips while no single node holds `dns`.
async fn publish_dns_claimed(state: &AppState, push: Push) -> JobResult {
    let settings = store::settings().await.map_err(db_err)?;
    if push == Push::Changed && settings.as_ref().is_none_or(|s| s.converged_at.is_none()) {
        return Ok(json!({"skipped": "vpn.inactive"}));
    }
    let destination = match DnsDestination::active().await {
        Ok(destination) => destination,
        Err(error) if push == Push::Changed => {
            return Ok(json!({"skipped": error.code()}));
        }
        Err(error) => return Err(error),
    };
    if supports_dns_converge(state, &destination.node) {
        return publish_dns_to(state, &destination, push == Push::Explicit).await;
    }
    let hub = store::active_hub().await.map_err(db_err)?;
    if hub.as_deref() == Some(destination.node.as_str()) {
        // The older agent's DNS path: the hub's own converge carries the zone.
        let mut out = publish_hub_under_dns(state, Push::Changed).await?;
        out["via"] = json!(action::VPN_CONVERGE);
        return Ok(out);
    }
    Err(JobError::coded(
        "dns.agent_unsupported",
        format_args!(
            "The dns node {} runs an agent without dns.converge and is not the VPN hub: update its agent.",
            destination.node
        ),
    ))
}

/// Keep both the node table and the imported peer table unique.
async fn record_key(node: &str, key: &str) -> db::Result<()> {
    if !crate::api::canonical_wireguard_key(key)
        || store::peer_by_key(key)
            .await?
            .is_some_and(|peer| peer != node)
    {
        return Err(laravel::Error::msg(
            "invalid or already assigned WireGuard public key",
        ));
    }
    db::node_settings::set_wireguard_key(node, key).await
}

/// Records the public key returned by SSH bootstrap in the enrollment transaction.
pub async fn record_bootstrap_key(node: &str, key: &str) -> db::Result<()> {
    record_key(node, key).await
}

fn params(input: impl Serialize) -> Result<serde_json::Value, JobError> {
    serde_json::to_value(input).map_err(|_| {
        JobError::coded(
            "vpn.input_invalid",
            "Could not encode the desired VPN state.",
        )
    })
}

fn digest(input: &serde_json::Value) -> Result<String, JobError> {
    let bytes = serde_json::to_vec(input).map_err(|_| {
        JobError::coded(
            "vpn.input_invalid",
            "Could not encode the desired VPN state.",
        )
    })?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

/// Whether peer convergence can use a fresh report to skip applying the desired input.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PeerConverge {
    IfChanged,
    Full,
}

/// Converges the tunnel independently of the node's roles and Tools.
pub async fn converge_node(state: &AppState, node: &str, mode: PeerConverge) -> JobResult {
    if state.is_serving_node(node) {
        return Ok(json!({"skipped": "vpn.peer_unmanaged"}));
    }
    let Some(hub) = hub().await.map_err(db_err)? else {
        return Ok(json!({"skipped": "vpn.inactive"}));
    };
    if hub.settings.converged_at.is_none() {
        return Ok(json!({"skipped": "vpn.inactive"}));
    }
    if hub.node.name == node {
        return publish(state, Push::Repair).await;
    }
    let mut out = converge_peer(state, node, mode).await?;
    let desired = desired(
        &hub.settings,
        Some(&hub.node.name),
        None,
        Some(&state.node_states),
    )
    .await
    .map_err(db_err)?;
    if let Some(record) = db::get_node(node).await.map_err(db_err)? {
        let removing = db::node_removal::claimed(node).await.map_err(db_err)?;
        if record.platform == "linux" && record.agent && state.presence.is_online(node) && !removing
        {
            let allows = desired
                .cluster_lan_allows
                .get(node)
                .cloned()
                .unwrap_or_default();
            out["cluster_lan_firewall"] = send_cluster_lan_firewall(state, node, &allows)
                .await
                .unwrap_or_else(|e| json!({"error": e.message()}));
        } else if macos_order_eligible(state, &hub, &record, removing) {
            let order = desired.macos_order(&record, hub.settings.listen_port);
            out["macos_lan_peers"] = send_macos_lan_peers(state, node, order)
                .await
                .unwrap_or_else(|e| json!({"error": e.message()}));
        }
    }
    if out.get("skipped").is_none() {
        out["hub_update"] = publish(state, Push::Changed).await?;
    } else if out["skipped"] == "vpn.unchanged" {
        // A prior converge may have saved the peer's key before its hub update failed.
        out["hub_update"] = publish_hub(state, Push::Changed).await?;
    }
    Ok(out)
}

async fn send_cluster_lan_firewall(
    state: &AppState,
    node: &str,
    allows: &[ClusterLanAllow],
) -> JobResult {
    let input = params(ClusterLanRules {
        allows: allows.to_vec(),
    })?;
    let step = format!(
        "{:x}",
        Sha256::digest(format!("{node}/cluster-lan/{}", digest(&input)?))
    );
    operations::send_step(
        state,
        node,
        action::FIREWALL_CLUSTER_LAN,
        &step[..32],
        input,
    )
    .await
}

async fn send_macos_lan_peers(state: &AppState, node: &str, order: WireGuardLanPeers) -> JobResult {
    let _peer = state
        .locks
        .claim(
            [Key::new(ResourceKind::VpnSend, format!("peer/{node}"))],
            None,
        )
        .await
        .expect("an untimed peer claim waits until free");
    send_macos_lan_peers_claimed(state, node, order).await
}

async fn send_macos_lan_peers_claimed(
    state: &AppState,
    node: &str,
    order: WireGuardLanPeers,
) -> JobResult {
    let input = params(order)?;
    let step = format!(
        "{:x}",
        Sha256::digest(format!("{node}/lan-peers/{}", digest(&input)?))
    );
    operations::send_step(
        state,
        node,
        action::NODE_WIREGUARD_LAN_PEERS,
        &step[..32],
        input,
    )
    .await
}

async fn sync_linux_peer_on_reconnect(state: &AppState, node: &str) -> Result<(), JobError> {
    if !hub()
        .await
        .map_err(db_err)?
        .is_some_and(|hub| hub.settings.converged_at.is_some())
    {
        return Ok(());
    }
    let (_, key_recorded) = converge_peer_inner(state, node, PeerConverge::IfChanged).await?;
    if key_recorded {
        // The returning agent may have regenerated its key while applying the missed policy.
        publish_hub(state, Push::Changed).await?;
    }
    Ok(())
}

/// Catches up one reconnecting node even if the fleet policy was acknowledged while it was offline.
/// A former member must receive empty LAN peers and firewall rules.
pub async fn sync_cluster_lan_for(state: &AppState, node: &str) {
    let result = async {
        let Some(record) = db::get_node(node).await? else {
            return Ok(());
        };
        if !record.agent || !state.presence.is_online(node) {
            return Ok(());
        }
        if record.platform == "linux" {
            if let Err(error) = sync_linux_peer_on_reconnect(state, node).await {
                tracing::warn!(%node, error = %error.message(), "could not sync Linux WireGuard peers on reconnect");
            }
            sync_cluster_lan_firewall_for(state, node).await;
            return Ok(());
        }

        let _peer = state
            .locks
            .claim(
                [Key::new(ResourceKind::VpnSend, format!("peer/{node}"))],
                None,
            )
            .await
            .expect("an untimed peer claim waits until free");
        let Some(hub) = hub().await? else {
            return Ok(());
        };
        if hub.settings.converged_at.is_none() {
            return Ok(());
        }
        // Re-read the recorded address after waiting for any preceding order.
        let Some(record) = db::get_node(node).await? else {
            return Ok(());
        };
        if !macos_order_eligible(state, &hub, &record, db::node_removal::claimed(node).await?) {
            return Ok(());
        }
        let desired = desired(
            &hub.settings,
            Some(&hub.node.name),
            None,
            Some(&state.node_states),
        )
        .await?;
        let order = desired.macos_order(&record, hub.settings.listen_port);
        if let Err(error) = send_macos_lan_peers_claimed(state, node, order).await {
            tracing::warn!(
                %node,
                error = %error.message(),
                "could not sync macOS Cluster LAN WireGuard peers on reconnect"
            );
        }
        Ok::<(), laravel::Error>(())
    }
    .await;
    if let Err(error) = result {
        tracing::error!(%node, %error, "could not compute Cluster LAN state on reconnect");
    }
}

async fn lan_listen_port(state: &AppState) -> db::Result<u16> {
    Ok(match store::settings().await? {
        Some(settings) => settings.listen_port,
        None => state
            .firewall_ports
            .transport()
            .wireguard
            .map_or(crate::firewall::DEFAULT_WIREGUARD_PORT, NonZeroU16::get),
    })
}

/// `node`'s Cluster LAN allow rules, with `planned` in place of the Cluster's record.
async fn lan_allows_for(
    node: &str,
    listen_port: u16,
    planned: Option<db::clusters::Cluster>,
) -> db::Result<Vec<ClusterLanAllow>> {
    let mut nodes = db::list_nodes(None, usize::MAX >> 1).await?;
    let removing = store::removing_nodes().await?;
    nodes.retain(|n| !removing.contains(&n.name));
    let mut clusters = db::clusters::list().await?;
    if let Some(planned) = planned {
        clusters.retain(|cluster| cluster.id != planned.id);
        clusters.push(planned);
    }
    let departing = db::clusters::departing_nodes().await?;
    Ok(
        cluster_lan_allows(&nodes, &clusters, &departing, listen_port)
            .remove(node)
            .unwrap_or_default(),
    )
}

/// Has `node`'s firewall admit the Routers of the Cluster as `planned`, before a Router depends on reaching it over the
/// LAN. Unlike [`sync_cluster_lan_firewall_for`] a refusal is an error: a node without a role that opens Caddy's ports,
/// such as one that only holds `mail-dev`, has no other way in.
pub(crate) async fn admit_cluster_routers(
    state: &AppState,
    node: &str,
    planned: db::clusters::Cluster,
) -> JobResult {
    let listen_port = lan_listen_port(state).await.map_err(db_err)?;
    let allows = lan_allows_for(node, listen_port, Some(planned))
        .await
        .map_err(db_err)?;
    send_cluster_lan_firewall(state, node, &allows).await
}

/// Syncs `node`'s Cluster LAN allow rules directly (including clearing them to empty when the node leaves a Cluster
/// or clears its `lan_ip`). Skips offline, non-Linux, or agentless nodes.
pub async fn sync_cluster_lan_firewall_for(state: &AppState, node: &str) {
    let result = async {
        let Some(record) = db::get_node(node).await? else {
            return Ok(());
        };
        if !record.agent
            || record.platform != "linux"
            || !state.presence.is_online(node)
            || db::node_removal::claimed(node).await?
        {
            return Ok(());
        }
        let listen_port = lan_listen_port(state).await?;
        let allows = lan_allows_for(node, listen_port, None).await?;
        if let Err(error) = send_cluster_lan_firewall(state, node, &allows).await {
            tracing::warn!(
                %node,
                error = %error.message(),
                "could not sync Cluster LAN firewall rules"
            );
        }
        Ok::<(), laravel::Error>(())
    }
    .await;
    if let Err(error) = result {
        tracing::error!(%node, %error, "could not compute Cluster LAN firewall rules");
    }
}

async fn converge_peer(state: &AppState, node: &str, mode: PeerConverge) -> JobResult {
    converge_peer_inner(state, node, mode)
        .await
        .map(|(out, _)| out)
}

async fn converge_peer_inner(
    state: &AppState,
    node: &str,
    mode: PeerConverge,
) -> Result<(Value, bool), JobError> {
    let _peer = state
        .locks
        .claim(
            [Key::new(ResourceKind::VpnSend, format!("peer/{node}"))],
            None,
        )
        .await
        .expect("an untimed peer claim waits until free");
    let Some(hub) = hub().await.map_err(db_err)? else {
        return Ok((json!({"skipped": "vpn.inactive"}), false));
    };
    let Some(n) = db::get_node(node).await.map_err(db_err)? else {
        return Ok((json!({"skipped": "node.not_found"}), false));
    };
    if !n.agent
        || n.platform != "linux"
        || state.is_serving_node(node)
        || node == hub.node.name
        || db::node_removal::claimed(node).await.map_err(db_err)?
    {
        return Ok((json!({"skipped": "vpn.peer_unmanaged"}), false));
    }
    let Some(input) = peer_input(&hub, &n, Some(&state.node_states)).await? else {
        return Ok((json!({"skipped": "vpn.peer_address_missing"}), false));
    };
    let input_digest = wireguard_peer_input_digest(&input).map_err(|_| {
        JobError::coded(
            "vpn.input_invalid",
            "Could not hash the desired WireGuard peer input.",
        )
    })?;
    if mode == PeerConverge::IfChanged
        && state.presence.is_online(node)
        && state
            .node_states
            .latest(node)
            .and_then(|state| state.wireguard_peer)
            .is_some_and(|applied| {
                applied.input_digest == input_digest
                    && n.wireguard_public_key.as_deref() == Some(&applied.public_key)
            })
    {
        return Ok((json!({"skipped": "vpn.unchanged"}), false));
    }
    let step = format!(
        "{:x}",
        Sha256::digest(format!("{node}/{}", digest(&input)?))
    );
    let out = operations::send_step(
        state,
        node,
        action::NODE_WIREGUARD_CONVERGE,
        &step[..32],
        input,
    )
    .await?;
    let reply: KeyReply = serde_json::from_value(out.clone()).map_err(|_| {
        JobError::coded(
            "vpn.reply_invalid",
            "The Node reply is missing its public key.",
        )
    })?;
    let key_recorded = n.wireguard_public_key.as_deref() != Some(&reply.public_key);
    if key_recorded {
        db::transaction(async |_| record_key(node, &reply.public_key).await)
            .await
            .map_err(db_err)?;
    }
    Ok((out, key_recorded))
}

async fn publish(state: &AppState, push: Push) -> JobResult {
    // Hold the DNS claim across both the hub converge and DNS publish so a legacy hub carrying DNS inside
    // `vpn.converge` cannot interleave with a `cluster_dns_*` write and publication. The DNS publisher runs even when
    // the hub cannot take orders, so a DNS-only change still reaches the `dns` holder.
    let (hub_update, dns) = {
        let _dns = claim_dns(state).await;
        let hub_update = publish_hub_under_dns(state, push).await;
        let dns = publish_dns_claimed(state, push).await;
        (hub_update, dns)
    };
    let mut out = hub_update?;
    out["dns_update"] = dns?;
    if out["skipped"] == "vpn.inactive" {
        return Ok(out);
    }
    publish_peer_policy(state, push, out, true).await
}

async fn publish_peer_policy(
    state: &AppState,
    push: Push,
    mut out: Value,
    notify_hub_on_any_converge: bool,
) -> JobResult {
    // Serialize policy runs separately from hub sends. A peer can record a new key during fan-out.
    let _policy = state
        .locks
        .claim([Key::new(ResourceKind::VpnSend, "policy")], None)
        .await
        .expect("an untimed VPN policy claim waits until free");
    let Some(hub) = hub().await.map_err(db_err)? else {
        return Ok(out);
    };
    if push == Push::Changed && hub.settings.converged_at.is_none() {
        return Ok(json!({"skipped": "vpn.inactive"}));
    }
    let mut desired = desired(
        &hub.settings,
        Some(&hub.node.name),
        None,
        Some(&state.node_states),
    )
    .await
    .map_err(db_err)?;
    let shared_policy = peer_policy_with_domains(
        &hub,
        &dns_owner().await?,
        std::mem::take(&mut desired.domains),
    )?;
    let policy = digest(&json!({
        "policy": params(&shared_policy)?,
        "lan_listen_nodes": desired.lan_listen_nodes,
        "lan_peers": desired.lan_peers,
        "cluster_lan_allows": desired.cluster_lan_allows,
    }))?;
    if push != Push::Explicit && hub.settings.peer_policy.as_deref() == Some(&policy) {
        return Ok(out);
    }
    // Clear any previously acknowledged digest before fanning out a changed policy: if this
    // delivery partially fails (for example, Linux accepts a new peer while an older Mac rejects
    // its order) and the desired policy later reverts to the old digest, the next refresh must
    // not mistake the stale digest for an up-to-date fleet and skip withdrawing the partial peer.
    if hub.settings.peer_policy.is_some() {
        store::clear_peer_policy().await.map_err(db_err)?;
    }

    let nodes = db::list_nodes(None, usize::MAX >> 1)
        .await
        .map_err(db_err)?;
    let targets: Vec<_> = nodes
        .iter()
        .filter(|n| {
            n.agent
                && n.platform == "linux"
                && !state.is_serving_node(&n.name)
                && state.presence.is_online(&n.name)
                && hub.node.name != n.name
        })
        .map(|n| n.name.as_str())
        .collect();
    let mode = push.peer_mode();
    let results = join_all(targets.iter().map(|n| converge_peer_inner(state, n, mode))).await;
    let should_notify_hub = results.iter().any(|r| {
        r.as_ref().is_ok_and(|(o, key_recorded)| {
            *key_recorded || (notify_hub_on_any_converge && o.get("skipped").is_none())
        })
    });
    if should_notify_hub {
        // Include keys learned by the fan-out, including any saved on an earlier attempt.
        publish_hub(state, Push::Changed).await?;
    }
    let removing = store::removing_nodes().await.map_err(db_err)?;
    let firewall_targets: Vec<(&str, Vec<ClusterLanAllow>)> = nodes
        .iter()
        .filter(|n| {
            n.agent
                && n.platform == "linux"
                && state.presence.is_online(&n.name)
                && !removing.contains(&n.name)
        })
        .map(|n| {
            let allows = desired
                .cluster_lan_allows
                .get(&n.name)
                .cloned()
                .unwrap_or_default();
            (n.name.as_str(), allows)
        })
        .collect();
    let mut firewall_ok = true;
    if !firewall_targets.is_empty() {
        let fw_results = join_all(
            firewall_targets
                .iter()
                .map(|(node, allows)| send_cluster_lan_firewall(state, node, allows)),
        )
        .await;
        firewall_ok = fw_results.iter().all(Result::is_ok);
        out["cluster_lan_firewall"] = serde_json::Value::Object(
            firewall_targets
                .into_iter()
                .zip(fw_results)
                .map(|((node, _), result)| {
                    (
                        node.to_owned(),
                        result.unwrap_or_else(|e| json!({"error": e.message()})),
                    )
                })
                .collect(),
        );
    }
    let macos_targets: Vec<_> = nodes
        .iter()
        .filter(|n| macos_order_eligible(state, &hub, n, removing.contains(&n.name)))
        .collect();
    let mut macos_lan_peers_ok = true;
    if !macos_targets.is_empty() {
        let macos_results = join_all(macos_targets.iter().map(|node| {
            let order = desired.macos_order(node, hub.settings.listen_port);
            send_macos_lan_peers(state, &node.name, order)
        }))
        .await;
        macos_lan_peers_ok = macos_results.iter().all(Result::is_ok);
        out["macos_lan_peers"] = serde_json::Value::Object(
            macos_targets
                .into_iter()
                .zip(macos_results)
                .map(|(node, result)| {
                    (
                        node.name.clone(),
                        result.unwrap_or_else(|e| json!({"error": e.message()})),
                    )
                })
                .collect(),
        );
    }
    if results.iter().all(Result::is_ok) && firewall_ok && macos_lan_peers_ok {
        store::set_peer_policy(&policy).await.map_err(db_err)?;
    }
    out["peers_converged"] = serde_json::Value::Object(
        targets
            .into_iter()
            .zip(results)
            .map(|(node, result)| {
                (
                    node.to_owned(),
                    result
                        .map(|(o, _)| o)
                        .unwrap_or_else(|e| json!({"error": e.message()})),
                )
            })
            .collect(),
    );
    Ok(out)
}

/// Re-converges one node after its resolver override changed. Only that node gets an order, sent in full as an explicit
/// push sends it; the fleet's shared peer policy, its digest and every other peer stay as they are. The hub hears only
/// of a key the node reported anew.
pub async fn converge_resolver(state: &AppState, node: &str) -> JobResult {
    if hub()
        .await
        .map_err(db_err)?
        .is_none_or(|hub| hub.settings.converged_at.is_none())
    {
        return Ok(json!({"skipped": "vpn.inactive"}));
    }
    let mut out = converge_peer(state, node, Push::Explicit.peer_mode()).await?;
    if out.get("skipped").is_none() {
        out["hub_update"] = publish_hub(state, Push::Changed).await?;
    }
    Ok(out)
}

/// Sends the hub every peer at its current address and waits for its answer, unless it already holds exactly that
/// input. A Cluster Router reaches a member at its WireGuard address only after this. Without a converged VPN there
/// is no hub to tell. A failed or unanswered send is an error, and the caller's retry sends again.
pub async fn accept_peers(state: &AppState) -> JobResult {
    publish_hub(state, Push::Changed).await
}

/// Start or refresh the managed hub explicitly.
pub async fn request(state: &AppState) -> db::Result<Option<Operation>> {
    let Some(hub) = hub().await? else {
        return Ok(None);
    };
    operations::start(state, &hub.node.name, KIND, json!({}), |s| async move {
        publish(&s, Push::Explicit).await
    })
    .await
    .map(Some)
}

/// Queue a push after a record commits. It has its own Operation so DNS failure does not roll back committed work. The
/// Operation runs on the hub, or on the `dns` holder when no hub is there: DNS-only changes reconcile either way.
pub async fn refresh(state: &AppState) {
    let result = async {
        if store::settings()
            .await?
            .is_none_or(|s| s.converged_at.is_none())
        {
            return Ok(());
        }
        let node = match hub().await? {
            Some(hub) => Some(hub.node.name),
            None => store::active_dns_owner()
                .await?
                .ok()
                .map(|owner| owner.node),
        };
        if let Some(node) = node {
            operations::start(state, &node, KIND, json!({}), |s| async move {
                publish(&s, Push::Changed).await
            })
            .await?;
        }
        Ok::<(), laravel::Error>(())
    }
    .await;
    if let Err(error) = result {
        tracing::error!(%error, "could not queue VPN convergence");
    }
}

/// Queues a peer-policy-only `vpn.converge` operation for Cluster LAN peer and firewall updates, without republishing
/// the hub or private DNS zone (which Cluster Router refreshes publish separately).
pub async fn refresh_peers(state: &AppState) {
    let result = async {
        if store::settings()
            .await?
            .is_none_or(|s| s.converged_at.is_none())
        {
            return Ok(());
        }
        if let Some(hub) = hub().await? {
            operations::start(state, &hub.node.name, KIND, json!({}), |s| async move {
                publish_peer_policy(&s, Push::Changed, json!({}), false).await
            })
            .await?;
        }
        Ok::<(), laravel::Error>(())
    }
    .await;
    if let Err(error) = result {
        tracing::error!(%error, "could not queue Cluster LAN peer convergence");
    }
}

/// Converges Cluster LAN peers and firewall rules synchronously inside an in-flight Cluster operation so peer and
/// firewall updates complete before the operation finishes rather than racing subsequent Cluster operations.
pub async fn sync_cluster_peers_now(state: &AppState) {
    if let Err(error) = publish_peer_policy(state, Push::Changed, json!({}), false).await {
        tracing::warn!(
            error = %error.message(),
            "could not converge Cluster LAN peers after Cluster change"
        );
    }
}

/// Runs a synchronous best-effort hub, DNS, and peer publish inside an in-flight Cluster operation when membership
/// changed without a dedicated Cluster DNS publication (for example, adding or removing an `app-prod` member of a
/// Cluster with no `tld` and no private routes, which still changes `clustered_nodes` and `<member>` zone suffixes).
pub async fn publish_now(state: &AppState) {
    if let Err(error) = publish(state, Push::Changed).await {
        tracing::warn!(
            error = %error.message(),
            "could not publish VPN and private DNS after Cluster change"
        );
    }
}

pub async fn refresh_after_commit() -> db::Result<()> {
    laravel::db::after_commit(|| async {
        if let Ok(state) = laravel::container::resolve::<AppState>().await {
            refresh(&state).await;
        }
        Ok(())
    })
    .await
}

/// Cluster DNS changes need a converged VPN and a single active `dns` holder that can take the zone: through
/// `dns.converge`, or, for an older agent, as the converged hub. The hub need not take orders otherwise.
pub async fn cluster_dns_ready() -> Result<(), JobError> {
    cluster_dns_ready_for(None).await
}

async fn cluster_dns_ready_for(state: Option<&AppState>) -> Result<(), JobError> {
    if store::settings()
        .await
        .map_err(db_err)?
        .is_none_or(|s| s.converged_at.is_none())
    {
        return Err(JobError::coded(
            "vpn.hub_missing",
            "Converge the VPN before switching Cluster DNS.",
        ));
    }
    let destination = DnsDestination::active().await?;
    if let Some(state) = state
        && !supports_dns_converge(state, &destination.node)
        && hub()
            .await
            .map_err(db_err)?
            .is_none_or(|hub| hub.node.name != destination.node)
    {
        return Err(JobError::coded(
            "vpn.hub_missing",
            "The dns node takes private DNS only as the converged VPN hub until its agent supports dns.converge.",
        ));
    }
    Ok(())
}

pub(crate) fn validate_cluster_dns(answer: &zone::ClusterAnswer) -> Result<(), JobError> {
    validate_names(answer.tld.iter().chain(&answer.names))
}

fn validate_names<'a>(mut names: impl Iterator<Item = &'a String>) -> Result<(), JobError> {
    if names.any(|n| !zone::valid_name(n.strip_prefix("*.").unwrap_or(n))) {
        return Err(JobError::coded(
            "cluster.dns_invalid",
            "The Cluster has an invalid DNS name.",
        ));
    }
    Ok(())
}

/// Refuses a direct answer with an invalid or doubly owned name: each name needs exactly one identifiable owner.
pub(crate) fn validate_direct_dns(answer: &zone::DirectAnswer) -> Result<(), JobError> {
    validate_names(answer.names.iter().map(|n| &n.name))?;
    let mut seen = BTreeSet::new();
    if answer
        .names
        .iter()
        .any(|n| !seen.insert(zone::normalize(&n.name)))
    {
        return Err(JobError::coded(
            "cluster.direct_owner_ambiguous",
            "Two members claim the same private name.",
        ));
    }
    Ok(())
}

/// Publish the whole zone, including direct answers for detached Nodes.
pub(crate) async fn publish_cluster_dns(state: &AppState) -> JobResult {
    let _claim = claim_dns(state).await;
    cluster_dns_ready_for(Some(state)).await?;
    publish_dns_claimed(state, Push::Changed).await
}

/// Synchronous hook used after the candidate Router serves its sites, before the DNS grace period.
pub async fn cluster_dns_switch(state: &AppState, answer: &zone::ClusterAnswer) -> JobResult {
    validate_cluster_dns(answer)?;
    let _claim = claim_dns(state).await;
    cluster_dns_ready_for(Some(state)).await?;
    let now = Utc::now();
    db::transaction(async |_| {
        // The Router's answer replaces any direct answers in the same snapshot.
        store::delete_direct_answer(answer.cluster_id).await?;
        store::set_cluster_answer(answer, now).await
    })
    .await
    .map_err(db_err)?;
    publish_dns_claimed(state, Push::Changed).await
}

/// Publishes a Cluster's proved direct answers in place of its Router's, in one hub update. Call only after every
/// name passed its probes: this is the only writer of direct answers.
pub async fn cluster_dns_direct(state: &AppState, answer: &zone::DirectAnswer) -> JobResult {
    validate_direct_dns(answer)?;
    let _claim = claim_dns(state).await;
    cluster_dns_ready_for(Some(state)).await?;
    let now = Utc::now();
    db::transaction(async |_| {
        store::delete_cluster_answer(answer.cluster_id).await?;
        store::set_direct_answer(answer, now).await
    })
    .await
    .map_err(db_err)?;
    publish_dns_claimed(state, Push::Changed).await
}

/// Withdraws `names` from a Cluster's proved direct answers and publishes the zone: a later Route under one of them needs
/// its own proof. Publishes also when an earlier attempt already dropped the proofs, so a retry reaches the hub.
pub async fn cluster_dns_retire(state: &AppState, cluster: i64, names: &[String]) -> JobResult {
    let _claim = claim_dns(state).await;
    cluster_dns_ready_for(Some(state)).await?;
    db::transaction(async |_| {
        let stored = store::direct_answers()
            .await?
            .into_iter()
            .find(|answer| answer.cluster_id == cluster);
        if let Some(mut answer) = stored {
            answer.names.retain(|proof| !names.contains(&proof.name));
            store::set_direct_answer(&answer, Utc::now()).await?;
        }
        Ok(())
    })
    .await
    .map_err(db_err)?;
    publish_dns_claimed(state, Push::Changed).await
}

/// A Cluster's stored answers: its Router's, and its proved direct ones.
pub type StoredAnswers = (Option<zone::ClusterAnswer>, Option<zone::DirectAnswer>);

pub async fn cluster_dns_stored(cluster: i64) -> Result<StoredAnswers, JobError> {
    let router = store::cluster_answers()
        .await
        .map_err(db_err)?
        .into_iter()
        .find(|a| a.cluster_id == cluster);
    let direct = store::direct_answers()
        .await
        .map_err(db_err)?
        .into_iter()
        .find(|a| a.cluster_id == cluster);
    Ok((router, direct))
}

/// Restores a Cluster's stored answers exactly and republishes them: the rollback of a rejected cutover.
pub async fn cluster_dns_restore(
    state: &AppState,
    cluster: i64,
    answers: &StoredAnswers,
) -> JobResult {
    let _claim = claim_dns(state).await;
    cluster_dns_ready_for(Some(state)).await?;
    let now = Utc::now();
    db::transaction(async |_| {
        match &answers.0 {
            Some(answer) => store::set_cluster_answer(answer, now).await?,
            None => {
                store::delete_cluster_answer(cluster).await?;
            }
        }
        match &answers.1 {
            Some(answer) => store::set_direct_answer(answer, now).await,
            None => store::delete_direct_answer(cluster).await.map(|_| ()),
        }
    })
    .await
    .map_err(db_err)?;
    publish_dns_claimed(state, Push::Changed).await
}

/// Synchronous hook used to restore member answers before withdrawing a Cluster Router.
pub async fn cluster_dns_withdraw(state: &AppState, cluster: i64) -> JobResult {
    let _claim = claim_dns(state).await;
    cluster_dns_ready_for(Some(state)).await?;
    db::transaction(async |_| {
        store::delete_cluster_answer(cluster).await?;
        store::delete_direct_answer(cluster).await
    })
    .await
    .map_err(db_err)?;
    publish_dns_claimed(state, Push::Changed).await
}

/// An imported peer transfers its existing key when its Node registers with the same address.
pub async fn adopt_peer(node: &str) -> db::Result<()> {
    if let Some(peer) = store::peer(node).await? {
        store::delete_peer(node).await?;
        if db::get_node(node)
            .await?
            .is_some_and(|node| node.wireguard_public_key.is_none())
        {
            record_key(node, &peer.public_key).await?;
        }
    }
    Ok(())
}

pub fn address_matches_network(address: HubAddress) -> bool {
    let network = crate::access::WireGuardNetwork::configured();
    network.matches_vpn_subnet(address.subnet)
        && network.address(&address.address.to_string()) == Some(IpAddr::V4(address.address))
}

#[cfg(test)]
mod tests;
