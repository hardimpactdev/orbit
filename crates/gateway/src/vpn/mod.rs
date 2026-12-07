//! The fleet's WireGuard network and private DNS, Gateway side (`dev/vpn-contract.md`).
//!
//! The Gateway records the hub (the `vpn` table and the vpn node), one peer per node (its `wireguard_ip` and
//! `wireguard_public_key`), the hub peers that are no node yet, and builds the private DNS zone from its records
//! ([`zone`]). Whenever peers or the zone change it sends the vpn node the whole state with `vpn.converge` ([`publish`]);
//! every other node gets its tunnel and split DNS with `node.wireguard_converge` as a phase of node converge
//! ([`converge_peer`]). Private keys never leave the nodes: the Gateway only records the public keys they report.

pub mod address;
pub mod import;
pub mod zone;

use std::collections::BTreeSet;
use std::net::Ipv4Addr;

use chrono::Utc;
use futures::future::join_all;
use orbit_proto::action;
use serde_json::{Value, json};

use crate::{
    AppState,
    db::{self, Operation, vpn as vdb},
    operations::{self, JobResult, db_err, is_online},
};
use address::HubAddress;
pub use zone::ClusterAnswer;

/// The Operation kind that sends the vpn node the whole state.
pub const KIND: &str = "vpn.converge";

/// Peer DNS holds at most this many routing domains (Orbit's `PeerDnsPolicy::MAX_DOMAINS`).
pub const MAX_DOMAINS: usize = 512;

/// The hub as recorded: the vpn node and the settings.
pub struct Hub {
    pub node: db::Node,
    pub settings: vdb::Settings,
    pub address: HubAddress,
}

impl Hub {
    /// `host:port` peers reach the hub at: the recorded endpoint, else the vpn node's host with the port (Orbit's
    /// `HubEndpoint::public`).
    pub fn endpoint(&self) -> String {
        self.settings.endpoint.clone().unwrap_or_else(|| {
            let host = &self.node.host;
            if host.contains(':') {
                format!("[{host}]:{}", self.settings.listen_port)
            } else {
                format!("{host}:{}", self.settings.listen_port)
            }
        })
    }
}

fn hub_address(settings: &vdb::Settings) -> Result<HubAddress, String> {
    settings.address.parse().map_err(|()| {
        format!(
            "vpn.configuration_invalid: stored hub address {}",
            settings.address
        )
    })
}

/// The vpn node, when one holds the role (being added or active).
pub async fn hub() -> Result<Option<Hub>, String> {
    let settings = vdb::settings().await.map_err(db_err)?;
    let Some(name) = settings.hub_node.clone() else {
        return Ok(None);
    };
    let Some(node) = db::get_node(&name).await.map_err(db_err)? else {
        return Ok(None);
    };
    if !node
        .roles
        .iter()
        .any(|r| r.role == "vpn" && matches!(r.status.as_str(), "active" | "pending"))
    {
        return Ok(None);
    }
    let address = hub_address(&settings)?;
    Ok(Some(Hub {
        node,
        settings,
        address,
    }))
}

/// Gives `node` its VPN address once: the hub's own address for the vpn node, the address of the hub peer with the
/// same name (imported from the old Gateway, which the node takes over with its key), else the next free one.
pub async fn ensure_address(node: &str) -> Result<Ipv4Addr, String> {
    laravel::db::transaction(async |_| {
        let n = db::get_node(node)
            .await?
            .ok_or_else(|| laravel::Error::msg(format!("node {node} not found")))?;
        let current = n
            .wireguard_ip
            .as_deref()
            .and_then(|a| a.parse::<Ipv4Addr>().ok());
        let settings = vdb::settings().await?;
        let Ok(hub) = settings.address.parse::<HubAddress>() else {
            return Ok(Err(format!(
                "vpn.configuration_invalid: stored hub address {}",
                settings.address
            )));
        };
        let is_hub = settings.hub_node.as_deref() == Some(node);
        if let Some(ip) = current.filter(|ip| !is_hub || *ip == hub.address) {
            return Ok(Ok(ip));
        }
        if is_hub {
            if let Some(holder) = vdb::node_by_wireguard_ip(hub.address).await? {
                return Ok(Err(format!(
                    "vpn.peer_address_taken: node {holder} has the hub address {}",
                    hub.address
                )));
            }
            vdb::set_wireguard_ip(node, Some(hub.address)).await?;
            return Ok(Ok(hub.address));
        }
        if let Some(peer) = vdb::peer(node).await? {
            vdb::delete_peer(node).await?;
            vdb::set_wireguard_ip(node, Some(peer.address)).await?;
            if n.wireguard_public_key.is_none()
                && db::node_settings::node_by_wireguard_key(&peer.public_key)
                    .await?
                    .is_none()
            {
                db::node_settings::set_wireguard_key(node, &peer.public_key).await?;
            }
            return Ok(Ok(peer.address));
        }
        let used = vdb::used_addresses().await?;
        let Some(next) = address::next_free(hub, &used) else {
            return Ok(Err(format!(
                "vpn.peer_address_exhausted: the VPN network {} has no free peer addresses",
                hub.subnet
            )));
        };
        vdb::set_wireguard_ip(node, Some(next)).await?;
        Ok(Ok(next))
    })
    .await
    .map_err(db_err)?
}

