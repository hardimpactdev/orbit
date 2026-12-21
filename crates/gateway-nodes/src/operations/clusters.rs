//! Ordered Cluster Router changes. The retiring Router stays published until the hub
//! acknowledges the new DNS answers and cached answers have had time to expire.

use std::{collections::BTreeMap, net::Ipv4Addr, time::Duration};

use chrono::Utc;
use orbit_proto::{
    action,
    cluster::{Access, Config, Configure, DirectClients, Probe, ProbeReport, Probes, Proxy},
};
use serde_json::{Value, json};

use super::{JobError, JobResult, cancel, send_action, send_order};
use crate::{
    AppState,
    access::WireGuardNetwork,
    db::{
        self, Node,
        clusters::{self, Cluster, Mode, State},
    },
    vpn::{
        self,
        zone::{ClusterAnswer, DirectAnswer, DirectName},
    },
};

pub const ROUTER_SET: &str = "cluster.router_set";
pub const ROUTER_UNSET: &str = "cluster.router_unset";
pub const ACTIVATE: &str = "cluster.activate";
pub const DEACTIVATE: &str = "cluster.deactivate";
pub const NODE_ADD: &str = "cluster.node_add";
pub const NODE_REMOVE: &str = "cluster.node_remove";
pub const MODE_SET: &str = "cluster.mode_set";

#[derive(Clone, Copy)]
pub enum MembershipChange {
    Add,
    Remove,
}

impl MembershipChange {
    pub fn kind(self) -> &'static str {
        match self {
            Self::Add => NODE_ADD,
            Self::Remove => NODE_REMOVE,
        }
    }
}

#[derive(Clone, Copy)]
pub enum Change {
    Set,
    Unset,
    Activate,
    Deactivate,
}

impl Change {
    pub fn kind(self) -> &'static str {
        match self {
            Self::Set => ROUTER_SET,
            Self::Unset => ROUTER_UNSET,
            Self::Activate => ACTIVATE,
            Self::Deactivate => DEACTIVATE,
        }
    }
}

fn db_error(err: laravel::Error) -> JobError {
    tracing::error!(%err, "Cluster Router database error");
    JobError::coded(
        "cluster.store_failed",
        "Could not read or record Cluster routing.",
    )
}

async fn record(
    cluster: &Cluster,
    router: Option<&str>,
    status: Option<&str>,
    retiring: Option<&str>,
    state: State,
) -> Result<(), JobError> {
    db::transaction(async |_| {
        clusters::set_router(cluster.id, router, status, retiring, state, Utc::now()).await?;
        let updated = clusters::get(cluster.id)
            .await?
            .ok_or_else(|| laravel::Error::msg("Cluster disappeared during Router change"))?;
        crate::realtime::cluster_changed(&updated, crate::realtime::ClusterChange::Updated).await
    })
    .await
    .map_err(db_error)
}

struct Plan {
    cluster: Cluster,
    nodes: BTreeMap<String, Node>,
    routes: Vec<(String, String)>,
    /// Earlier LAN addresses of members whose LAN change the Cluster has not converged on yet, by member. Only a live
    /// change of an active Router ([`Plan::load_live`]) keeps admitting them until that member's refresh succeeds; a
    /// full Router apply converges every member and leaves them out.
    obsolete: BTreeMap<String, Vec<String>>,
    /// The upstreams the Router last applied for members whose refresh has not probed their new upstream yet, by
    /// member ([`Plan::load_live`]). Live Router rebuilds keep proxying those members' sites there, so a new address
    /// the Router cannot reach never replaces one it can. A full Router apply leaves them out.
    applied: BTreeMap<String, String>,
    /// The Router's earlier LAN addresses while its own LAN change is unfinished ([`Plan::load_live`]): Route owners
    /// keep admitting them as `member_sources` until the cutover ends.
    router_obsolete: Vec<String>,
    /// The Router LAN address the hub's acknowledged DNS answer names, while the Router's LAN change has not
    /// published its own answer yet. Other live changes keep publishing it.
    router_dns_lan: Option<Option<Ipv4Addr>>,
}

impl Plan {
    /// The Cluster as a full Router apply converges it: every member at its current addresses, no obsolete source.
    async fn load(id: i64) -> Result<Self, JobError> {
        let cluster = clusters::get(id)
            .await
            .map_err(db_error)?
            .ok_or_else(|| JobError::coded("cluster.not_found", "The Cluster was removed."))?;
        let mut nodes = BTreeMap::new();
        for name in &cluster.nodes {
            let node = db::get_node(name).await.map_err(db_error)?.ok_or_else(|| {
                JobError::coded(
                    "cluster.router_node_invalid",
                    format_args!("Node {name} was removed."),
                )
            })?;
            nodes.insert(name.clone(), node);
        }
        let routes = clusters::private_routes(id).await.map_err(db_error)?;
        Ok(Self {
            cluster,
            nodes,
            routes,
            obsolete: BTreeMap::new(),
            applied: BTreeMap::new(),
            router_obsolete: Vec::new(),
            router_dns_lan: None,
        })
    }

    /// The Cluster as a live change of its active Router sees it: the Router keeps admitting the obsolete LAN
    /// addresses of members whose refresh has not finished, and keeps their sites on the upstream it last applied.
    async fn load_live(id: i64) -> Result<Self, JobError> {
        let mut plan = Self::load(id).await?;
        plan.obsolete = clusters::obsolete_lan_sources(id)
            .await
            .map_err(db_error)?
            .into_iter()
            .collect();
        plan.applied = clusters::applied_lan_upstreams(id)
            .await
            .map_err(db_error)?
            .into_iter()
            .collect();
        if let Some(change) = clusters::router_lan_change(id).await.map_err(db_error)?
            && plan.cluster.router.as_deref() == Some(change.node.as_str())
        {
            plan.router_obsolete = change.obsolete;
            if !change.dns_published {
                plan.router_dns_lan = Some(
                    change
                        .published_lan
                        .as_deref()
                        .and_then(|ip| ip.parse().ok()),
                );
            }
        }
        Ok(plan)
    }

    /// The sources Route owners admit from `router`: its current addresses, and its earlier LAN addresses while its
    /// LAN change is unfinished.
    fn member_sources(&self, router: &Node) -> Vec<String> {
        let mut addresses = sources([router]);
        addresses.extend(self.router_obsolete.iter().cloned());
        addresses.sort_unstable();
        addresses.dedup();
        addresses
    }

    fn node(&self, name: &str) -> Result<&Node, JobError> {
        self.nodes.get(name).ok_or_else(|| {
            JobError::coded(
                "cluster.router_node_invalid",
                format_args!("Node {name} is not a Cluster member."),
            )
        })
    }

    fn routes_on(&self, node: &str) -> bool {
        self.routes.iter().any(|(_, owner)| owner == node)
    }

    fn uses_dns(&self) -> bool {
        self.cluster.tld.is_some() || !self.routes.is_empty()
    }

    /// The Cluster's DNS answer for `router`, naming the Router LAN address the hub last acknowledged while the
    /// Router's own LAN change is unpublished.
    fn dns(&self, router: &Node) -> Result<ClusterAnswer, JobError> {
        let lan = self.router_dns_lan.unwrap_or_else(|| lan_of(router));
        self.dns_at(router, lan)
    }

    /// The Cluster's DNS answer for `router` at the Router LAN address `router_lan`. The Router is one of the LAN
    /// members exactly when the answer names a Router LAN address.
    fn dns_at(
        &self,
        router: &Node,
        router_lan: Option<Ipv4Addr>,
    ) -> Result<ClusterAnswer, JobError> {
        let router_address = router
            .wireguard_ip
            .as_deref()
            .and_then(|ip| ip.parse().ok())
            .ok_or_else(|| {
                JobError::coded(
                    "cluster.router_node_invalid",
                    "The Router needs a WireGuard IPv4 address.",
                )
            })?;
        let names = self
            .routes
            .iter()
            .map(|(domain, _)| domain.clone())
            .collect();
        Ok(ClusterAnswer {
            cluster_id: self.cluster.id,
            tld: self.cluster.tld.clone(),
            names,
            router_address,
            router_lan,
            lan_members: self
                .nodes
                .values()
                .filter(|n| {
                    if n.name == router.name {
                        router_lan.is_some()
                    } else {
                        n.lan_ip.is_some()
                    }
                })
                .map(|n| n.name.clone())
                .collect(),
        })
    }

    fn router_config(&self, router: &Node) -> Result<(Config, Vec<Probe>), JobError> {
        let (proxies, probes) = self.router_sites(router)?;
        let config = Config {
            router_sources: self.router_sources(WireGuardNetwork::configured().cidr()),
            proxies,
            ..Config::default()
        };
        Ok((config, probes))
    }

    /// The clients the Router admits: the WireGuard network, the members' LAN addresses, and the obsolete LAN
    /// addresses of members whose refresh has not finished.
    fn router_sources(&self, wireguard: String) -> Vec<String> {
        let mut sources: Vec<String> = std::iter::once(wireguard)
            .chain(self.nodes.values().filter_map(|n| n.lan_ip.clone()))
            .collect();
        for ip in self.obsolete.values().flatten() {
            if !sources.contains(ip) {
                sources.push(ip.clone());
            }
        }
        sources
    }

    /// The upstream the Router proxies `owner`'s sites to: the one it last applied while the member's refresh has
    /// not probed its new upstream yet, else [`Plan::upstream`].
    fn proxied_upstream(&self, router: &Node, owner: &str) -> Result<String, JobError> {
        match self.applied.get(owner) {
            Some(applied) => Ok(applied.clone()),
            None => self.upstream(router, owner),
        }
    }

