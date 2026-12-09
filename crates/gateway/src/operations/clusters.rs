//! Ordered Cluster Router changes. The retiring Router stays published until the hub
//! acknowledges the new DNS answers and cached answers have had time to expire.

use std::{collections::BTreeMap, net::Ipv4Addr, time::Duration};

use chrono::Utc;
use orbit_proto::{
    action,
    cluster::{Config, Configure, Probe, Probes, Proxy},
};
use serde_json::{Value, json};

use super::{JobError, JobResult, cancel, send_action, send_order};
use crate::{
    AppState,
    access::WireGuardNetwork,
    db::{
        self, Node,
        clusters::{self, Cluster, State},
    },
    locks::{Claim, Key, ResourceKind},
    vpn::{self, zone::ClusterAnswer},
};

pub const ROUTER_SET: &str = "cluster.router_set";
pub const ROUTER_UNSET: &str = "cluster.router_unset";
pub const ACTIVATE: &str = "cluster.activate";
pub const DEACTIVATE: &str = "cluster.deactivate";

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
}

impl Plan {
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
        })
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

    fn dns(&self, router: &Node) -> Result<ClusterAnswer, JobError> {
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
        let router_lan = router
            .lan_ip
            .as_deref()
            .and_then(|ip| ip.parse::<Ipv4Addr>().ok());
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
                .filter(|n| n.lan_ip.is_some())
                .map(|n| n.name.clone())
                .collect(),
        })
    }

    fn router_config(&self, router: &Node) -> Result<(Config, Vec<Probe>), JobError> {
        let local = format!("127.0.0.1:{}", port(router));
        let mut probes = Vec::new();
        let mut config = Config {
            router_sources: std::iter::once(WireGuardNetwork::configured().cidr())
                .chain(self.nodes.values().filter_map(|n| n.lan_ip.clone()))
                .collect(),
            ..Config::default()
        };
        let allowed_sources = sources([router])
            .into_iter()
            .filter_map(|ip| ip.parse().ok())
            .collect::<Vec<_>>();
        for (domain, owner) in &self.routes {
            if owner != &router.name {
                let member = self.node(owner)?;
                let host = member
                    .lan_ip
                    .as_deref()
                    .or(member.wireguard_ip.as_deref())
                    .ok_or_else(|| {
                        JobError::coded(
                            "route.target_invalid",
                            format_args!("Node {owner} needs a LAN or WireGuard address."),
                        )
                    })?;
                let upstream = format!("{host}:{}", port(member));
                config.proxies.push(Proxy {
                    domain: domain.clone(),
                    upstream: upstream.clone(),
                    forward_tld: None,
                });
                probes.push(probe(domain, &upstream, &allowed_sources));
            }
            probes.push(probe(domain, &local, &[]));
        }
        if let Some(old) = &self.cluster.old_orbit {
            config.proxies.push(Proxy {
                domain: old.domain.clone(),
                upstream: old.upstream.clone(),
                forward_tld: self.cluster.tld.clone(),
            });
            probes.push(probe(&old.domain, &local, &[]));
        }
        Ok((config, probes))
    }
}