/// The split DNS domains every peer routes to the hub (Orbit's `PeerDnsPolicy::domains`): the VPN domain, `orbit`,
/// every Cluster TLD, every private Route domain and the old Gateway's domains, without a name a parent already
/// covers, sorted. More than [`MAX_DOMAINS`] is `vpn.peer_dns_policy_invalid`.
pub fn peer_domains<'a>(names: impl IntoIterator<Item = &'a str>) -> Result<Vec<String>, String> {
    let all: BTreeSet<String> = names
        .into_iter()
        .map(zone::normalize)
        .filter(|n| zone::valid_name(n))
        .collect();
    let domains: Vec<String> = all
        .iter()
        .filter(|d| {
            !all.iter()
                .any(|parent| parent != *d && d.ends_with(&format!(".{parent}")))
        })
        .cloned()
        .collect();
    if domains.len() > MAX_DOMAINS {
        return Err(format!(
            "vpn.peer_dns_policy_invalid: {} routing domains, at most {MAX_DOMAINS}",
            domains.len()
        ));
    }
    Ok(domains)
}

/// What the zone and the hub input are built from.
async fn facts(settings: &vdb::Settings) -> Result<(zone::Facts, Vec<db::Node>), String> {
    let nodes = db::list_nodes(None, usize::MAX >> 1)
        .await
        .map_err(db_err)?;
    let routes = vdb::served_routes().await.map_err(db_err)?;
    let facts = zone::Facts {
        domain: settings.domain.clone(),
        nodes: nodes
            .iter()
            .map(|n| zone::NodeFacts {
                name: n.name.clone(),
                address: n.wireguard_ip.as_deref().and_then(|a| a.parse().ok()),
                roles: n
                    .roles
                    .iter()
                    .map(|r| (r.role.clone(), r.status.clone()))
                    .collect(),
            })
            .collect(),
        peers: vdb::peers()
            .await
            .map_err(db_err)?
            .into_iter()
            .map(|p| (p.name, p.address))
            .collect(),
        routes: routes
            .iter()
            .map(|(d, n, _)| (d.clone(), n.clone()))
            .collect(),
        clusters: vdb::cluster_answers().await.map_err(db_err)?,
        imported: vdb::imported().await.map_err(db_err)?,
    };
    Ok((facts, nodes))
}

/// The zone the hub serves now.
pub async fn current_zone() -> Result<zone::Zone, String> {
    let settings = vdb::settings().await.map_err(db_err)?;
    Ok(zone::build(&facts(&settings).await?.0))
}

/// The split DNS domains for every peer now.
pub async fn current_domains(settings: &vdb::Settings) -> Result<Vec<String>, String> {
    let routes = vdb::served_routes().await.map_err(db_err)?;
    let clusters = vdb::cluster_answers().await.map_err(db_err)?;
    peer_domains(
        [settings.domain.as_str(), "orbit"]
            .into_iter()
            .chain(clusters.iter().filter_map(|c| c.tld.as_deref()))
            .chain(
                routes
                    .iter()
                    .filter(|(_, _, private)| *private)
                    .map(|(d, _, _)| d.as_str()),
            )
            .chain(settings.imported_domains.iter().map(String::as_str)),
    )
}