    /// The Router's upstream for a member's sites at its saved addresses, on the member's own HTTPS port: its LAN
    /// address, else its WireGuard address. A Router without a LAN address reaches every member at its WireGuard
    /// address.
    fn upstream(&self, router: &Node, owner: &str) -> Result<String, JobError> {
        let member = self.node(owner)?;
        let lan = member.lan_ip.as_deref().filter(|_| router.lan_ip.is_some());
        let host = lan.or(member.wireguard_ip.as_deref()).ok_or_else(|| {
            JobError::coded(
                "route.target_invalid",
                if router.lan_ip.is_some() {
                    format!("Node {owner} needs a LAN or WireGuard address.")
                } else {
                    format!(
                        "Node {owner} needs a WireGuard address: the Router {} has no LAN address.",
                        router.name
                    )
                },
            )
        })?;
        // A member keeps its own HTTPS port, including a `caddy_https_port` override.
        Ok(format!("{host}:{}", port(member)))
    }

    /// The Router's TLS probes of `owner`'s sites at its current upstream.
    fn upstream_probes(&self, router: &Node, owner: &str) -> Result<Vec<Probe>, JobError> {
        if owner == router.name || !self.routes_on(owner) {
            return Ok(Vec::new());
        }
        let upstream = self.upstream(router, owner)?;
        let allowed_sources = sources([router])
            .into_iter()
            .filter_map(|ip| ip.parse().ok())
            .collect::<Vec<_>>();
        Ok(self
            .routes
            .iter()
            .filter(|(_, node)| node == owner)
            .map(|(domain, _)| probe(domain, &upstream, &allowed_sources))
            .collect())
    }

    /// The Router's proxies to member upstreams and the TLS probes that must pass before clients depend on it.
    fn router_sites(&self, router: &Node) -> Result<(Vec<Proxy>, Vec<Probe>), JobError> {
        let listeners = client_listeners(router)?;
        let mut proxies = Vec::new();
        let mut probes = Vec::new();
        let allowed_sources = sources([router])
            .into_iter()
            .filter_map(|ip| ip.parse().ok())
            .collect::<Vec<_>>();
        for (domain, owner) in &self.routes {
            if owner != &router.name {
                let upstream = self.proxied_upstream(router, owner)?;
                proxies.push(Proxy {
                    domain: domain.clone(),
                    upstream: upstream.clone(),
                });
                probes.push(probe(domain, &upstream, &allowed_sources));
            }
            // Clients reach the Router on port 443 of the addresses private DNS publishes, whatever port its own
            // Caddy uses for local sites: a loopback-only or overridden-port listener is not ready.
            for listener in &listeners {
                probes.push(probe(domain, listener, &[]));
            }
        }
        Ok((proxies, probes))
    }

    /// Every client that may reach a private name directly: the WireGuard network and the members' LAN addresses,
    /// the same clients a Router admits.
    fn direct_sources(&self) -> Vec<String> {
        std::iter::once(WireGuardNetwork::configured().cidr())
            .chain(self.nodes.values().filter_map(|n| n.lan_ip.clone()))
            .collect()
    }

    /// The direct-client policy of each private site `owner` serves.
    fn direct_policy(&self, owner: &str, clients: &[String]) -> Vec<DirectClients> {
        self.routes
            .iter()
            .filter(|(_, node)| node == owner)
            .map(|(domain, _)| DirectClients {
                domain: domain.clone(),
                clients: clients.to_vec(),
            })
            .collect()
    }

    /// The owner's client-facing addresses: its WireGuard address, and its LAN address when it has one.
    fn owner_addresses(&self, owner: &str) -> Result<(Ipv4Addr, Option<Ipv4Addr>), JobError> {
        let node = self.node(owner)?;
        let wireguard = node
            .wireguard_ip
            .as_deref()
            .and_then(|ip| ip.parse::<Ipv4Addr>().ok())
            .ok_or_else(|| {
                JobError::coded(
                    "cluster.direct_owner_invalid",
                    format_args!(
                        "Node {owner} needs a WireGuard IPv4 address to serve its names directly."
                    ),
                )
            })?;
        let lan = node
            .lan_ip
            .as_deref()
            .and_then(|ip| ip.parse::<Ipv4Addr>().ok())
            .filter(|lan| *lan != wireguard);
        Ok((wireguard, lan))
    }

    /// The proved direct answers: each private name answers its one owning member.
    fn direct_answer(&self) -> Result<DirectAnswer, JobError> {
        let names = self
            .routes
            .iter()
            .map(|(domain, owner)| {
                let (address, lan) = self.owner_addresses(owner)?;
                Ok(DirectName {
                    name: domain.clone(),
                    address,
                    lan,
                })
            })
            .collect::<Result<Vec<_>, JobError>>()?;
        Ok(DirectAnswer {
            cluster_id: self.cluster.id,
            names,
            lan_members: self
                .nodes
                .values()
                .filter(|n| n.lan_ip.is_some())
                .map(|n| n.name.clone())
                .collect(),
        })
    }

    /// The owner's probes of its own names on client-facing port 443 of every address [`Plan::direct_answer`]
    /// publishes, expecting `access` from the owner's own address. A wildcard probes a representative name.
    fn direct_probes(&self, owner: &str, access: Access) -> Result<Vec<Probe>, JobError> {
        let (wireguard, lan) = self.owner_addresses(owner)?;
        let mut probes = Vec::new();
        for (domain, _) in self.routes.iter().filter(|(_, node)| node == owner) {
            for address in std::iter::once(wireguard).chain(lan) {
                probes.push(Probe {
                    access: Some(access),
                    ..probe(domain, &format!("{address}:{CLIENT_HTTPS_PORT}"), &[])
                });
            }
        }
        Ok(probes)
    }

    fn owners(&self) -> Vec<&str> {
        let mut owners: Vec<_> = self.routes.iter().map(|(_, o)| o.as_str()).collect();
        owners.sort_unstable();
        owners.dedup();
        owners
    }
}

fn lan_of(node: &Node) -> Option<Ipv4Addr> {
    node.lan_ip.as_deref().and_then(|ip| ip.parse().ok())
}

/// The client-facing HTTPS port of a Cluster Router.
const CLIENT_HTTPS_PORT: u16 = 443;

/// The Router's client-facing TLS addresses: its WireGuard address and its LAN address when it has one, the same
/// addresses [`Plan::dns`] publishes.
fn client_listeners(router: &Node) -> Result<Vec<String>, JobError> {
    let wireguard = router
        .wireguard_ip
        .as_deref()
        .and_then(|ip| ip.parse::<Ipv4Addr>().ok())
        .ok_or_else(|| {
            JobError::coded(
                "cluster.router_node_invalid",
                "The Router needs a WireGuard IPv4 address.",
            )
        })?;
    let lan = router
        .lan_ip
        .as_deref()
        .and_then(|ip| ip.parse::<Ipv4Addr>().ok());
    Ok(std::iter::once(wireguard)
        .chain(lan.filter(|lan| *lan != wireguard))
        .map(|ip| format!("{ip}:{CLIENT_HTTPS_PORT}"))
        .collect())
}

fn probe(domain: &str, address: &str, allowed_sources: &[std::net::IpAddr]) -> Probe {
    Probe {
        domain: domain.replace("*.", "orbit-probe."),
        address: address.to_owned(),
        allowed_sources: allowed_sources.to_vec(),
        access: None,
    }
}

fn port(node: &Node) -> u16 {
    node.settings.caddy_https_port.unwrap_or(443)
}

fn sources<'a>(nodes: impl IntoIterator<Item = &'a Node>) -> Vec<String> {
    let mut addresses: Vec<_> = nodes
        .into_iter()
        .flat_map(|node| {
            node.lan_ip
                .clone()
                .into_iter()
                .chain(node.wireguard_ip.clone())
        })
        .collect();
    addresses.sort_unstable();
    addresses.dedup();
    addresses
}

async fn configure(state: &AppState, id: i64, node: &str, config: Option<Config>) -> JobResult {
    // A resumed Route operation rebuilds this configuration from the latest committed Routes.
    send_order(
        state,
        node,
        action::CLUSTER_CADDY_CONFIGURE,
        json!(Configure {
            cluster_id: id,
            config
        }),
        uuid::Uuid::new_v4().to_string(),
    )
    .await
}

/// Withdraws a leaving Router's Cluster configuration once DNS and the members no longer depend on it. A dead or
/// unreachable Router must not wedge the Cluster, so a failure is a warning in the Operation's result.
async fn withdraw_router(state: &AppState, id: i64, node: &str, config: Option<Config>) -> Value {
    match configure(state, id, node, config).await {
        Ok(_) => json!({"node": node}),
        Err(error) => {
            tracing::warn!(cluster = id, node, %error, "the leaving Cluster Router kept its configuration");
            json!({"node": node, "error": error.to_string()})
        }
    }
}

pub use orbit_gateway_core::operations::cluster_routes::RouteChanges;

pub async fn refresh_routes(
    state: &AppState,
    members: &BTreeMap<i64, Vec<&str>>,
) -> Result<(), JobError> {
    cancel::settling(async {
        for (&id, members) in members {
            let plan = Plan::load_live(id).await?;
            let Some(name) = plan.cluster.active_router() else {
                continue;
            };
            let router = plan.node(name)?;
            let (config, _) = plan.router_config(router)?;
            for &member in members.iter().filter(|&&node| node != name) {
                let filter = plan.routes_on(member).then(|| Config {
                    member_sources: plan.member_sources(router),
                    ..Config::default()
                });
                configure(state, id, member, filter).await?;
            }
            configure(state, id, name, Some(config)).await?;
            vpn::cluster_dns_switch(state, &plan.dns(router)?).await?;
        }
        Ok(())
    })
    .await
}

