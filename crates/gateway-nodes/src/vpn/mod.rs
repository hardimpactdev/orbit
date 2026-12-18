//! WireGuard peer and private DNS state sent by the Gateway to the fleet.

mod address;
pub use orbit_gateway_core::vpn_zone as zone;

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr};

use chrono::Utc;
use futures::future::join_all;
use orbit_proto::action;
use orbit_proto::state::wireguard_peer_input_digest;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    AppState,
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
    dns: zone::Zone,
}

#[derive(Serialize)]
struct PeerInput {
    address: String,
    #[serde(flatten)]
    policy: PeerPolicy,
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
    dns: DnsReply,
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
}

/// The Gateway's serving host (`ORBIT_SERVING_NODE` at `ORBIT_SERVING_ADDRESS`), independent of the VPN hub.
pub fn serving(state: &AppState) -> Option<zone::Serving> {
    let node = state.serving_node.as_deref()?;
    Some(zone::Serving {
        node: node.to_owned(),
        address: state
            .node_http_address
            .and_then(|address| match address.ip().to_canonical() {
                IpAddr::V4(address) => Some(address),
                IpAddr::V6(_) => None,
            }),
    })
}

async fn desired(
    settings: &store::Settings,
    hub_name: Option<&str>,
    serving: Option<zone::Serving>,
) -> db::Result<Desired> {
    let mut nodes = db::list_nodes(None, usize::MAX >> 1).await?;
    let removing = store::removing_nodes().await?;
    nodes.retain(|node| !removing.contains(&node.name));
    let mut imported_peers = store::peers().await?;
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
            .filter(|r| !routed_members.contains(&r.node))
            .map(|r| (r.domain.clone(), r.node.clone()))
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
    })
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
async fn peer_policy(hub: &Hub, owner: &store::DnsOwner) -> Result<PeerPolicy, JobError> {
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
    // The serving host only answers `gateway.orbit`, which the `orbit` routing domain always covers.
    let domains = desired(&hub.settings, Some(&hub.node.name), None)
        .await
        .map_err(db_err)?
        .domains;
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

async fn peer_input(hub: &Hub, node: &db::Node) -> Result<Option<Value>, JobError> {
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
    let mut policy = peer_policy(hub, &owner).await?;
    if let Some(server) = resolver_override(node, &owner)? {
        policy.dns.check = (Some(server) != owner.wireguard_ip).then(|| PeerDnsCheck {
            private: zone::normalize(&format!("{}.{}", owner.node, hub.settings.domain)),
            public: PUBLIC_CHECK_NAME.into(),
        });
        policy.dns.server = server;
    }
    params(PeerInput {
        address: format!("{address}/{}", hub.address.subnet.prefix_len()),
        policy,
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
    let input = peer_input(&hub, &node).await?.ok_or_else(|| {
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
        let desired = desired(&settings, name, serving).await?;
        Ok(json!({
            "address": settings.address,
            "listen_port": settings.listen_port,
            "endpoint": hub.as_ref().map(Hub::endpoint).or(settings.endpoint),
            "domain": settings.domain,
            "hub": name,
            "peers": desired.peers,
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
async fn publish_hub(state: &AppState, push: Push) -> JobResult {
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
        let desired = desired(&hub.settings, Some(&hub.node.name), serving(state)).await?;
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
    let input = params(HubInput {
        address: hub.address.to_string(),
        listen_port: hub.settings.listen_port,
        peers: desired.peers,
        dns: desired.zone,
    })?;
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
    if result.dns.digest.len() != 64 || !result.dns.digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(JobError::coded(
            "vpn.reply_invalid",
            "The hub reply has an invalid DNS digest.",
        ));
    }
    db::transaction(async |_| {
        record_key(&hub.node.name, &result.wireguard.public_key).await?;
        store::set_converged(&result.dns.digest, &digest, Utc::now()).await
    })
    .await
    .map_err(db_err)?;
    out["hub"] = json!(hub.node.name);
    Ok(out)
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
    if out.get("skipped").is_none() {
        out["hub_update"] = publish(state, Push::Changed).await?;
    } else if out["skipped"] == "vpn.unchanged" {
        // A prior converge may have saved the peer's key before its hub update failed.
        out["hub_update"] = publish_hub(state, Push::Changed).await?;
    }
    Ok(out)
}

async fn converge_peer(state: &AppState, node: &str, mode: PeerConverge) -> JobResult {
    let _peer = state
        .locks
        .claim(
            [Key::new(ResourceKind::VpnSend, format!("peer/{node}"))],
            None,
        )
        .await
        .expect("an untimed peer claim waits until free");
    let Some(hub) = hub().await.map_err(db_err)? else {
        return Ok(json!({"skipped": "vpn.inactive"}));
    };
    let Some(n) = db::get_node(node).await.map_err(db_err)? else {
        return Ok(json!({"skipped": "node.not_found"}));
    };
    if !n.agent
        || n.platform != "linux"
        || node == hub.node.name
        || db::node_removal::claimed(node).await.map_err(db_err)?
    {
        return Ok(json!({"skipped": "vpn.peer_unmanaged"}));
    }
    let Some(input) = peer_input(&hub, &n).await? else {
        return Ok(json!({"skipped": "vpn.peer_address_missing"}));
    };
    let input_digest = wireguard_peer_input_digest(&input).map_err(|_| {
        JobError::coded(
            "vpn.input_invalid",
            "Could not hash the desired WireGuard peer input.",
        )
    })?;
    if mode == PeerConverge::IfChanged
        && state
            .node_states
            .fresh(node, Utc::now())
            .and_then(|state| state.wireguard_peer)
            .is_some_and(|applied| {
                applied.input_digest == input_digest
                    && n.wireguard_public_key.as_deref() == Some(&applied.public_key)
            })
    {
        return Ok(json!({"skipped": "vpn.unchanged"}));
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
    if n.wireguard_public_key.as_deref() != Some(&reply.public_key) {
        db::transaction(async |_| record_key(node, &reply.public_key).await)
            .await
            .map_err(db_err)?;
    }
    Ok(out)
}

async fn publish(state: &AppState, push: Push) -> JobResult {
    let mut out = publish_hub(state, push).await?;
    if out["skipped"] == "vpn.inactive" {
        return Ok(out);
    }
    // Serialize policy runs separately from hub sends. A peer can record a new key during fan-out.
    let _policy = state
        .locks
        .claim([Key::new(ResourceKind::VpnSend, "policy")], None)
        .await
        .expect("an untimed VPN policy claim waits until free");
    let Some(hub) = hub().await.map_err(db_err)? else {
        return Ok(out);
    };
    let policy = digest(&params(peer_policy(&hub, &dns_owner().await?).await?)?)?;
    if push != Push::Explicit && hub.settings.peer_policy.as_deref() == Some(&policy) {
        return Ok(out);
    }

    let targets = db::list_nodes(None, usize::MAX >> 1)
        .await
        .map_err(db_err)?;
    let targets: Vec<_> = targets
        .iter()
        .filter(|n| {
            n.agent
                && n.platform == "linux"
                && state.presence.is_online(&n.name)
                && hub.node.name != n.name
        })
        .map(|n| n.name.as_str())
        .collect();
    let mode = push.peer_mode();
    let results = join_all(targets.iter().map(|n| converge_peer(state, n, mode))).await;
    if results
        .iter()
        .any(|r| r.as_ref().is_ok_and(|o| o.get("skipped").is_none()))
    {
        // Include keys learned by the fan-out, including any saved on an earlier attempt.
        publish_hub(state, Push::Changed).await?;
    }
    if results.iter().all(Result::is_ok) {
        store::set_peer_policy(&policy).await.map_err(db_err)?;
    }
    out["peers_converged"] = serde_json::Value::Object(
        targets
            .into_iter()
            .zip(results)
            .map(|(node, result)| {
                (
                    node.to_owned(),
                    result.unwrap_or_else(|e| json!({"error": e.message()})),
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

/// Queue a push after a record commits. It has its own Operation so DNS failure does not roll back committed work.
pub async fn refresh(state: &AppState) {
    let result = async {
        if let Some(hub) = hub().await?.filter(|h| h.settings.converged_at.is_some()) {
            operations::start(state, &hub.node.name, KIND, json!({}), |s| async move {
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

pub async fn refresh_after_commit() -> db::Result<()> {
    laravel::db::after_commit(|| async {
        if let Ok(state) = laravel::container::resolve::<AppState>().await {
            refresh(&state).await;
        }
        Ok(())
    })
    .await
}

pub async fn cluster_dns_ready() -> Result<(), JobError> {
    if hub()
        .await
        .map_err(db_err)?
        .is_none_or(|h| h.settings.converged_at.is_none())
    {
        return Err(JobError::coded(
            "vpn.hub_missing",
            "Converge the VPN before switching Cluster DNS.",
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
    let _claim = claim(state).await;
    cluster_dns_ready().await?;
    publish_claimed(state, Push::Changed).await
}

/// Synchronous hook used after the candidate Router serves its sites, before the DNS grace period.
pub async fn cluster_dns_switch(state: &AppState, answer: &zone::ClusterAnswer) -> JobResult {
    validate_cluster_dns(answer)?;
    let _claim = claim(state).await;
    cluster_dns_ready().await?;
    let now = Utc::now();
    db::transaction(async |_| {
        // The Router's answer replaces any direct answers in the same snapshot.
        store::delete_direct_answer(answer.cluster_id).await?;
        store::set_cluster_answer(answer, now).await
    })
    .await
    .map_err(db_err)?;
    publish_claimed(state, Push::Changed).await
}

/// Publishes a Cluster's proved direct answers in place of its Router's, in one hub update. Call only after every
/// name passed its probes: this is the only writer of direct answers.
pub async fn cluster_dns_direct(state: &AppState, answer: &zone::DirectAnswer) -> JobResult {
    validate_direct_dns(answer)?;
    let _claim = claim(state).await;
    cluster_dns_ready().await?;
    let now = Utc::now();
    db::transaction(async |_| {
        store::delete_cluster_answer(answer.cluster_id).await?;
        store::set_direct_answer(answer, now).await
    })
    .await
    .map_err(db_err)?;
    publish_claimed(state, Push::Changed).await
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
    let _claim = claim(state).await;
    cluster_dns_ready().await?;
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
    publish_claimed(state, Push::Changed).await
}

/// Synchronous hook used to restore member answers before withdrawing a Cluster Router.
pub async fn cluster_dns_withdraw(state: &AppState, cluster: i64) -> JobResult {
    let _claim = claim(state).await;
    cluster_dns_ready().await?;
    db::transaction(async |_| {
        store::delete_cluster_answer(cluster).await?;
        store::delete_direct_answer(cluster).await
    })
    .await
    .map_err(db_err)?;
    publish_claimed(state, Push::Changed).await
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