/// The `vpn.converge` params: the hub address and port, every peer (each node but the hub with an address and a key,
/// and each hub peer that is no node), and the zone.
pub async fn hub_input(hub: &Hub) -> Result<Value, String> {
    let (facts, nodes) = facts(&hub.settings).await?;
    let mut peers: Vec<Value> = nodes
        .iter()
        .filter(|n| n.name != hub.node.name)
        .filter_map(|n| {
            Some(
                json!({"name": n.name, "public_key": n.wireguard_public_key.as_ref()?,
                        "address": n.wireguard_ip.as_ref()?}),
            )
        })
        .collect();
    for p in vdb::peers().await.map_err(db_err)? {
        peers.push(json!({"name": p.name, "public_key": p.public_key, "address": p.address}));
    }
    Ok(json!({
        "address": hub.address.to_string(),
        "listen_port": hub.settings.listen_port,
        "peers": peers,
        "dns": zone::build(&facts),
    }))
}

/// One vpn change at a time, so the last publish always carries the newest state.
static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Sends the vpn node the whole state (`vpn.converge`) and records the hub's public key and the zone digest. A node
/// without a hub answers `{"skipped": "vpn.hub_missing"}`. When the hub reports another key than recorded (it made a new
/// one), every peer gets `node.wireguard_converge` with it.
pub async fn publish(state: &AppState) -> JobResult {
    let (out, rekeyed) = publish_hub(state).await?;
    if !rekeyed {
        return Ok(out);
    }
    let mut out = out;
    out["peers_converged"] = converge_all_peers(state).await;
    Ok(out)
}

async fn publish_hub(state: &AppState) -> Result<(Value, bool), String> {
    let _held = LOCK.lock().await;
    let Some(hub) = hub().await? else {
        return Ok((json!({"skipped": "vpn.hub_missing"}), false));
    };
    let input = hub_input(&hub).await?;
    let peers = input["peers"].as_array().map_or(0, Vec::len);
    let res = operations::send_action(state, &hub.node.name, action::VPN_CONVERGE, input).await?;
    let key = res["wireguard"]["public_key"].as_str().map(str::to_owned);
    let rekeyed = key.is_some() && key != hub.node.wireguard_public_key;
    if let Some(k) = key.as_deref().filter(|_| rekeyed) {
        record_key(&hub.node.name, k).await?;
    }
    vdb::set_converged(res["dns"]["digest"].as_str(), Utc::now())
        .await
        .map_err(db_err)?;
    Ok((
        json!({"hub": hub.node.name, "peers": peers, "wireguard": res["wireguard"], "dns": res["dns"]}),
        rekeyed,
    ))
}

/// Records a key a node reported for itself. Another node or hub peer with the same key is an error.
async fn record_key(node: &str, key: &str) -> Result<(), String> {
    if let Some(holder) = db::node_settings::node_by_wireguard_key(key)
        .await
        .map_err(db_err)?
        .filter(|h| h != node)
    {
        return Err(format!(
            "node.wireguard_key_taken: node {holder} already has the key node {node} reported"
        ));
    }
    if let Some(peer) = vdb::peer_by_key(key).await.map_err(db_err)? {
        return Err(format!(
            "node.wireguard_key_taken: hub peer {peer} already has the key node {node} reported"
        ));
    }
    db::node_settings::set_wireguard_key(node, key)
        .await
        .map_err(db_err)
}

/// The `node.wireguard_converge` params for `node`, or why it gets none: it is the hub, there is no hub, or the hub has
/// not reported its key yet.
pub async fn peer_input(node: &db::Node) -> Result<Result<Value, &'static str>, String> {
    let Some(hub) = hub().await? else {
        return Ok(Err("vpn.hub_missing"));
    };
    if hub.node.name == node.name {
        return Ok(Err("wireguard.node_is_hub"));
    }
    let Some(hub_key) = hub.node.wireguard_public_key.clone() else {
        return Ok(Err("vpn.hub_key_unknown"));
    };
    let address = match node
        .wireguard_ip
        .as_deref()
        .and_then(|a| a.parse::<Ipv4Addr>().ok())
    {
        Some(a) => a,
        None => ensure_address(&node.name).await?,
    };
    let domains = current_domains(&hub.settings).await?;
    Ok(Ok(json!({
        "address": format!("{address}/{}", hub.address.subnet.prefix()),
        "hub": {"public_key": hub_key, "endpoint": hub.endpoint(), "allowed_ips": hub.address.subnet.to_string()},
        "dns": {"server": hub.address.address.to_string(), "domains": domains},
    })))
}