/// Probes `member`'s private Routes from the active Cluster Router against its candidate `lan_ip` (or its
/// WireGuard address when clearing `lan_ip`) before committing the change.
pub async fn probe_member_lan(
    state: &AppState,
    id: i64,
    member: &str,
    lan_ip: Option<Ipv4Addr>,
) -> Result<usize, JobError> {
    let mut plan = Plan::load_live(id).await?;
    let router_name = plan
        .cluster
        .active_router()
        .ok_or_else(|| {
            JobError::coded(
                "cluster.router_change_required",
                "The Cluster has no active Router.",
            )
        })?
        .to_owned();
    if router_name == member {
        return Err(JobError::coded(
            "cluster.router_change_required",
            "The active Router's address changes only through a Router change.",
        ));
    }
    let router = plan.node(&router_name)?.clone();
    let candidate = plan.nodes.get_mut(member).ok_or_else(|| {
        JobError::coded(
            "cluster.router_node_invalid",
            format_args!("Node {member} is not a Cluster member."),
        )
    })?;
    candidate.lan_ip = lan_ip.map(|ip| ip.to_string());
    let probes = plan.upstream_probes(&router, member)?;
    if !probes.is_empty() {
        probe_router(state, &router_name, &probes).await?;
    }
    Ok(probes.len())
}

/// The upstream the active Router proxies `member`'s sites to before a change of its addresses is saved, for
/// [`clusters::record_lan_refresh`]: the one an unfinished refresh keeps, else the member's saved addresses. `None`
/// when the member serves no private Route through the Router.
pub async fn applied_upstream(id: i64, member: &str) -> Result<Option<String>, JobError> {
    let plan = Plan::load_live(id).await?;
    let Some(router) = plan.cluster.active_router() else {
        return Ok(None);
    };
    if router == member || !plan.routes_on(member) {
        return Ok(None);
    }
    Ok(plan.proxied_upstream(plan.node(router)?, member).ok())
}

/// Converges an active Router Cluster on a member's committed LAN or WireGuard address while the Cluster stays
/// active. The caller holds the Cluster through [`RouteChanges`] and the member's record lists the change
/// ([`clusters::record_lan_refresh`]).
///
/// When the member's upstream is its WireGuard address (a Route owner without a LAN address), the VPN hub must first
/// accept the peer at that address ([`vpn::accept_peers`]): the Router reaches the member through it. Unless the
/// caller already probed the new upstream before saving it (`pre_probed`), the Router then probes the member's sites
/// there over TLS, before anything about the member changes in its configuration. Only a passed probe lets the
/// Router take the new upstream and admit the new address as a source, still admitting every obsolete LAN address;
/// the refresh records that upstream as applied. Then the Cluster's private DNS answer is stored and published when
/// the member joined or left its LAN members. Only then does the Router drop the member's obsolete addresses and the
/// refresh end. The other members' sites keep their upstreams throughout.
///
/// A failure leaves the change listed, so the same `node:update` retries it. A failed probe sends the Router nothing:
/// it keeps proxying the member at its last applied upstream, and so does every live rebuild until a retry passes
/// ([`Plan::load_live`]). For a WireGuard upstream, the hub has already moved the peer to its new address, so the old
/// upstream may stop answering anyway.
pub async fn refresh_member(
    state: &AppState,
    id: i64,
    member: &str,
    pre_probed: Option<usize>,
) -> JobResult {
    cancel::settling(async {
        let pending = clusters::lan_refresh(member).await.map_err(db_error)?;
        let mut plan = Plan::load_live(id).await?;
        let router_name = plan
            .cluster
            .active_router()
            .ok_or_else(|| {
                JobError::coded(
                    "cluster.router_change_required",
                    "The Cluster has no active Router.",
                )
            })?
            .to_owned();
        if router_name == member {
            return Err(JobError::coded(
                "cluster.router_change_required",
                "The active Router's address changes only through a Router change.",
            ));
        }
        let router = plan.node(&router_name)?.clone();
        let reaches_wireguard = plan.node(member)?.lan_ip.is_none() || router.lan_ip.is_none();
        let hub = if plan.routes_on(member) && reaches_wireguard {
            vpn::accept_peers(state).await?
        } else {
            Value::Null
        };
        // The Router must reach the new upstream before it proxies there: a failed probe leaves its configuration as
        // it was.
        let probed = match pre_probed {
            Some(count) => count,
            None => {
                let probes = plan.upstream_probes(&router, member)?;
                if !probes.is_empty() {
                    probe_router(state, &router_name, &probes).await?;
                }
                probes.len()
            }
        };
        plan.applied.remove(member);
        let (staged, _) = plan.router_config(&router)?;
        configure(state, id, &router_name, Some(staged)).await?;
        let applied = plan
            .routes_on(member)
            .then(|| plan.upstream(&router, member))
            .transpose()?;
        clusters::applied_lan_refresh_upstream(member, applied.as_deref())
            .await
            .map_err(db_error)?;
        let answer = plan.uses_dns().then(|| plan.dns(&router)).transpose()?;
        let dns = match answer {
            Some(answer)
                if pending.as_ref().is_some_and(|p| p.dns_pending)
                    || previous_answer(id).await?.as_ref() != Some(&answer) =>
            {
                vpn::cluster_dns_switch(state, &answer).await?
            }
            _ => Value::Null,
        };
        // The obsolete sources go last, after the Router and DNS converged on the new address.
        let removed = plan.obsolete.remove(member).unwrap_or_default();
        if !removed.is_empty() {
            let (config, _) = plan.router_config(&router)?;
            configure(state, id, &router_name, Some(config)).await?;
        }
        clusters::finish_lan_refresh(member)
            .await
            .map_err(db_error)?;
        Ok(json!({
            "cluster_id": id,
            "router": router_name,
            "probed": probed,
            "hub": hub,
            "dns": dns,
            "removed_sources": removed,
        }))
    })
    .await
}

/// Converges an active Router Cluster on its Router's committed LAN address (set, replaced or cleared) while the
/// Cluster stays active and the same Router stays selected: the Router is never retired, withdrawn or replaced by a
/// member configuration, and its own Routes keep working throughout. The caller holds the Cluster through
/// [`RouteChanges`], and the Cluster lists the change ([`clusters::record_router_lan_change`]).
///
/// 1. Every remote Route owner admits exactly the staged Router sources: the Router's current addresses and its
///    earlier LAN addresses.
/// 2. The Router takes its configuration for its current addresses (a Router without a LAN address reaches the
///    owners at their WireGuard addresses) and passes TLS probes of the owners' upstreams, which accept only its
///    current sources, and of every private name on its WireGuard and current LAN address at port 443. The old
///    address is never probed: the host has often left that network already.
/// 3. The Cluster's private DNS answer with the new `router_lan` and LAN members is stored and published. When the
///    hub refuses it, the previous stored answer is restored and republished, and the change stays listed.
/// 4. After the acknowledged answer had [`grace`] to expire from caches, every Route owner admits only the Router's
///    current addresses, and the change ends.
///
/// A failure before step 3 acknowledged leaves the owners admitting the staged sources, the previous DNS answer
/// served and the change listed: the same `node:update`, a Gateway restart ([`resume_router_lan_changes`]) or a full
/// Router apply retries or ends it. Once acknowledged, a retry keeps the new answer and repeats only step 4.
pub async fn refresh_router_lan(state: &AppState, id: i64, router_name: &str) -> JobResult {
    cancel::settling(async {
        let Some(pending) = clusters::router_lan_change(id)
            .await
            .map_err(db_error)?
            .filter(|change| change.node == router_name)
        else {
            return Ok(Value::Null);
        };
        let plan = Plan::load_live(id).await?;
        if plan.cluster.active_router() != Some(router_name) {
            return Err(JobError::coded(
                "cluster.router_change_required",
                "The Node is no longer the Cluster's active Router.",
            ));
        }
        let router = plan.node(router_name)?.clone();
        let current = sources([&router]);
        let mut probed = 0;
        let mut dns = Value::Null;
        if !pending.dns_published {
            if plan.uses_dns() {
                vpn::cluster_dns_ready().await?;
            }
            filters(state, &plan, &[router_name], &plan.member_sources(&router)).await?;
            let (config, probes) = plan.router_config(&router)?;
            configure(state, id, router_name, Some(config)).await?;
            probe_router(state, router_name, &probes).await?;
            probed = probes.len();
            if plan.uses_dns() {
                let previous = restorable(vpn::cluster_dns_stored(id).await?, &pending);
                let answer = plan.dns_at(&router, lan_of(&router))?;
                dns = match vpn::cluster_dns_switch(state, &answer).await {
                    Ok(dns) => dns,
                    Err(error) => {
                        let restored = vpn::cluster_dns_restore(state, id, &previous)
                            .await
                            .map(|_| ());
                        return Err(match restored {
                            Ok(()) => error,
                            Err(restore) => error.map_message(|message| {
                                format!(
                                    "{message}; restoring the previous Cluster DNS answer failed: {restore}"
                                )
                            }),
                        });
                    }
                };
            }
            clusters::router_lan_published(id, router.lan_ip.as_deref())
                .await
                .map_err(db_error)?;
        }
        if plan.uses_dns() {
            grace().await;
        }
        // Only the Router's current addresses stay trusted.
        filters(state, &plan, &[router_name], &current).await?;
        clusters::finish_router_lan_change(id)
            .await
            .map_err(db_error)?;
        Ok(json!({
            "cluster_id": id,
            "router": router_name,
            "probed": probed,
            "dns": dns,
            "removed_sources": pending.obsolete,
        }))
    })
    .await
}