fn probe(domain: &str, address: &str, allowed_sources: &[std::net::IpAddr]) -> Probe {
    Probe {
        domain: domain.replace("*.", "orbit-probe."),
        address: address.to_owned(),
        allowed_sources: allowed_sources.to_vec(),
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

/// Serializes private Route publication with other Route changes and Router cutovers.
pub(crate) struct RouteChanges<'a> {
    state: &'a AppState,
    members: BTreeMap<i64, Vec<&'a str>>,
    _claim: Claim,
}

impl<'a> RouteChanges<'a> {
    pub(crate) async fn lock(
        state: &'a AppState,
        nodes: impl IntoIterator<Item = &'a str>,
    ) -> Result<Self, JobError> {
        let mut members = BTreeMap::<i64, Vec<&str>>::new();
        for node in nodes {
            if let Some(cluster) = clusters::for_member(node).await.map_err(db_error)?
                && cluster.active_router().is_some()
            {
                members.entry(cluster.id).or_default().push(node);
            }
        }
        let keys = members
            .keys()
            .map(|id| Key::new(ResourceKind::Cluster, id.to_string()));
        let claim = state
            .locks
            .claim(keys, None)
            .await
            .map_err(|_| JobError::coded("cluster.router_busy", "The Cluster is changing."))?;
        Ok(Self {
            state,
            members,
            _claim: claim,
        })
    }

    /// Reads the committed Routes after the member Caddies are ready, then publishes the Router and DNS.
    pub(crate) async fn refresh(&self) -> Result<(), JobError> {
        cancel::settling(async {
            for (&id, members) in &self.members {
                let plan = Plan::load(id).await?;
                let Some(name) = plan.cluster.active_router() else {
                    continue;
                };
                let router = plan.node(name)?;
                let (config, _) = plan.router_config(router)?;
                for &member in members.iter().filter(|&&node| node != name) {
                    let filter = plan.routes_on(member).then(|| Config {
                        member_sources: sources([router]),
                        ..Config::default()
                    });
                    configure(self.state, id, member, filter).await?;
                }
                configure(self.state, id, name, Some(config)).await?;
                vpn::cluster_dns_switch(self.state, &plan.dns(router)?).await?;
            }
            Ok(())
        })
        .await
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
    for chunk in probes.chunks(32) {
        send_action(
            state,
            &router.name,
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
    #[cfg(not(test))]
    tokio::time::sleep(Duration::from_secs(
        u64::from(orbit_proto::cluster::DNS_TTL) + 1,
    ))
    .await;
    #[cfg(test)]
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
        record(
            c,
            Some(&router.name),
            Some("activating"),
            old_name,
            State::Active,
        )
        .await?;
    }
    cancel::settling(finish_cutover(state, plan, router, old)).await
}

async fn finish_cutover(
    state: &AppState,
    plan: &Plan,
    router: &Node,
    old: Option<&Node>,
) -> JobResult {
    let c = &plan.cluster;
    let old_name = old.map(|node| node.name.as_str());
    let dns = if plan.uses_dns() {
        let dns = vpn::cluster_dns_switch(state, &plan.dns(router)?).await?;
        if old.is_some() || !plan.routes.is_empty() {
            grace().await;
        }
        dns
    } else {
        Value::Null
    };
    if let Some(old) = old {
        let config = plan.routes_on(&old.name).then(|| Config {
            member_sources: sources([router]),
            ..Config::default()
        });
        configure(state, c.id, &old.name, config).await?;
    }
    filters(
        state,
        plan,
        &[&router.name, old_name.unwrap_or(&router.name)],
        &sources([router]),
    )
    .await?;
    record(c, Some(&router.name), Some("active"), None, State::Active).await?;
    Ok(
        json!({"router": router.name, "dns": dns, "withdrawn": old_name.map(|node| json!({"node": node}))}),
    )
}

async fn withdraw(state: &AppState, plan: &Plan, router: &Node, change: Change) -> JobResult {
    let c = &plan.cluster;
    if matches!(change, Change::Deactivate) {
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
        cancel::settling(async {
            if plan.uses_dns() {
                vpn::cluster_dns_withdraw(state, c.id).await?;
                grace().await;
            }
            for node in plan
                .nodes
                .keys()
                .filter(|node| *node != &router.name && plan.routes_on(node))
            {
                configure(state, c.id, node, None).await?;
            }
            configure(state, c.id, &router.name, None).await?;
            Ok::<_, JobError>(())
        })
        .await?;
    } else {
        configure(state, c.id, &router.name, None).await?;
    }
    let remains = matches!(change, Change::Deactivate).then_some(router.name.as_str());
    let state_after = if remains.is_some() {
        State::Inactive
    } else {
        c.state
    };
    record(c, remains, remains.map(|_| "active"), None, state_after).await?;
    Ok(json!({"router": remains, "withdrawn": {"node": router.name}}))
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