/// The node converge phase on every node but the hub: the node's tunnel and split DNS. When the node made a new key
/// pair (its key file was missing) or reports another key than recorded, the Gateway records it and sends the hub the
/// new peer. Linux nodes only: an operator device keeps its own tunnel.
pub async fn converge_peer(state: &AppState, node: &str) -> JobResult {
    let Some(n) = db::get_node(node).await.map_err(db_err)? else {
        return Err(format!("node {node} not found"));
    };
    if n.platform != "linux" {
        return Ok(json!({"skipped": "vpn.peer_unmanaged"}));
    }
    let input = match peer_input(&n).await? {
        Ok(input) => input,
        Err(reason) => return Ok(json!({"skipped": reason})),
    };
    let mut out =
        operations::send_action(state, node, action::NODE_WIREGUARD_CONVERGE, input).await?;
    let key = out["public_key"].as_str().map(str::to_owned);
    if let Some(k) = key.filter(|k| Some(k) != n.wireguard_public_key.as_ref()) {
        record_key(node, &k).await?;
        out["hub"] = Box::pin(publish_hub(state)).await?.0;
    }
    Ok(out)
}

/// The vpn phase of node converge: the hub gets the whole state again, every other node its tunnel.
pub async fn converge_node(state: &AppState, node: &str) -> JobResult {
    match hub().await? {
        Some(h) if h.node.name == node => publish(state).await,
        _ => converge_peer(state, node).await,
    }
}

/// `node.wireguard_converge` on every online Linux node but the hub, as after a new hub key. One result per node.
pub async fn converge_all_peers(state: &AppState) -> Value {
    let nodes = match db::list_nodes(None, usize::MAX >> 1).await {
        Ok(n) => n,
        Err(err) => return json!({"error": db_err(err)}),
    };
    let now = Utc::now();
    let targets: Vec<String> = nodes
        .into_iter()
        .filter(|n| n.platform == "linux" && is_online(n.last_seen, now))
        .map(|n| n.name)
        .collect();
    let results = join_all(targets.iter().map(|n| converge_peer(state, n))).await;
    let mut out = serde_json::Map::new();
    for (node, res) in targets.into_iter().zip(results) {
        out.insert(
            node,
            match res {
                Ok(v) => v,
                Err(e) => json!({"error": e}),
            },
        );
    }
    Value::Object(out)
}

/// Starts a `vpn.converge` Operation on the hub, as after a change that has no Operation of its own (a key an operator
/// set). None when there is no hub.
pub async fn request(state: &AppState) -> Result<Option<Operation>, laravel::Error> {
    let settings = vdb::settings().await?;
    let Some(hub) = settings.hub_node else {
        return Ok(None);
    };
    if db::get_role(&hub, "vpn").await?.is_none() {
        return Ok(None);
    }
    let op = operations::start(state, &hub, KIND, json!({}), |s| async move {
        publish(&s).await
    })
    .await?;
    Ok(Some(op))
}

/// The cluster family's DNS switch (`dev/cluster-contract.md`): the vpn node answers the Cluster's TLD and Route
/// domains with its Router — the Router's LAN address for the members in `lan_members`, its WireGuard address for
/// everyone else. Answers only after the vpn node serves the new zone (TTL 30 s), so the caller's grace starts from a
/// served change.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the cluster family's DNS switch (dev/cluster-contract.md) calls it"
    )
)]
pub async fn cluster_dns_switch(state: &AppState, answer: ClusterAnswer) -> JobResult {
    if let Some(tld) = answer.tld.as_deref()
        && !zone::valid_name(&zone::normalize(tld))
    {
        return Err(format!("cluster.dns_invalid: TLD {tld:?}"));
    }
    if let Some(name) = answer
        .names
        .iter()
        .find(|n| !zone::valid_name(&zone::normalize(n)))
    {
        return Err(format!("cluster.dns_invalid: name {name:?}"));
    }
    if hub().await?.is_none() {
        return Err("vpn.hub_missing: no node holds the vpn role".into());
    }
    vdb::set_cluster_answer(&answer, Utc::now())
        .await
        .map_err(db_err)?;
    publish(state).await
}

/// Drops a Cluster's Router answers (unset, deactivate): its names answer as the rest of the zone does again. Answers
/// after the vpn node serves the new zone.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the cluster family's DNS switch (dev/cluster-contract.md) calls it"
    )
)]
pub async fn cluster_dns_withdraw(state: &AppState, cluster_id: i64) -> JobResult {
    let removed = vdb::delete_cluster_answer(cluster_id)
        .await
        .map_err(db_err)?;
    if !removed {
        return Ok(json!({"changed": false}));
    }
    publish(state).await
}

#[cfg(test)]
pub(crate) mod tests;