/// The Cluster's stored answers as the hub last acknowledged them: the Router answer names the Router LAN address
/// of its last acknowledged publication, even when an interrupted attempt already stored the new one.
fn restorable(
    (router, direct): vpn::StoredAnswers,
    pending: &clusters::RouterLanChange,
) -> vpn::StoredAnswers {
    let router = router.map(|mut answer| {
        answer.router_lan = pending
            .published_lan
            .as_deref()
            .and_then(|ip| ip.parse().ok());
        answer.lan_members.retain(|member| *member != pending.node);
        if answer.router_lan.is_some() {
            answer.lan_members.push(pending.node.clone());
            answer.lan_members.sort_unstable();
        }
        answer
    });
    (router, direct)
}

/// Finishes every Router LAN change a Gateway restart interrupted, holding each Cluster as the `node:update` did. A
/// change whose Cluster no longer has that active Router ends: a full Router apply, a deactivation or a mode change
/// already set the owners' sources. A failure stays listed for the same `node:update` to retry.
pub async fn resume_router_lan_changes(state: AppState) {
    let pending = match clusters::router_lan_changes().await {
        Ok(pending) => pending,
        Err(error) => {
            tracing::error!(%error, "could not read unfinished Cluster Router LAN changes");
            return;
        }
    };
    for change in pending {
        let id = change.cluster_id;
        let result = async {
            let _lock = RouteChanges::lock(&state, [change.node.as_str()]).await?;
            let cluster = clusters::get(id).await.map_err(db_error)?;
            let live = cluster.as_ref().is_some_and(|cluster| {
                cluster.mode == Mode::Router
                    && cluster.retiring_router.is_none()
                    && cluster.active_router() == Some(change.node.as_str())
            });
            if !live {
                end_router_lan_change(id).await?;
                return Ok(Value::Null);
            }
            let refreshed = refresh_router_lan(&state, id, &change.node).await?;
            vpn::refresh_peers(&state).await;
            Ok::<_, JobError>(refreshed)
        }
        .await;
        if let Err(error) = result {
            tracing::warn!(cluster = id, node = %change.node, %error,
                "the Cluster Router's LAN change stays unfinished; repeat its node:update to retry");
        }
    }
}

async fn apply_pki(state: &AppState, node: &str, action: &str) -> JobResult {
    let pki = crate::pki::for_node(node, &state.domain_suffix)
        .await
        .map_err(|error| JobError::coded("cluster.pki_failed", error))?;
    send_action(state, node, action, json!({ "pki": pki })).await
}

async fn filters(
    state: &AppState,
    plan: &Plan,
    excluded: &[&str],
    sources: &[String],
) -> Result<(), JobError> {
    let mut result = Ok(());
    for node in plan
        .nodes
        .keys()
        .filter(|node| plan.routes_on(node) && !excluded.contains(&node.as_str()))
    {
        let changed = configure(
            state,
            plan.cluster.id,
            node,
            Some(Config {
                member_sources: sources.to_vec(),
                ..Config::default()
            }),
        )
        .await;
        result = result.and(changed.map(|_| ()));
    }
    result
}

async fn stage(
    state: &AppState,
    plan: &Plan,
    router: &Node,
    old: Option<&Node>,
) -> Result<(), JobError> {
    // The old Router keeps its sites and can reach the same member upstreams throughout staging.
    let mut excluded = vec![router.name.as_str()];
    let both = if let Some(old) = old {
        excluded.push(&old.name);
        sources([router, old])
    } else {
        Vec::new()
    };
    for node in plan
        .nodes
        .keys()
        .filter(|node| *node != &router.name && plan.routes_on(node))
    {
        apply_pki(state, node, action::PKI_RENEW).await?;
    }
    filters(state, plan, &excluded, &both).await?;
    let (config, probes) = plan.router_config(router)?;
    configure(state, plan.cluster.id, &router.name, Some(config)).await?;
    probe_router(state, &router.name, &probes).await
}

async fn probe_router(state: &AppState, router: &str, probes: &[Probe]) -> Result<(), JobError> {
    for chunk in probes.chunks(32) {
        send_action(
            state,
            router,
            action::CLUSTER_ROUTER_PROBE,
            json!(Probes {
                probes: chunk.to_vec()
            }),
        )
        .await?;
    }
    Ok(())
}

async fn restore(
    state: &AppState,
    plan: &Plan,
    candidate: &Node,
    old: Option<&Node>,
) -> Result<(), JobError> {
    let id = plan.cluster.id;
    let (excluded, allowed) = match old {
        Some(old) => (
            vec![old.name.as_str(), candidate.name.as_str()],
            sources([old]),
        ),
        None => (vec![candidate.name.as_str()], Vec::new()),
    };
    let config = (old.is_some() && plan.routes_on(&candidate.name)).then(|| Config {
        member_sources: allowed.clone(),
        ..Config::default()
    });
    let candidate = configure(state, id, &candidate.name, config).await;
    let members = filters(state, plan, &excluded, &allowed).await;
    candidate?;
    members?;
    let c = &plan.cluster;
    let original = c.router.as_deref();
    record(c, original, original.map(|_| "active"), None, c.state).await
}

async fn grace() {
    // One deadline for DNS cache expiry, after an acknowledged hub update.
    #[cfg(not(any(test, feature = "test-fixtures")))]
    tokio::time::sleep(Duration::from_secs(
        u64::from(orbit_proto::cluster::DNS_TTL) + 1,
    ))
    .await;
    #[cfg(any(test, feature = "test-fixtures"))]
    tokio::time::sleep(Duration::ZERO).await;
}

async fn serve(state: &AppState, plan: &Plan, router: &Node, change: Change) -> JobResult {
    let c = &plan.cluster;
    let retry = c.router_status.as_deref() == Some("activating");
    let old_name = if retry {
        c.retiring_router.as_deref()
    } else {
        c.router
            .as_deref()
            .filter(|name| matches!(change, Change::Set) && *name != router.name)
    };
    let old = old_name.map(|name| plan.node(name)).transpose()?;
    if plan.uses_dns() {
        vpn::cluster_dns_ready().await?;
    }
    if !retry {
        apply_pki(state, &router.name, action::CLUSTER_ROUTER_PREPARE).await?;
        record(
            c,
            c.router.as_deref(),
            Some("staging"),
            matches!(change, Change::Set).then_some(router.name.as_str()),
            c.state,
        )
        .await?;
        let staged = async {
            stage(state, plan, router, old).await?;
            cancel::wait(std::future::ready(Ok(()))).await
        }
        .await;
        if let Err(error) = staged {
            return Err(
                match cancel::settling(restore(state, plan, router, old)).await {
                    Ok(_) => error,
                    Err(restore) => error.map_message(|message| {
                        format!("{message}; restoring Cluster sites failed: {restore}")
                    }),
                },
            );
        }
        let previous = previous_answer(c.id).await?;
        record(
            c,
            Some(&router.name),
            Some("activating"),
            old_name,
            State::Active,
        )
        .await?;
        return cancel::settling(async {
            match publish(state, plan, router).await {
                Ok(dns) => finish_cutover(state, plan, router, old, dns).await,
                // The hub kept its prior answers: clients still reach the prior Router, which stays selected.
                Err(error) => Err(revert(state, plan, router, old, previous.as_ref(), error).await),
            }
        })
        .await;
    }
    cancel::settling(async {
        let dns = publish(state, plan, router).await?;
        finish_cutover(state, plan, router, old, dns).await
    })
    .await
}

/// The Cluster's stored private DNS answer before a Router change.
async fn previous_answer(id: i64) -> Result<Option<ClusterAnswer>, JobError> {
    Ok(db::vpn::cluster_answers()
        .await
        .map_err(db_error)?
        .into_iter()
        .find(|answer| answer.cluster_id == id))
}

/// Publishes the Cluster's private DNS answers for `router` once it passed its probes.
async fn publish(state: &AppState, plan: &Plan, router: &Node) -> JobResult {
    if plan.uses_dns() {
        vpn::cluster_dns_switch(state, &plan.dns(router)?).await
    } else {
        Ok(Value::Null)
    }
}

/// Rejects a cutover whose DNS publication failed: restores the stored answer, the prior Router selection and
/// member access, and removes the candidate's Cluster sites.
async fn revert(
    state: &AppState,
    plan: &Plan,
    candidate: &Node,
    old: Option<&Node>,
    previous: Option<&ClusterAnswer>,
    error: JobError,
) -> JobError {
    let id = plan.cluster.id;
    let answer = match previous {
        Some(answer) => db::vpn::set_cluster_answer(answer, Utc::now()).await,
        None => db::vpn::delete_cluster_answer(id).await.map(|_| ()),
    }
    .map_err(db_error);
    // Republishing the prior zone is a no-op when the hub refused the change; it fails safe otherwise.
    let published = match answer {
        Ok(()) if plan.uses_dns() => vpn::publish_cluster_dns(state).await.map(|_| ()),
        other => other,
    };
    let restored = restore(state, plan, candidate, old).await;
    match published.and(restored) {
        Ok(()) => error,
        Err(restore) => error.map_message(|message| {
            format!("{message}; restoring the prior Cluster Router failed: {restore}")
        }),
    }
}

async fn finish_cutover(
    state: &AppState,
    plan: &Plan,
    router: &Node,
    old: Option<&Node>,
    dns: Value,
) -> JobResult {
    let c = &plan.cluster;
    let old_name = old.map(|node| node.name.as_str());
    if plan.uses_dns() && (old.is_some() || !plan.routes.is_empty()) {
        grace().await;
    }
    // Lock the members onto the new Router first: the retiring Router then reaches nothing it still proxies.
    filters(
        state,
        plan,
        &[&router.name, old_name.unwrap_or(&router.name)],
        &sources([router]),
    )
    .await?;
    let withdrawn = match old {
        Some(old) => {
            let config = plan.routes_on(&old.name).then(|| Config {
                member_sources: sources([router]),
                ..Config::default()
            });
            withdraw_router(state, c.id, &old.name, config).await
        }
        None => Value::Null,
    };
    record(c, Some(&router.name), Some("active"), None, State::Active).await?;
    end_lan_refreshes(c.id).await?;
    vpn::sync_cluster_peers_now(state).await;
    Ok(json!({"router": router.name, "dns": dns, "withdrawn": withdrawn}))
}

/// Ends every member's unfinished LAN refresh once a full Router apply converged the whole Cluster on the members'
/// current addresses: the Router no longer admits any obsolete one.
async fn end_lan_refreshes(id: i64) -> Result<(), JobError> {
    clusters::finish_cluster_lan_refreshes(id)
        .await
        .map_err(db_error)?;
    end_router_lan_change(id).await
}

/// Ends the Router's unfinished LAN change once a full Router apply, a deactivation or a mode change set every Route
/// owner's sources from the Router's current addresses, or opened them.
async fn end_router_lan_change(id: i64) -> Result<(), JobError> {
    clusters::finish_router_lan_change(id)
        .await
        .map_err(db_error)
}

/// Withdraws the Cluster's DNS answers and every member's and Router's configuration. Members must answer; the
/// `routers` are withdrawn last and best-effort.
async fn release(state: &AppState, plan: &Plan, routers: &[&str]) -> Result<Vec<Value>, JobError> {
    let c = &plan.cluster;
    if plan.uses_dns() {
        vpn::cluster_dns_withdraw(state, c.id).await?;
        grace().await;
    }
    for node in plan
        .nodes
        .keys()
        .filter(|node| !routers.contains(&node.as_str()) && plan.routes_on(node))
    {
        configure(state, c.id, node, None).await?;
    }
    let mut withdrawn = Vec::new();
    for router in routers {
        withdrawn.push(withdraw_router(state, c.id, router, None).await);
    }
    Ok(withdrawn)
}

/// A forced Router unset of a Cluster stuck in `activating` or `deactivating` (a dead Router): opens the members,
/// withdraws DNS and every Router, and leaves the Cluster inactive without a Router.
async fn recover(state: &AppState, plan: &Plan, router: &Node) -> JobResult {
    let c = &plan.cluster;
    if plan.uses_dns() {
        vpn::cluster_dns_ready().await?;
    }
    let mut routers = vec![router.name.as_str()];
    if let Some(retiring) = c.retiring_router.as_deref().filter(|r| *r != router.name) {
        routers.push(retiring);
    }
    let withdrawn = cancel::settling(async {
        filters(state, plan, &routers, &[]).await?;
        release(state, plan, &routers).await
    })
    .await?;
    record(c, None, None, None, State::Inactive).await?;
    end_router_lan_change(c.id).await?;
    Ok(json!({"router": null, "withdrawn": withdrawn}))
}

async fn withdraw(state: &AppState, plan: &Plan, router: &Node, change: Change) -> JobResult {
    let c = &plan.cluster;
    if matches!(change, Change::Unset) && stuck(c) {
        return recover(state, plan, router).await;
    }
    let withdrawn = if matches!(change, Change::Deactivate) {
        if plan.uses_dns() {
            vpn::cluster_dns_ready().await?;
        }
        if c.state == State::Active {
            record(
                c,
                Some(&router.name),
                Some("deactivating"),
                None,
                State::Active,
            )
            .await?;
            let opened = filters(state, plan, &[&router.name], &[]).await;
            if let Err(error) = opened {
                let restored = cancel::settling(async {
                    filters(state, plan, &[&router.name], &sources([router])).await?;
                    record(c, Some(&router.name), Some("active"), None, State::Active).await
                })
                .await;
                return Err(match restored {
                    Ok(()) => error,
                    Err(restore) => error.map_message(|message| {
                        format!("{message}; restoring member access failed: {restore}")
                    }),
                });
            }
            record(
                c,
                Some(&router.name),
                Some("deactivating"),
                None,
                State::Inactive,
            )
            .await?;
        }
        let mut released = cancel::settling(release(state, plan, &[&router.name])).await?;
        released.pop().unwrap_or(Value::Null)
    } else {
        // A forced unset: the Router may be gone.
        withdraw_router(state, c.id, &router.name, None).await
    };
    let remains = matches!(change, Change::Deactivate).then_some(router.name.as_str());
    let state_after = if remains.is_some() {
        State::Inactive
    } else {
        c.state
    };
    record(c, remains, remains.map(|_| "active"), None, state_after).await?;
    end_router_lan_change(c.id).await?;
    vpn::sync_cluster_peers_now(state).await;
    Ok(json!({"router": remains, "withdrawn": withdrawn}))
}

/// Whether the Cluster is stuck between Routers: only a forced unset may then clear its Router.
pub fn stuck(cluster: &Cluster) -> bool {
    matches!(
        cluster.router_status.as_deref(),
        Some("activating" | "deactivating")
    )
}

pub async fn job(state: AppState, id: i64, node: String, change: Change) -> JobResult {
    let plan = Plan::load(id).await?;
    let router = plan.node(&node)?;
    match change {
        Change::Set if plan.cluster.state == State::Inactive => {
            apply_pki(&state, &node, action::CLUSTER_ROUTER_PREPARE).await?;
            record(
                &plan.cluster,
                Some(&node),
                Some("active"),
                None,
                State::Inactive,
            )
            .await?;
            Ok(json!({"router": node}))
        }
        Change::Set | Change::Activate => serve(&state, &plan, router, change).await,
        Change::Unset | Change::Deactivate => withdraw(&state, &plan, router, change).await,
    }
}

async fn record_membership(
    id: i64,
    member: &str,
    change: MembershipChange,
    dns: Option<&ClusterAnswer>,
) -> Result<(), JobError> {
    if let Some(answer) = dns {
        vpn::validate_cluster_dns(answer)?;
    }
    // A concurrent VPN refresh must see the membership and its DNS answer in the same snapshot.
    db::transaction(async |_| {
        let now = Utc::now();
        match change {
            MembershipChange::Add => clusters::add_member(id, member, now).await?,
            MembershipChange::Remove => {
                clusters::remove_member(id, member, now).await?;
                // A member that leaves takes its unfinished LAN refresh with it.
                clusters::finish_lan_refresh(member).await?;
            }
        }
        if let Some(answer) = dns {
            db::vpn::set_cluster_answer(answer, now).await?;
        } else {
            db::vpn::delete_cluster_answer(id).await?;
        }
        let updated = clusters::get(id)
            .await?
            .ok_or_else(|| laravel::Error::msg("Cluster disappeared during membership change"))?;
        crate::realtime::cluster_changed(&updated, crate::realtime::ClusterChange::Updated).await
    })
    .await
    .map_err(db_error)
}

fn restored(error: JobError, recovery: JobResult) -> JobError {
    match recovery {
        Ok(_) => error,
        Err(restore) => error.map_message(|message| {
            format!("{message}; restoring Caddy configuration failed: {restore}")
        }),
    }
}

pub async fn node_add_job(state: AppState, id: i64, router: String, member: String) -> JobResult {
    let mut candidate = Plan::load_live(id).await?;
    let (original, _) = candidate.router_config(candidate.node(&router)?)?;
    let node = db::get_node(&member)
        .await
        .map_err(db_error)?
        .ok_or_else(|| JobError::coded("node.not_found", "The joining Node was removed."))?;
    let has_lan = node.lan_ip.is_some();
    candidate.nodes.insert(member.clone(), node);
    candidate.routes.extend(
        clusters::node_private_routes(&member)
            .await
            .map_err(db_error)?,
    );
    candidate.routes.sort_unstable();
    let has_routes = candidate.routes_on(&member);
    if candidate.uses_dns() || has_lan {
        vpn::cluster_dns_ready().await?;
    }
    let router_node = candidate.node(&router)?;
    let dns = candidate
        .uses_dns()
        .then(|| candidate.dns(router_node))
        .transpose()?;
    let (config, probes) = candidate.router_config(router_node)?;
    if has_routes {
        apply_pki(&state, &member, action::PKI_RENEW).await?;
    }
    let staged = async {
        configure(&state, id, &router, Some(config)).await?;
        if has_routes {
            probe_router(&state, &router, &probes).await?;
        }
        cancel::wait(std::future::ready(Ok(()))).await
    }
    .await;

    cancel::settling(async {
        let committed = match staged {
            Ok(()) => record_membership(id, &member, MembershipChange::Add, dns.as_ref()).await,
            Err(error) => Err(error),
        };
        if let Err(error) = committed {
            return Err(restored(
                error,
                configure(&state, id, &router, Some(original)).await,
            ));
        }
        if dns.is_some() {
            vpn::publish_cluster_dns(&state).await?;
        }
        if has_routes {
            grace().await;
            configure(
                &state,
                id,
                &member,
                Some(Config {
                    member_sources: candidate.member_sources(router_node),
                    ..Config::default()
                }),
            )
            .await?;
        }
        if dns.is_some() {
            vpn::sync_cluster_peers_now(&state).await;
        } else {
            // Even without Cluster DNS, membership changes `clustered_nodes` (and `<member>` suffixes) in the zone.
            vpn::publish_now(&state).await;
        }
        Ok(json!({"cluster_id": id, "node": member, "router": router}))
    })
    .await
}

pub async fn node_remove_job(
    state: AppState,
    id: i64,
    router: String,
    member: String,
) -> JobResult {
    let mut after = Plan::load_live(id).await?;
    let used_dns = after.uses_dns();
    let has_routes = after.routes_on(&member);
    let previous_dns = has_routes
        .then(|| after.dns(after.node(&router)?))
        .transpose()?;
    after.nodes.remove(&member);
    after.routes.retain(|(_, owner)| owner != &member);
    let router_node = after.node(&router)?;
    let (config, _) = after.router_config(router_node)?;
    let dns = after
        .uses_dns()
        .then(|| after.dns(router_node))
        .transpose()?;
    if used_dns || dns.is_some() {
        vpn::cluster_dns_ready().await?;
    }
    if has_routes {
        configure(&state, id, &member, None).await?;
    } else {
        cancel::wait(std::future::ready(Ok(()))).await?;
    }

    cancel::settling(async {
        if let Err(error) =
            record_membership(id, &member, MembershipChange::Remove, dns.as_ref()).await
        {
            if has_routes {
                return Err(restored(
                    error,
                    configure(
                        &state,
                        id,
                        &member,
                        Some(Config {
                            member_sources: after.member_sources(router_node),
                            ..Config::default()
                        }),
                    )
                    .await,
                ));
            }
            return Err(error);
        }
        if let Some(previous_dns) = previous_dns.as_ref() {
            if let Err(error) = vpn::publish_cluster_dns(&state).await {
                // Both paths must stay open because the hub may have applied the new zone.
                // Restore membership so future Router updates also keep serving this Node.
                return Err(
                    match record_membership(id, &member, MembershipChange::Add, Some(previous_dns))
                        .await
                    {
                        Ok(()) => error,
                        Err(restore) => error.map_message(|message| {
                            format!("{message}; restoring Cluster membership failed: {restore}")
                        }),
                    },
                );
            }
            // Keep the old Router proxies through the TTL for clients that cached its address.
            grace().await;
        }
        configure(&state, id, &router, Some(config)).await?;
        let published_dns = previous_dns.is_some() || (!has_routes && (used_dns || dns.is_some()));
        if !has_routes && (used_dns || dns.is_some()) {
            vpn::publish_cluster_dns(&state).await?;
        }
        vpn::sync_cluster_lan_firewall_for(&state, &member).await;
        if published_dns {
            vpn::sync_cluster_peers_now(&state).await;
        } else {
            // Even without Cluster DNS, membership changes `clustered_nodes` (and `<member>` suffixes) in the zone.
            vpn::publish_now(&state).await;
        }
        Ok(json!({"cluster_id": id, "node": member, "router": router}))
    })
    .await
}

/// The routing mode `cluster:mode:set` selects. Leaving `direct` always names its Router explicitly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Direct,
    Router(String),
}

/// Records a Cluster's routing mode with its Router fields, and announces the change.
async fn record_routing(
    cluster: &Cluster,
    mode: Mode,
    router: Option<&str>,
    status: Option<&str>,
    retiring: Option<&str>,
) -> Result<(), JobError> {
    db::transaction(async |_| {
        clusters::set_routing(cluster.id, mode, router, status, retiring, Utc::now()).await?;
        let updated = clusters::get(cluster.id).await?.ok_or_else(|| {
            laravel::Error::msg("Cluster disappeared during a routing mode change")
        })?;
        crate::realtime::cluster_changed(&updated, crate::realtime::ClusterChange::Updated).await
    })
    .await
    .map_err(db_error)
}

/// Sends `probes` to `node` and requires its Technician to report the direct-client capability. An older Technician
/// omits it: it is refused by capability, never by version.
async fn probe_capable(state: &AppState, node: &str, probes: &[Probe]) -> Result<(), JobError> {
    let batches: Vec<&[Probe]> = if probes.is_empty() {
        vec![&[]]
    } else {
        probes.chunks(32).collect()
    };
    for batch in batches {
        let reply = send_action(
            state,
            node,
            action::CLUSTER_ROUTER_PROBE,
            json!(Probes {
                probes: batch.to_vec()
            }),
        )
        .await?;
        require_capability(node, &reply)?;
    }
    Ok(())
}

/// Whether a `route.cluster_probe` reply reports the direct-client capability.
fn require_capability(node: &str, reply: &Value) -> Result<(), JobError> {
    let capable = serde_json::from_value::<ProbeReport>(reply.clone())
        .is_ok_and(|report| report.direct_client_policy);
    if capable {
        Ok(())
    } else {
        Err(JobError::coded(
            "cluster.direct_capability_missing",
            format_args!(
                "Node {node}'s Technician cannot enforce a direct-client policy. Update it before selecting direct mode."
            ),
        ))
    }
}

/// A member's Cluster configuration: its own sites admit `member_sources` (Router trust) and, when `direct` is
/// given, those direct clients. The Router keeps its proxies.
fn member_config(
    plan: &Plan,
    node: &str,
    router: Option<&Node>,
    direct: Option<&[String]>,
) -> Result<Option<Config>, JobError> {
    let direct_clients = direct.map_or_else(Vec::new, |clients| plan.direct_policy(node, clients));
    if let Some(router) = router.filter(|r| r.name == node) {
        let (config, _) = plan.router_config(router)?;
        return Ok(Some(Config {
            direct_clients,
            ..config
        }));
    }
    if !plan.routes_on(node) {
        return Ok(None);
    }
    Ok(Some(Config {
        member_sources: router.map(|r| sources([r])).unwrap_or_default(),
        direct_clients,
        ..Config::default()
    }))
}

/// Configures every member that serves private names (and the Router) with [`member_config`].
async fn configure_owners(
    state: &AppState,
    plan: &Plan,
    router: Option<&Node>,
    direct: Option<&[String]>,
) -> Result<(), JobError> {
    let mut result = Ok(());
    for node in plan.nodes.keys() {
        let is_router = router.is_some_and(|r| &r.name == node);
        if !is_router && !plan.routes_on(node) {
            continue;
        }
        let config = member_config(plan, node, router, direct)?;
        let changed = configure(state, plan.cluster.id, node, config).await;
        result = result.and(changed.map(|_| ()));
    }
    result
}

/// Switches the Cluster's routing mode in reversible stages, publishing DNS only for proved names.
pub async fn mode_job(state: AppState, id: i64, target: Target) -> JobResult {
    let plan = Plan::load(id).await?;
    match target {
        Target::Direct => to_direct(&state, &plan).await,
        Target::Router(name) => {
            let router = plan.node(&name)?;
            to_router(&state, &plan, router).await
        }
    }
}

/// `router -> direct`: stage member direct access while the Router still serves, prove every name, publish the
/// proved owner answers, wait [`orbit_proto::cluster::DNS_TTL`], then withdraw the Router.
async fn to_direct(state: &AppState, plan: &Plan) -> JobResult {
    let c = &plan.cluster;
    if c.mode == Mode::Direct {
        return retry_direct(state, plan).await;
    }
    if c.tld.is_some() {
        return Err(JobError::coded(
            "cluster.direct_tld_ambiguous",
            "A Cluster TLD is a catch-all no single member owns. Clear it before selecting direct mode.",
        ));
    }
    let router = c.router.as_deref().map(|r| plan.node(r)).transpose()?;
    if plan.uses_dns() {
        vpn::cluster_dns_ready().await?;
    }
    // Capability first, before any member changes.
    for node in plan.nodes.keys() {
        probe_capable(state, node, &[]).await?;
    }
    let answer = plan.direct_answer()?;
    vpn::validate_direct_dns(&answer)?;
    let Some(router) = router else {
        // No Router and, while active, no private Route: nothing to stage or publish.
        record_routing(c, Mode::Direct, None, None, None).await?;
        return Ok(json!({"mode": "direct", "dns": null, "withdrawn": null}));
    };
    record_routing(c, Mode::Router, Some(&router.name), Some("staging"), None).await?;
    let clients = plan.direct_sources();
    let staged = async {
        stage_direct(state, plan, Some(router), &clients, true, true).await?;
        cancel::wait(std::future::ready(Ok(()))).await
    }
    .await;
    if let Err(error) = staged {
        let restored = cancel::settling(restore_router_mode(state, plan, router)).await;
        return Err(restored_with(error, restored));
    }
    let previous = vpn::cluster_dns_stored(c.id).await?;
    record_routing(
        c,
        Mode::Direct,
        None,
        Some("withdrawing"),
        Some(&router.name),
    )
    .await?;
    cancel::settling(async {
        let published = if plan.uses_dns() {
            vpn::cluster_dns_direct(state, &answer).await
        } else {
            Ok(Value::Null)
        };
        match published {
            Ok(dns) => finish_direct(state, plan, Some(router), dns).await,
            Err(error) => {
                let dns = if plan.uses_dns() {
                    vpn::cluster_dns_restore(state, c.id, &previous)
                        .await
                        .map(|_| ())
                } else {
                    Ok(())
                };
                let restored = restore_router_mode(state, plan, router).await;
                Err(restored_with(error, dns.and(restored)))
            }
        }
    })
    .await
}

/// Stages direct access in proved steps while `router` (when there is one) keeps serving. With `prove_deny`, first
/// an empty (deny-all) policy each owner must enforce against its own direct request; then the real policy each owner
/// must admit on every published address. A Router that owns no name is reconfigured best-effort when
/// `router_required` is false, so a dead retiring Router cannot wedge a retry.
async fn stage_direct(
    state: &AppState,
    plan: &Plan,
    router: Option<&Node>,
    clients: &[String],
    prove_deny: bool,
    router_required: bool,
) -> Result<(), JobError> {
    let owners = plan.owners();
    let is_router = |owner: &str| router.is_some_and(|r| r.name == owner);
    if prove_deny {
        // The Router admits the whole WireGuard network on its own sites, so it proves only the allowed decision.
        for owner in owners.iter().copied().filter(|o| !is_router(o)) {
            configure(
                state,
                plan.cluster.id,
                owner,
                member_config(plan, owner, router, Some(&[]))?,
            )
            .await?;
            probe_capable(state, owner, &plan.direct_probes(owner, Access::Denied)?).await?;
        }
    }
    for owner in owners.iter().copied().filter(|o| !is_router(o)) {
        configure(
            state,
            plan.cluster.id,
            owner,
            member_config(plan, owner, router, Some(clients))?,
        )
        .await?;
    }
    if let Some(router) = router {
        let config = member_config(plan, &router.name, Some(router), Some(clients))?;
        if router_required || plan.routes_on(&router.name) {
            configure(state, plan.cluster.id, &router.name, config).await?;
        } else if let Err(error) = configure(state, plan.cluster.id, &router.name, config).await {
            tracing::warn!(cluster = plan.cluster.id, node = %router.name, %error,
                "the retiring Cluster Router kept its configuration");
        }
    }
    for owner in &owners {
        probe_capable(state, owner, &plan.direct_probes(owner, Access::Allowed)?).await?;
    }
    Ok(())
}

/// Retries a `router -> direct` cutover recorded as `direct` with `router_status: withdrawing`. Nothing about what
/// the hub serves or what the members admit is trusted: the retry proves capability and every name again (with the
/// deny check unless the hub already holds exactly these direct answers, which members must keep admitting), keeps
/// the retiring Router serving, publishes the proved answers, and only then withdraws the Router. A failure before
/// publication leaves members admitting both the Router and direct clients, so whichever answer the hub serves
/// works, and the same request retries again.
async fn retry_direct(state: &AppState, plan: &Plan) -> JobResult {
    let c = &plan.cluster;
    let retiring = c
        .retiring_router
        .as_deref()
        .map(|r| plan.node(r))
        .transpose()?;
    if plan.uses_dns() {
        vpn::cluster_dns_ready().await?;
    }
    for node in plan.nodes.keys() {
        probe_capable(state, node, &[]).await?;
    }
    let answer = plan.direct_answer()?;
    vpn::validate_direct_dns(&answer)?;
    let stored = vpn::cluster_dns_stored(c.id).await?;
    let serving_direct = stored.0.is_none() && stored.1.as_ref() == Some(&answer);
    let clients = plan.direct_sources();
    let staged = async {
        stage_direct(state, plan, retiring, &clients, !serving_direct, false).await?;
        cancel::wait(std::future::ready(Ok(()))).await
    }
    .await;
    staged?;
    cancel::settling(async {
        let dns = if plan.uses_dns() {
            match vpn::cluster_dns_direct(state, &answer).await {
                Ok(dns) => dns,
                // The hub kept its prior answers: store them again, so a later retry never mistakes the refused
                // direct answers for served ones.
                Err(error) => {
                    let restored = vpn::cluster_dns_restore(state, c.id, &stored)
                        .await
                        .map(|_| ());
                    return Err(restored_with(error, restored));
                }
            }
        } else {
            Value::Null
        };
        finish_direct(state, plan, retiring, dns).await
    })
    .await
}

/// Puts back Router-only access and the Router selection after a rejected `router -> direct` cutover.
async fn restore_router_mode(state: &AppState, plan: &Plan, router: &Node) -> Result<(), JobError> {
    configure_owners(state, plan, Some(router), None).await?;
    record_routing(
        &plan.cluster,
        Mode::Router,
        Some(&router.name),
        Some("active"),
        None,
    )
    .await
}

/// After publication: waits out cached Router answers, removes Router trust from every member and withdraws the
/// Router's proxies. Retryable through `cluster:mode:set`.
async fn finish_direct(
    state: &AppState,
    plan: &Plan,
    router: Option<&Node>,
    dns: Value,
) -> JobResult {
    let c = &plan.cluster;
    if plan.uses_dns() {
        grace().await;
    }
    let clients = plan.direct_sources();
    let members: Vec<_> = plan
        .owners()
        .into_iter()
        .filter(|o| router.is_none_or(|r| r.name != *o))
        .map(str::to_owned)
        .collect();
    for owner in &members {
        configure(
            state,
            c.id,
            owner,
            member_config(plan, owner, None, Some(&clients))?,
        )
        .await?;
    }
    let withdrawn = match router {
        // The former Router serves its own names directly: that must apply.
        Some(router) if plan.routes_on(&router.name) => {
            let config = member_config(plan, &router.name, None, Some(&clients))?;
            configure(state, c.id, &router.name, config).await?;
            json!({"node": router.name})
        }
        Some(router) => withdraw_router(state, c.id, &router.name, None).await,
        None => Value::Null,
    };
    record_routing(c, Mode::Direct, None, None, None).await?;
    end_router_lan_change(c.id).await?;
    Ok(json!({"mode": "direct", "dns": dns, "withdrawn": withdrawn}))
}

/// `direct -> router`: stage the Router's proxies while members keep direct access, prove the Router and its
/// upstreams, publish the Router's answers, wait [`orbit_proto::cluster::DNS_TTL`], then remove direct access.
async fn to_router(state: &AppState, plan: &Plan, router: &Node) -> JobResult {
    let c = &plan.cluster;
    if c.mode == Mode::Router {
        // Retry of a published cutover whose cleanup failed.
        return cancel::settling(async {
            let dns = publish(state, plan, router).await?;
            finish_router(state, plan, router, dns).await
        })
        .await;
    }
    if plan.uses_dns() {
        vpn::cluster_dns_ready().await?;
    }
    apply_pki(state, &router.name, action::CLUSTER_ROUTER_PREPARE).await?;
    record_routing(c, Mode::Direct, Some(&router.name), Some("staging"), None).await?;
    let clients = plan.direct_sources();
    let staged = async {
        for node in plan.owners().into_iter().filter(|o| *o != router.name) {
            apply_pki(state, node, action::PKI_RENEW).await?;
        }
        configure_owners(state, plan, Some(router), Some(&clients)).await?;
        let (_, probes) = plan.router_config(router)?;
        probe_router(state, &router.name, &probes).await?;
        cancel::wait(std::future::ready(Ok(()))).await
    }
    .await;
    if let Err(error) = staged {
        let restored = cancel::settling(restore_direct_mode(state, plan, router, &clients)).await;
        return Err(restored_with(error, restored));
    }
    let previous = vpn::cluster_dns_stored(c.id).await?;
    record_routing(
        c,
        Mode::Router,
        Some(&router.name),
        Some("activating"),
        None,
    )
    .await?;
    cancel::settling(async {
        match publish(state, plan, router).await {
            Ok(dns) => finish_router(state, plan, router, dns).await,
            Err(error) => {
                let dns = if plan.uses_dns() {
                    vpn::cluster_dns_restore(state, c.id, &previous)
                        .await
                        .map(|_| ())
                } else {
                    Ok(())
                };
                let restored = restore_direct_mode(state, plan, router, &clients).await;
                Err(restored_with(error, dns.and(restored)))
            }
        }
    })
    .await
}

/// Puts back direct-only access after a rejected `direct -> router` cutover and withdraws the candidate's proxies.
async fn restore_direct_mode(
    state: &AppState,
    plan: &Plan,
    router: &Node,
    clients: &[String],
) -> Result<(), JobError> {
    let c = &plan.cluster;
    let mut result = Ok(());
    for owner in plan.owners() {
        let config = member_config(plan, owner, None, Some(clients))?;
        result = result.and(configure(state, c.id, owner, config).await.map(|_| ()));
    }
    if !plan.routes_on(&router.name) {
        withdraw_router(state, c.id, &router.name, None).await;
    }
    result?;
    record_routing(c, Mode::Direct, None, None, None).await
}

async fn finish_router(state: &AppState, plan: &Plan, router: &Node, dns: Value) -> JobResult {
    if plan.uses_dns() {
        grace().await;
    }
    configure_owners(state, plan, Some(router), None).await?;
    record_routing(
        &plan.cluster,
        Mode::Router,
        Some(&router.name),
        Some("active"),
        None,
    )
    .await?;
    end_lan_refreshes(plan.cluster.id).await?;
    Ok(json!({"mode": "router", "router": router.name, "dns": dns}))
}

fn restored_with(error: JobError, restored: Result<(), JobError>) -> JobError {
    match restored {
        Ok(()) => error,
        Err(restore) => error.map_message(|message| {
            format!("{message}; restoring the prior routing mode failed: {restore}")
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(name: &str, wireguard: Option<&str>, lan: Option<&str>, https: Option<u16>) -> Node {
        Node {
            name: name.into(),
            host: "10.0.0.5".into(),
            version: None,
            created_at: Utc::now(),
            roles: Vec::new(),
            nats_key: None,
            seal_key: None,
            platform: "linux".into(),
            wireguard_public_key: None,
            wireguard_ip: wireguard.map(Into::into),
            lan_ip: lan.map(Into::into),
            dns_server_override: None,
            agent: true,
            settings: orbit_proto::RoleSettings {
                caddy_https_port: https,
                ..Default::default()
            },
            offline_since: None,
        }
    }

    fn plan(nodes: Vec<Node>, routes: &[(&str, &str)]) -> Plan {
        let now = Utc::now();
        Plan {
            cluster: Cluster {
                id: 1,
                name: "Production".into(),
                tld: Some("prod".into()),
                state: State::Active,
                mode: Mode::Router,
                router: None,
                router_status: None,
                retiring_router: None,
                nodes: nodes.iter().map(|n| n.name.clone()).collect(),
                created_at: now,
                updated_at: now,
            },
            nodes: nodes.into_iter().map(|n| (n.name.clone(), n)).collect(),
            routes: routes
                .iter()
                .map(|(domain, owner)| ((*domain).into(), (*owner).into()))
                .collect(),
            obsolete: BTreeMap::new(),
            applied: BTreeMap::new(),
            router_obsolete: Vec::new(),
            router_dns_lan: None,
        }
    }

    fn addresses(probes: &[Probe], domain: &str) -> Vec<String> {
        probes
            .iter()
            .filter(|probe| probe.domain == domain)
            .map(|probe| probe.address.clone())
            .collect()
    }

    #[test]
    fn an_overridden_router_port_still_probes_wireguard_and_lan_on_443() {
        let router = node(
            "router",
            Some("10.44.0.10"),
            Some("192.168.6.10"),
            Some(8444),
        );
        let plan = plan(
            vec![
                router.clone(),
                node("member", Some("10.44.0.12"), Some("192.168.6.12"), None),
            ],
            &[("local.prod", "router"), ("shop.prod", "member")],
        );
        let (proxies, probes) = plan.router_sites(&router).unwrap();
        assert_eq!(
            addresses(&probes, "local.prod"),
            ["10.44.0.10:443", "192.168.6.10:443"]
        );
        assert_eq!(
            addresses(&probes, "shop.prod"),
            ["192.168.6.12:443", "10.44.0.10:443", "192.168.6.10:443"]
        );
        assert!(
            probes.iter().all(
                |probe| !probe.address.starts_with("127.") && !probe.address.ends_with(":8444")
            )
        );
        assert_eq!(proxies.len(), 1);
        assert_eq!(proxies[0].upstream, "192.168.6.12:443");
    }

    #[test]
    fn a_router_without_lan_probes_only_wireguard_443_and_members_keep_their_ports() {
        let router = node("router", Some("10.44.0.10"), None, Some(8444));
        let plan = plan(
            vec![
                router.clone(),
                node("member", Some("10.44.0.12"), None, Some(8445)),
            ],
            &[("*.shop.prod", "member")],
        );
        let (proxies, probes) = plan.router_sites(&router).unwrap();
        assert_eq!(
            probes
                .iter()
                .map(|probe| (probe.domain.as_str(), probe.address.as_str()))
                .collect::<Vec<_>>(),
            [
                ("orbit-probe.shop.prod", "10.44.0.12:8445"),
                ("orbit-probe.shop.prod", "10.44.0.10:443"),
            ]
        );
        // The member upstream probe leaves from the Router's recorded address; its own listener probe from anywhere.
        assert_eq!(
            probes[0].allowed_sources,
            ["10.44.0.10".parse::<std::net::IpAddr>().unwrap()]
        );
        assert!(probes[1].allowed_sources.is_empty());
        assert_eq!(proxies[0].upstream, "10.44.0.12:8445");
    }

    #[test]
    fn a_member_lan_change_stages_beside_its_obsolete_sources_and_probes_only_its_upstream() {
        let router = node("router", Some("10.44.0.10"), Some("192.168.6.10"), None);
        let mut p = plan(
            vec![
                router.clone(),
                node("studio", Some("10.44.0.11"), Some("192.168.6.50"), None),
                node(
                    "other",
                    Some("10.44.0.12"),
                    Some("192.168.6.12"),
                    Some(8443),
                ),
            ],
            &[("studio.test", "studio"), ("other.test", "other")],
        );
        p.obsolete
            .insert("studio".into(), vec!["192.168.1.129".into()]);
        let wireguard = || "10.44.0.0/24".to_owned();
        assert_eq!(
            p.router_sources(wireguard()),
            [
                "10.44.0.0/24",
                "192.168.6.12",
                "192.168.6.10",
                "192.168.6.50",
                "192.168.1.129"
            ]
        );
        let (proxies, _) = p.router_sites(&router).unwrap();
        let upstreams: Vec<_> = proxies
            .iter()
            .map(|proxy| (proxy.domain.as_str(), proxy.upstream.as_str()))
            .collect();
        assert_eq!(
            upstreams,
            [
                ("studio.test", "192.168.6.50:443"),
                ("other.test", "192.168.6.12:8443")
            ]
        );
        let probes = p.upstream_probes(&router, "studio").unwrap();
        assert_eq!(addresses(&probes, "studio.test"), ["192.168.6.50:443"]);
        assert_eq!(probes.len(), 1);
        assert!(p.upstream_probes(&router, "router").unwrap().is_empty());
        // The obsolete address goes once the member's refresh converged.
        p.obsolete.remove("studio");
        assert!(
            !p.router_sources(wireguard())
                .contains(&"192.168.1.129".into())
        );
        // A cleared owner falls back to its WireGuard address.
        p.nodes.get_mut("studio").unwrap().lan_ip = None;
        let probes = p.upstream_probes(&router, "studio").unwrap();
        assert_eq!(addresses(&probes, "studio.test"), ["10.44.0.11:443"]);
    }

    #[test]
    fn a_router_lan_change_stages_old_and_new_sources_and_publishes_its_new_address() {
        let router = node("router", Some("10.44.0.10"), Some("192.168.7.10"), None);
        let mut p = plan(
            vec![
                router.clone(),
                node("a", Some("10.44.0.11"), Some("192.168.6.11"), None),
                node("b", Some("10.44.0.12"), Some("192.168.6.12"), None),
            ],
            &[("a.prod", "a"), ("b.prod", "b"), ("local.prod", "router")],
        );
        p.router_obsolete = vec!["192.168.6.10".into()];
        assert_eq!(
            p.member_sources(&router),
            ["10.44.0.10", "192.168.6.10", "192.168.7.10"]
        );
        // The listeners are the current addresses only; upstream probes accept only current sources.
        let (_, probes) = p.router_sites(&router).unwrap();
        assert!(
            probes
                .iter()
                .all(|probe| !probe.address.starts_with("192.168.6.10"))
        );
        assert_eq!(
            addresses(&probes, "local.prod"),
            ["10.44.0.10:443", "192.168.7.10:443"]
        );
        let upstream = probes
            .iter()
            .find(|probe| probe.address == "192.168.6.11:443")
            .unwrap();
        assert_eq!(
            upstream.allowed_sources,
            [
                "10.44.0.10".parse::<std::net::IpAddr>().unwrap(),
                "192.168.7.10".parse().unwrap()
            ]
        );
        // Until the new answer is acknowledged, other live changes keep publishing the old Router LAN address.
        p.router_dns_lan = Some(Some("192.168.6.10".parse().unwrap()));
        assert_eq!(
            p.dns(&router).unwrap().router_lan,
            Some("192.168.6.10".parse().unwrap())
        );
        let new = p.dns_at(&router, lan_of(&router)).unwrap();
        assert_eq!(new.router_lan, Some("192.168.7.10".parse().unwrap()));
        assert_eq!(new.lan_members, ["a", "b", "router"]);
        // A cleared Router LAN address leaves the Router out of the LAN members.
        p.router_dns_lan = Some(None);
        let old = p.dns(&router).unwrap();
        assert_eq!(old.router_lan, None);
        assert_eq!(old.lan_members, ["a", "b"]);
    }

    #[test]
    fn a_router_without_lan_reaches_every_owner_at_its_wireguard_address() {
        let mut router = node("router", Some("10.44.0.10"), None, None);
        let p = plan(
            vec![
                router.clone(),
                node("a", Some("10.44.0.11"), Some("192.168.6.11"), Some(8443)),
                node("b", None, Some("192.168.6.12"), None),
            ],
            &[("a.prod", "a")],
        );
        assert_eq!(p.upstream(&router, "a").unwrap(), "10.44.0.11:8443");
        assert_eq!(
            p.upstream(&router, "b").unwrap_err().code(),
            "route.target_invalid"
        );
        router.lan_ip = Some("192.168.6.10".into());
        assert_eq!(p.upstream(&router, "a").unwrap(), "192.168.6.11:8443");
        assert_eq!(p.upstream(&router, "b").unwrap(), "192.168.6.12:443");
    }

    #[test]
    fn a_failed_router_lan_publication_restores_the_last_acknowledged_answer() {
        let stored = ClusterAnswer {
            cluster_id: 1,
            tld: Some("prod".into()),
            names: vec!["a.prod".into()],
            router_address: "10.44.0.10".parse().unwrap(),
            // An interrupted attempt already stored the new answer.
            router_lan: None,
            lan_members: vec!["a".into()],
        };
        let pending = clusters::RouterLanChange {
            cluster_id: 1,
            node: "router".into(),
            obsolete: vec!["192.168.6.10".into()],
            published_lan: Some("192.168.6.10".into()),
            dns_published: false,
        };
        let (router, direct) = restorable((Some(stored.clone()), None), &pending);
        let router = router.unwrap();
        assert_eq!(router.router_lan, Some("192.168.6.10".parse().unwrap()));
        assert_eq!(router.lan_members, ["a", "router"]);
        assert_eq!(router.names, stored.names);
        assert!(direct.is_none());
    }

    #[test]
    fn a_router_without_a_wireguard_address_is_refused() {
        let router = node("router", None, Some("192.168.6.10"), None);
        let plan = plan(vec![router.clone()], &[("local.prod", "router")]);
        let Err(error) = plan.router_sites(&router) else {
            panic!("a Router without WireGuard has no client-facing listener");
        };
        assert_eq!(error.code(), "cluster.router_node_invalid");
    }
}
