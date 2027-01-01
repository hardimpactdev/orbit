//! Ordered Cluster Router changes. The retiring Router stays published until the hub
//! acknowledges the new DNS answers and cached answers have had time to expire.

use std::{collections::BTreeMap, net::Ipv4Addr, time::Duration};

use chrono::{DateTime, Utc};
use orbit_proto::{
    action,
    cluster::{Access, Config, Configure, DirectClients, Probe, ProbeReport, Probes, Proxy, Trust},
    pki::PublicCertificate,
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
    locks::{Key, ResourceKind},
    vpn::{
        self,
        zone::{ClusterAnswer, DirectAnswer, DirectName},
    },
};
use orbit_hub_core::operations::{self, kinds::routes::CADDY_CONVERGE};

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

#[derive(Clone)]
struct Plan {
    cluster: Cluster,
    nodes: BTreeMap<String, Node>,
    routes: Vec<(String, String)>,
    /// The ID of each of them, by its domain, and of the private Routes on other nodes.
    ids: BTreeMap<String, i64>,
    /// The public certificate that the clients of some of them get, and the SHA-256 of its leaf, by domain.
    certificates: BTreeMap<String, (PublicCertificate, String)>,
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
    /// The fleet Mailpit's domain. Its site refuses a Router the member has no rule for, where other private sites are
    /// open: a change that sends visitors over a Router needs the rule first ([`Plan::both_paths`]).
    mailpit: Option<String>,
    /// The former Routers that still have their proxies, and a site that works by them: it dials the owners itself. Those admit
    /// it until it confirmed its withdrawal.
    retained: Vec<Node>,
    /// The private DNS still has a name or suffix of the Cluster on record, also when no Route has one any more.
    answered: bool,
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
        let retained = retained_routers(id, cluster.router.as_deref()).await?;
        Ok(Self {
            retained,
            answered: is_answered(id).await?,
            cluster,
            nodes,
            routes,
            ids: clusters::private_route_ids().await.map_err(db_error)?,
            certificates: Box::pin(public_certificates()).await?,
            obsolete: BTreeMap::new(),
            applied: BTreeMap::new(),
            router_obsolete: Vec::new(),
            mailpit: clusters::fleet_mailpit().await.map_err(db_error)?,
        })
    }

    /// This plan after a withdrawal: the former Routers as they are on record now, beside the serving `router`.
    async fn with_retained(&self, router: Option<&str>) -> Result<Self, JobError> {
        Ok(Self {
            retained: retained_routers(self.cluster.id, router).await?,
            ..self.clone()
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
        }
        Ok(plan)
    }

    /// The sources that `owner` admits to its private Routes from `routers`, and from the former ones whose sites still need it.
    fn admitted<'a>(
        &'a self,
        owner: &str,
        routers: impl IntoIterator<Item = &'a Node>,
    ) -> Vec<String> {
        let retained = self.retained.iter().filter(|router| router.name != owner);
        sources(routers.into_iter().chain(retained))
    }

    /// [`Self::admitted`] from the serving `router`, with its earlier LAN addresses while its LAN change is unfinished.
    fn member_sources(&self, owner: &str, router: &Node) -> Vec<String> {
        let mut addresses = self.admitted(owner, [router]);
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

    fn is_mailpit(&self, domain: &str) -> bool {
        self.mailpit.as_deref() == Some(domain)
    }

    /// The member that holds the fleet Mailpit.
    fn mailpit_holder(&self) -> Option<&str> {
        self.routes
            .iter()
            .find(|(domain, _)| self.is_mailpit(domain))
            .map(|(_, owner)| owner.as_str())
    }

    /// `base` for the fleet Mailpit's holder while clients may reach its sites directly and through `routers`: cached
    /// answers of both stay valid through a cutover. The inbox admits the fleet's `WireGuard` visitors on either path. The
    /// holder's other sites stay as open as they are without a member rule.
    fn both_paths(&self, holder: &str, routers: &[String], base: Config) -> Config {
        let direct_clients = self
            .routes
            .iter()
            .filter(|(_, owner)| owner == holder)
            .map(|(domain, _)| DirectClients {
                domain: domain.clone(),
                clients: if self.is_mailpit(domain) {
                    vec![WireGuardNetwork::configured().cidr()]
                } else if domain.ends_with(".prod") && !base.router_sources.is_empty() {
                    base.router_sources.clone()
                } else {
                    vec!["0.0.0.0/0".into(), "::/0".into()]
                },
            })
            .collect();
        Config {
            member_sources: routers.to_vec(),
            direct_clients,
            ..base
        }
    }

    /// Opens the fleet Mailpit's holder to `router`, and to the Router it replaces, over the Cluster LAN before a probe or
    /// a client depends on it: `mail-dev` opens no port of its own.
    async fn admit_routers(
        &self,
        state: &AppState,
        router: &str,
        old: Option<&str>,
    ) -> Result<(), JobError> {
        let Some(holder) = self.mailpit_holder() else {
            return Ok(());
        };
        let planned = Cluster {
            nodes: self.nodes.keys().cloned().collect(),
            router: Some(router.to_owned()),
            retiring_router: old.map(str::to_owned),
            ..self.cluster.clone()
        };
        // The rule of the holder's LAN lets the Router in.
        let _admission = paths::admit_again(state, &[holder]).await?;
        vpn::admit_cluster_routers(state, holder, planned)
            .await
            .map(|_| ())
    }

    /// Before a live change publishes this plan's names: a fleet Mailpit the Cluster does not answer for yet, such as
    /// one published before its holder's Cluster routed it, gets its holder's rule for the Router. A holder that does not
    /// take it leaves the name out of this change, which is about other members; its own converge publishes it.
    async fn adopt_mailpit(
        &mut self,
        state: &AppState,
        router: &str,
        changed: &[&str],
    ) -> Result<(), JobError> {
        let Some(holder) = self.mailpit_holder().map(str::to_owned) else {
            return Ok(());
        };
        if holder == router || changed.contains(&holder.as_str()) {
            return Ok(());
        }
        let answered = previous_answer(self.cluster.id)
            .await?
            .is_some_and(|answer| answer.names.iter().any(|name| self.is_mailpit(name)));
        if answered {
            return Ok(());
        }
        let rule = Config {
            member_sources: self.member_sources(&holder, self.node(router)?),
            ..Config::default()
        };
        let ruled = async {
            self.admit_routers(state, router, None).await?;
            give_rule(state, self.cluster.id, &holder, Some(rule), Term::Final).await
        }
        .await;
        if let Err(error) = ruled {
            tracing::warn!(cluster = self.cluster.id, node = %holder, %error,
                "the fleet Mailpit's holder did not take the Cluster Router's rule");
            let mailpit = self.mailpit.take();
            self.routes
                .retain(|(domain, _)| Some(domain) != mailpit.as_ref());
        }
        Ok(())
    }

    fn routes_on(&self, node: &str) -> bool {
        self.routes.iter().any(|(_, owner)| owner == node)
    }

    fn uses_dns(&self) -> bool {
        self.cluster.tld.is_some() || !self.routes.is_empty() || self.answered
    }

    fn dns(&self, router: &Node) -> Result<ClusterAnswer, JobError> {
        let router_address = router_address(router)?;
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

    /// Keep obsolete sources until the corresponding upstream refresh finishes.
    fn router_sources(&self, wireguard: String) -> Vec<String> {
        let mut sources = vec![wireguard];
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

    /// The Router's upstream for a member's sites at its saved addresses ([`member_upstream`]).
    fn upstream(&self, router: &Node, owner: &str) -> Result<String, JobError> {
        let member = self.node(owner)?;
        member_upstream(router, member).ok_or_else(|| {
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
        })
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
        let listener = format!("{}:{CLIENT_HTTPS_PORT}", router_address(router)?);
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
                    route: self.ids.get(domain).copied(),
                    certificate: self.certificates.get(domain).map(|(one, _)| one.clone()),
                });
                probes.push(probe(domain, &upstream, &allowed_sources));
            }
            probes.push(self.client_probe(domain, &listener));
        }
        Ok((proxies, probes))
    }

    /// The probe of what clients of `domain` get at `listener`: the public certificate that is on record for it, and no other, or
    /// else one under the Fleet Root CA.
    fn client_probe(&self, domain: &str, listener: &str) -> Probe {
        let fleet = probe(domain, listener, &[]);
        match self.certificates.get(domain) {
            Some((_, leaf)) => Probe {
                trust: Trust::Public,
                leaf_sha256: Some(leaf.clone()),
                ..fleet
            },
            None => fleet,
        }
    }

    /// Whether clients of a Route of the Cluster get a public certificate.
    fn has_public_certificates(&self) -> bool {
        self.routes
            .iter()
            .any(|(domain, _)| self.certificates.contains_key(domain))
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

    fn owner_address(&self, owner: &str) -> Result<Ipv4Addr, JobError> {
        self.node(owner)?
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
            })
    }

    /// The proved direct answers: each private name answers its one owning member.
    fn direct_answer(&self) -> Result<DirectAnswer, JobError> {
        let names = self
            .routes
            .iter()
            .map(|(domain, owner)| {
                Ok(DirectName {
                    name: domain.clone(),
                    address: self.owner_address(owner)?,
                })
            })
            .collect::<Result<Vec<_>, JobError>>()?;
        Ok(DirectAnswer {
            cluster_id: self.cluster.id,
            names,
        })
    }

    /// Probe the owner's WireGuard listener for each private name.
    fn direct_probes(&self, owner: &str, access: Access) -> Result<Vec<Probe>, JobError> {
        let listener = format!("{}:{CLIENT_HTTPS_PORT}", self.owner_address(owner)?);
        let mut probes = Vec::new();
        for (domain, _) in self.routes.iter().filter(|(_, node)| node == owner) {
            probes.push(Probe {
                access: Some(access),
                ..self.client_probe(domain, &listener)
            });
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

/// The public certificates that clients of private Routes get, by domain.
async fn public_certificates() -> Result<BTreeMap<String, (PublicCertificate, String)>, JobError> {
    let stored = db::certificates::enabled().await.map_err(db_error)?;
    let certificates = stored.into_iter().filter_map(|stored| stored.public);
    Ok(certificates
        .map(|one| (one.hostname.clone(), (one.public(), one.leaf_sha256)))
        .collect())
}

/// The client-facing HTTPS port of a Cluster Router.
const CLIENT_HTTPS_PORT: u16 = 443;

fn router_address(router: &Node) -> Result<Ipv4Addr, JobError> {
    router
        .wireguard_ip
        .as_deref()
        .and_then(|ip| ip.parse::<Ipv4Addr>().ok())
        .ok_or_else(|| {
            JobError::coded(
                "cluster.router_node_invalid",
                "The Router needs a WireGuard IPv4 address.",
            )
        })
}

fn probe(domain: &str, address: &str, allowed_sources: &[std::net::IpAddr]) -> Probe {
    Probe {
        domain: domain.replace("*.", "orbit-probe."),
        address: address.to_owned(),
        allowed_sources: allowed_sources.to_vec(),
        access: None,
        trust: Trust::Fleet,
        leaf_sha256: None,
    }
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

/// Whether the stored answers of Cluster `id` have a name or a suffix. A stored one says nothing about what the `dns` holder has.
async fn is_answered(id: i64) -> Result<bool, JobError> {
    let (router, direct) = vpn::cluster_dns_stored(id).await?;
    let routed = router.is_some_and(|answer| answer.tld.is_some() || !answer.names.is_empty());
    Ok(routed || direct.is_some_and(|answer| !answer.names.is_empty()))
}

/// How long a member keeps the rule it is given.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Term {
    /// Until the change that brings the node behind a Router ends one way or the other. If it fails, the node goes back to what it
    /// had, so this one says nothing about whether it was closed.
    Staged,
    /// Until the change that gives it ends one way or the other.
    Transition,
    /// Until the next change.
    Final,
}

/// Gives `node`, which is not the serving Router of Cluster `id`, the rule for its private Routes. From before the order until the
/// node confirmed a final rule it is on record as owing one, so no failure, cancellation or restart and no other change in
/// between leaves it with a transitional rule for good.
///
/// A rule that closes the node is on record as well ([`clusters::site_closed`]), until it confirmed another final one: what the rule was
/// given for can be gone when the next change has to know it.
///
/// A former Router keeps its proxies until they can be replaced ([`replaceable`]).
async fn give_rule(
    state: &AppState,
    id: i64,
    node: &str,
    config: Option<Config>,
    term: Term,
) -> JobResult {
    clusters::rule_owed(id, node, Utc::now())
        .await
        .map_err(db_error)?;
    let closes = closes(config.as_ref());
    if closes && term != Term::Staged {
        close_site(id, node).await?;
    }
    let routed = is_pending(id, node).await?;
    let (_send, admission) = if routed {
        let held = paths::unlocked(state, move || async move {
            let send = claim_site_sends(state, node).await;
            Ok((send, Box::pin(replaceable(state, node)).await?))
        });
        let (send, admission) = held.await?;
        (Some(send), Some(admission))
    } else {
        (None, None)
    };
    let sent = send_config(state, id, node, config).await?;
    drop(admission);
    if routed {
        forget_retained(state, id, node).await?;
        clusters::router_settled(id, node).await.map_err(db_error)?;
    }
    if term == Term::Final {
        rule_taken(id, node, closes).await?;
    }
    Ok(sent)
}

/// Whether `config` is the rule of [`closed_sites`], with or without Routers that still get in.
fn closes(config: Option<&Config>) -> bool {
    config.is_some_and(|config| {
        !config.router_sources.is_empty()
            && config.member_sources.is_empty()
            && config.direct_clients.is_empty()
            && config.proxies.is_empty()
    })
}

async fn close_site(id: i64, node: &str) -> Result<(), JobError> {
    clusters::site_closed(id, node, Utc::now())
        .await
        .map_err(db_error)
}

/// `node` confirmed its final rule, which `closes` its private production sites or ends that.
async fn rule_taken(id: i64, node: &str, closes: bool) -> Result<(), JobError> {
    if !closes {
        clusters::site_opened(id, node).await.map_err(db_error)?;
    }
    clusters::rule_confirmed(id, node).await.map_err(db_error)
}

async fn send_config(state: &AppState, id: i64, node: &str, config: Option<Config>) -> JobResult {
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

/// Whether `node` may still have proxies of Cluster `id` that the records do not give it: the active Router missed a change, or a former
/// one its withdrawal. A member that owes its rule has none ([`owes_rule`]), and the holder of the fleet Mailpit, which serves both paths around its membership change, is another
/// matter ([`serves_both_paths`]).
async fn is_pending(id: i64, node: &str) -> Result<bool, JobError> {
    let departures = clusters::departures(node).await.map_err(db_error)?;
    Ok(departures.contains(&id) && !serves_both_paths(id, node).await?)
}

async fn owes_rule(id: i64, node: &str) -> Result<bool, JobError> {
    let owed = clusters::owed_rules().await.map_err(db_error)?;
    Ok(owed.iter().any(|(name, of)| name == node && *of == id))
}

/// Ends every record of `node` and Cluster `id`: it confirmed the one configuration that covers them.
async fn settled(id: i64, node: &str) -> Result<(), JobError> {
    clusters::router_settled(id, node).await.map_err(db_error)?;
    clusters::rule_confirmed(id, node).await.map_err(db_error)
}

async fn serves_both_paths(id: i64, node: &str) -> Result<bool, JobError> {
    let holders = clusters::departing_mail_holders().await.map_err(db_error)?;
    Ok(holders
        .iter()
        .any(|(holder, cluster)| holder == node && *cluster == id))
}

/// Waits until `node` can do without the Cluster configuration it holds. The sites it serves have to reach their upstreams
/// without it. The clients of the names it proxies have to get their new answer: the `dns` holder acknowledged the zone, and what
/// is cached expired since. Neither a stored zone nor the time that passed says so.
///
/// # Errors
///
/// Why `node` has to keep what it holds. Nothing there changed.
async fn replaceable(state: &AppState, node: &str) -> Result<paths::Admission, JobError> {
    let admission = Box::pin(paths::open_kept_routes(state, node)).await?;
    // Without an answer that expires, nothing changed meanwhile.
    let published = vpn::confirm_dns(state).await?;
    if !published {
        return Ok(admission);
    }
    drop(admission);
    grace().await;
    // A firewall can have changed during the wait.
    Box::pin(paths::open_kept_routes(state, node)).await
}

/// Has the `dns` holder acknowledge the zone as the records give it, then waits until every earlier answer expired. Answers false
/// without a private DNS.
async fn settle_dns(state: &AppState) -> Result<bool, JobError> {
    let published = vpn::confirm_dns(state).await?;
    if published {
        grace().await;
    }
    Ok(published)
}

/// The Cluster's Router and state once a withdrawal ended, which decide where the leaving Router's own sites lead then.
#[derive(Clone, Copy)]
struct After<'a> {
    router: Option<&'a str>,
    state: State,
}

/// Withdraws a leaving Router's Cluster configuration once DNS and the members no longer depend on it. A dead or
/// unreachable Router must not wedge the Cluster, and one whose own sites still need its proxies keeps them, so a failure is a
/// warning in the Operation's result. It stays on record until the node confirmed the withdrawal ([`clear_abandoned`]).
async fn withdraw_router(
    state: &AppState,
    id: i64,
    node: &str,
    config: Option<Config>,
    after: After<'_>,
) -> Result<Value, JobError> {
    let given = &config;
    let sent = paths::unlocked(state, move || async move {
        let config = given.clone();
        let _send = claim_site_sends(state, node).await;
        let _admission = open_after(state, id, node, after).await?;
        if is_pending(id, node).await? {
            settle_dns(state).await?;
        }
        let config = match config {
            Some(config) => Some(config),
            None => closed_sites(id, node).await?,
        };
        if closes(config.as_ref()) {
            close_site(id, node).await?;
        }
        send_config(state, id, node, config).await
    })
    .await;
    match &sent {
        Ok(_) => {
            forget_retained(state, id, node).await?;
            settled(id, node).await?;
        }
        Err(_) => clusters::router_pending(id, node, Utc::now())
            .await
            .map_err(db_error)?,
    }
    Ok(match sent {
        Ok(_) => json!({"node": node}),
        Err(error) => {
            tracing::warn!(cluster = id, node, %error, "the leaving Cluster Router kept its configuration");
            json!({"node": node, "error": error.to_string()})
        }
    })
}

/// Checks that the sites of `node` work once the Cluster is as `after` has it and `node` dropped its proxies.
async fn open_after(
    state: &AppState,
    id: i64,
    node: &str,
    after: After<'_>,
) -> Result<paths::Admission, JobError> {
    Box::pin(paths::open_planned_routes(state, node, None, async || {
        let status = after.router.map(|_| "active");
        clusters::set_router(id, after.router, status, None, after.state, Utc::now()).await
    }))
    .await
}

/// The former Routers of Cluster `id`, other than `router`, that may still have their proxies and serve a site that works by them.
async fn retained_routers(id: i64, router: Option<&str>) -> Result<Vec<Node>, JobError> {
    let mut retained = Vec::new();
    for (node, cluster) in clusters::departing_nodes().await.map_err(db_error)? {
        if cluster == id
            && router != Some(node.as_str())
            && !serves_both_paths(id, &node).await?
            && paths::proxies_private_names(&node).await?
        {
            retained.extend(db::get_node(&node).await.map_err(db_error)?);
        }
    }
    Ok(retained)
}

/// What `node` gets from Cluster `id` without a Router: nothing, which opens its private sites to direct visitors. One that is there
/// for visitors from the internet, was the Router, or was closed before for either, keeps its private production sites to
/// WireGuard and to `routers` instead ([`closed_sites`]).
async fn open_sites(id: i64, node: &str, routers: &[String]) -> Result<Option<Config>, JobError> {
    let record = db::get_node(node).await.map_err(db_error)?;
    let ingress = record.is_some_and(|node| node.roles.iter().any(|held| held.role == "ingress"));
    let routes = db::routes::on_node(node).await.map_err(db_error)?;
    let public = |route: &db::routes::Route| {
        route.publication == "public" && !["pending", "failed"].contains(&route.status.as_str())
    };
    let was_router = clusters::was_router(id, node).await.map_err(db_error)?;
    let closed = clusters::is_site_closed(id, node).await.map_err(db_error)?;
    if ingress || was_router || closed || routes.iter().any(public) {
        closed_to(id, node, routers).await
    } else {
        Ok(None)
    }
}

/// [`closed_sites`], which `routers` still get to.
async fn closed_to(id: i64, node: &str, routers: &[String]) -> Result<Option<Config>, JobError> {
    Ok(closed_sites(id, node).await?.map(|mut closed| {
        closed.router_sources.extend(routers.iter().cloned());
        closed
    }))
}

/// The Routers that may still dial `node`, which is no member of the active Cluster `id`, by a proxy: the former ones with a site that
/// works by it, and the active one while it has yet to drop it.
async fn dialling_routers(id: i64, node: &str) -> Result<Vec<String>, JobError> {
    let mut routers = retained_routers(id, None).await?;
    let cluster = clusters::get(id).await.map_err(db_error)?;
    if let Some(active) = cluster.as_ref().and_then(Cluster::active_router)
        && is_pending(id, active).await?
    {
        routers.extend(db::get_node(active).await.map_err(db_error)?);
    }
    routers.retain(|router| router.name != node);
    Ok(sources(&routers))
}

/// The rule that Cluster `id` has for `node` by the records, and whether it is the last one: one that still lets a Router in for a
/// proxy it kept is not.
async fn due_rule(id: i64, node: &str) -> Result<(Option<Config>, Term), JobError> {
    let cluster = clusters::get(id).await.map_err(db_error)?;
    let member = cluster.filter(|c| c.nodes.iter().any(|name| name == node));
    if member.as_ref().is_some_and(|c| c.state == State::Active) {
        let mut plan = Plan::load_live(id).await?;
        // A site that is being removed keeps its rule until it is gone.
        let served = clusters::served_private_routes(node)
            .await
            .map_err(db_error)?;
        let removing = served
            .into_iter()
            .filter(|(_, status)| status == "removing");
        plan.routes
            .extend(removing.map(|(domain, _)| (domain, node.to_owned())));
        // The record of a former Router that this admits stands for the rule after it ([`forget_retained`]).
        return Ok((owner_config(&plan, node)?, Term::Final));
    }
    let routers = dialling_routers(id, node).await?;
    // Nobody knows whether a member of an inactive Cluster was closed before. One that was a Router is.
    let config = if member.is_some() || is_pending(id, node).await? {
        closed_to(id, node, &routers).await?
    } else {
        open_sites(id, node, &routers).await?
    };
    let term = term_of(&config, &routers);
    Ok((config, term))
}

fn term_of(config: &Option<Config>, routers: &[String]) -> Term {
    if config.is_some() && !routers.is_empty() {
        Term::Transition
    } else {
        Term::Final
    }
}

/// What a node that was a Router, or was about to be, gets without a part in its Cluster: nothing, or the rule that keeps its
/// private production sites as closed as a Router's are. A site that is being removed counts until its Caddy confirmed that. A node
/// that has the rule already keeps it for the sites to come.
async fn closed_sites(id: i64, node: &str) -> Result<Option<Config>, JobError> {
    let served = clusters::served_private_routes(node)
        .await
        .map_err(db_error)?;
    let production = served.iter().any(|(domain, _)| domain.ends_with(".prod"));
    let closed = clusters::is_site_closed(id, node).await.map_err(db_error)?;
    Ok((production || closed).then(|| Config {
        router_sources: vec![WireGuardNetwork::configured().cidr()],
        ..Config::default()
    }))
}

use orbit_hub_core::firewall::paths;
pub use orbit_hub_core::operations::cluster_routes::RouteChanges;
use orbit_hub_core::operations::cluster_routes::member_upstream;

pub async fn refresh_routes(
    state: &AppState,
    members: &BTreeMap<i64, Vec<&str>>,
) -> Result<(), JobError> {
    cancel::settling(async {
        for (&id, members) in members {
            let mut plan = Plan::load_live(id).await?;
            if plan.cluster.mode == Mode::Direct {
                retire_proofs(state, &plan, members).await?;
                continue;
            }
            let Some(name) = plan.cluster.active_router().map(str::to_owned) else {
                continue;
            };
            let name = name.as_str();
            plan.adopt_mailpit(state, name, members).await?;
            let router = plan.node(name)?;
            let (config, _) = plan.router_config(router)?;
            if plan
                .mailpit_holder()
                .is_some_and(|holder| holder != name && members.contains(&holder))
            {
                plan.admit_routers(state, name, None).await?;
            }
            // Until the Router and DNS confirmed the Routes, the next change or a restart does this again.
            clusters::router_pending(id, name, Utc::now())
                .await
                .map_err(db_error)?;
            for &member in members.iter().filter(|&&node| node != name) {
                let filter = plan.routes_on(member).then(|| Config {
                    member_sources: plan.member_sources(member, router),
                    ..Config::default()
                });
                give_rule(state, id, member, filter, Term::Final).await?;
            }
            // [`settle_routers`] had it take what it missed before this change.
            send_config(state, id, name, Some(config)).await?;
            vpn::cluster_dns_switch(state, &plan.dns(router)?).await?;
            clusters::router_settled(id, name).await.map_err(db_error)?;
        }
        Ok(())
    })
    .await
}

/// Before a Route or address change of `members` publishes or commits anything: has the active Router of each Cluster, and the
/// members, take the configuration or rule they missed. The change replaces what they hold, so it cannot start while a site or a
/// name still needs that. The caller holds the Clusters.
///
/// # Errors
///
/// Why one of them has to keep what it holds, or did not take the current configuration.
pub async fn settle_routers(
    state: &AppState,
    members: &BTreeMap<i64, Vec<&str>>,
) -> Result<(), JobError> {
    for (&id, members) in members {
        let Some(cluster) = clusters::get(id).await.map_err(db_error)? else {
            continue;
        };
        let mut nodes: Vec<&str> = cluster.active_router().into_iter().collect();
        nodes.extend(members);
        for node in nodes {
            settle(state, id, node).await?;
        }
    }
    Ok(())
}

/// [`settle_held`], and holds the Route sends of `node`.
async fn settle(state: &AppState, id: i64, node: &str) -> Result<(), JobError> {
    if !is_pending(id, node).await? && !owes_rule(id, node).await? {
        return Ok(());
    }
    paths::unlocked(state, move || async move {
        let _send = claim_site_sends(state, node).await;
        Box::pin(settle_held(state, id, node)).await
    })
    .await
}

/// The one way in which a record of `node` and Cluster `id` ends, for the next change and for a restart alike: `node` confirms what
/// the records give it now, once nothing needs what it has. DNS comes first: the holder acknowledged the zone on record, and
/// what it answered before expired. While the Cluster changes its Router this leaves `node` alone: that change configures it.
///
/// The record of the active Router stands for all that the Cluster's last change owes ([`settle_router`]). What another node did not
/// confirm is on record for that one, so one that is away holds up nobody else.
///
/// The caller holds the Cluster and the Route sends of `node`.
///
/// # Errors
///
/// Why `node` keeps what it has. It stays on record.
async fn settle_held(state: &AppState, id: i64, node: &str) -> Result<(), JobError> {
    let routed = is_pending(id, node).await?;
    if !routed && !owes_rule(id, node).await? {
        return Ok(());
    }
    let cluster = clusters::get(id).await.map_err(db_error)?;
    if !cluster.as_ref().is_none_or(is_settled) {
        return Ok(());
    }
    if cluster.as_ref().and_then(Cluster::active_router) == Some(node) {
        settle_router(state, id, node).await?;
        settled(id, node).await?;
        settle_left(state, id).await?;
        return Ok(());
    }
    let admission = if routed {
        Some(replaceable(state, node).await?)
    } else {
        settle_dns(state).await?;
        None
    };
    let (config, term) = due_rule(id, node).await?;
    let closes = closes(config.as_ref());
    if closes {
        close_site(id, node).await?;
    }
    if term == Term::Transition {
        clusters::rule_owed(id, node, Utc::now())
            .await
            .map_err(db_error)?;
    }
    send_config(state, id, node, config).await?;
    drop(admission);
    if routed {
        forget_retained(state, id, node).await?;
        clusters::router_settled(id, node).await.map_err(db_error)?;
    }
    if term == Term::Final {
        rule_taken(id, node, closes).await?;
    }
    if routed {
        settle_left(state, id).await?;
    }
    Ok(())
}

/// Asks the nodes again that owe Cluster `id` a rule and are no members of it while it is active, now that a Router dropped its
/// proxies: they may have let that one in until then. DNS leads nobody through it any more.
///
/// # Errors
///
/// When the records do not read. A node that does not take its rule stays on record.
async fn settle_left(state: &AppState, id: i64) -> Result<(), JobError> {
    for (node, of) in clusters::owed_rules().await.map_err(db_error)? {
        if of == id
            && let Err(error) = close_left(state, id, &node).await
        {
            tracing::warn!(cluster = id, %node, %error, "a node kept its transitional Cluster rule");
        }
    }
    Ok(())
}

/// [`settle_left`] for one `node`.
///
/// # Errors
///
/// Why it did not take its rule.
async fn close_left(state: &AppState, id: i64, node: &str) -> Result<(), JobError> {
    let cluster = clusters::get(id).await.map_err(db_error)?;
    let active = |c: &Cluster| c.state == State::Active && c.nodes.iter().any(|name| name == node);
    if cluster.as_ref().is_some_and(active)
        || !cluster.as_ref().is_none_or(is_settled)
        || is_pending(id, node).await?
        || !owes_rule(id, node).await?
    {
        return Ok(());
    }
    let (config, term) = due_rule(id, node).await?;
    give_rule(state, id, node, config, term).await.map(|_| ())
}

/// Whether no change of the Cluster's Router is on its way.
fn is_settled(cluster: &Cluster) -> bool {
    cluster.retiring_router.is_none()
        && matches!(cluster.router_status.as_deref(), None | Some("active"))
}

/// Has the active Router of Cluster `id`, the owners of its private Routes and the `dns` holder take what the records give, in the
/// order of the changes that can have been missed: a name that is gone leaves DNS before its proxy goes, and a new one comes
/// after its owner's rule and its proxy.
async fn settle_router(state: &AppState, id: i64, name: &str) -> Result<(), JobError> {
    drop(Box::pin(paths::open_kept_routes(state, name)).await?);
    let plan = Plan::load_live(id).await?;
    let router = plan.node(name)?;
    let answer = plan.dns(router)?;
    let stored = previous_answer(id).await?.is_some();
    let answers = vpn::manages_dns().await? && (plan.uses_dns() || stored);
    if retire_names(state, &plan, router).await? {
        // A firewall can have changed during the wait.
        drop(Box::pin(paths::open_kept_routes(state, name)).await?);
    }
    for owner in plan.owners().into_iter().filter(|owner| *owner != name) {
        rule_owner(state, &plan, owner).await?;
    }
    let (config, _) = plan.router_config(router)?;
    // Each owner's rule waited for its own node.
    let admission = Box::pin(paths::open_served_routes(state, name)).await?;
    send_config(state, id, name, Some(config)).await?;
    drop(admission);
    if answers {
        vpn::cluster_dns_switch(state, &answer).await?;
    }
    Ok(())
}

/// Takes the names that no Route of `plan` has any more out of the stored answer of its Router, has the `dns` holder acknowledge
/// that, and waits until what it answered before expired. A new name does not get in yet: its proxy comes first. Answers false
/// without a private DNS.
async fn retire_names(state: &AppState, plan: &Plan, router: &Node) -> Result<bool, JobError> {
    let Some(stored) = previous_answer(plan.cluster.id).await? else {
        return settle_dns(state).await;
    };
    if !vpn::manages_dns().await? {
        return Ok(false);
    }
    let mut left = plan.dns(router)?;
    left.names.retain(|name| stored.names.contains(name));
    left.tld = left.tld.filter(|tld| stored.tld.as_ref() == Some(tld));
    vpn::cluster_dns_switch(state, &left).await?;
    grace().await;
    Ok(true)
}

/// Gives `owner` the final rule for its private Routes that `plan` has. One that does not take it owes it from then on, by its own
/// record. A former Router that still has its proxies is on record already, and gets its rule with their end.
///
/// # Errors
///
/// When the records do not read or write.
async fn rule_owner(state: &AppState, plan: &Plan, owner: &str) -> Result<(), JobError> {
    let id = plan.cluster.id;
    if is_pending(id, owner).await? {
        return Ok(());
    }
    if let Some(config) = owner_config(plan, owner)?
        && let Err(error) = give_rule(state, id, owner, Some(config), Term::Final).await
    {
        tracing::warn!(cluster = id, node = owner, %error, "an owner of private Routes owes its Router rule");
    }
    Ok(())
}

/// Has the owners in the active Cluster `id` stop admitting `node`, a former Router whose sites reached them by the proxies it kept,
/// now that it confirmed another configuration.
fn forget_retained<'a>(
    state: &'a AppState,
    id: i64,
    node: &'a str,
) -> futures::future::BoxFuture<'a, Result<(), JobError>> {
    // A rule that this gives can end the record of another former Router.
    Box::pin(forget_retained_router(state, id, node))
}

async fn forget_retained_router(state: &AppState, id: i64, node: &str) -> Result<(), JobError> {
    let cluster = clusters::get(id).await.map_err(db_error)?;
    if !cluster.is_some_and(|c| c.state == State::Active && is_settled(&c)) {
        return Ok(());
    }
    let mut plan = Plan::load_live(id).await?;
    if !plan.retained.iter().any(|router| router.name == node) {
        return Ok(());
    }
    plan.retained.retain(|router| router.name != node);
    let router = plan.cluster.active_router();
    for owner in plan.owners() {
        if owner != node && Some(owner) != router {
            rule_owner(state, &plan, owner).await?;
        }
    }
    Ok(())
}

/// What the settled Cluster of `plan` gives `node`, a member that is not its Router: whom its private Routes admit.
fn owner_config(plan: &Plan, node: &str) -> Result<Option<Config>, JobError> {
    if !plan.routes_on(node) {
        return Ok(None);
    }
    if plan.cluster.mode == Mode::Direct {
        let clients = [WireGuardNetwork::configured().cidr()];
        return member_config(plan, node, None, Some(&clients));
    }
    let router = plan.cluster.active_router();
    let router = router.map(|router| plan.node(router)).transpose()?;
    Ok(router.map(|router| Config {
        member_sources: plan.member_sources(node, router),
        ..Config::default()
    }))
}

/// In `direct` mode nothing routes a withdrawn name, but its proof would keep answering: retires the proofs of the Routes
/// the Cluster's members are withdrawing now, then the changed members' client policies for them.
async fn retire_proofs(state: &AppState, plan: &Plan, members: &[&str]) -> Result<(), JobError> {
    let id = plan.cluster.id;
    let names = clusters::removing_private_domains(id)
        .await
        .map_err(db_error)?;
    if names.is_empty() {
        return Ok(());
    }
    vpn::cluster_dns_retire(state, id, &names).await?;
    let clients = [WireGuardNetwork::configured().cidr()];
    for member in members {
        let config = member_config(plan, member, None, Some(&clients))?;
        give_rule(state, id, member, config, Term::Final).await?;
    }
    Ok(())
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
/// caller already probed the new upstream before saving it (`pre_probed`, after `asked`) and the member's access did not switch
/// since, the Router then probes the member's sites there over TLS, before anything about the member changes in its configuration. Only a passed probe lets the
/// Router take the new upstream. The refresh records it as applied before dropping obsolete sources.
/// The other members' sites keep their upstreams throughout.
///
/// A failure leaves the change listed, so the same `node:update` retries it. A failed probe sends the Router nothing:
/// it keeps proxying the member at its last applied upstream, and so does every live rebuild until a retry passes
/// ([`Plan::load_live`]). For a WireGuard upstream, the hub has already moved the peer to its new address, so the old
/// upstream may stop answering anyway.
pub async fn refresh_member(
    state: &AppState,
    id: i64,
    member: &str,
    (pre_probed, asked): (Option<usize>, DateTime<Utc>),
) -> JobResult {
    cancel::settling(async {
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
        // The probe comes after a switch of the member to strict access, or the switch after the new proxy.
        let admission = paths::admit_since(state, &[member], asked).await?;
        let pre_probed = pre_probed.filter(|_| !admission.waited());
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
        send_config(state, id, &router_name, Some(staged)).await?;
        drop(admission);
        let applied = plan
            .routes_on(member)
            .then(|| plan.upstream(&router, member))
            .transpose()?;
        clusters::applied_lan_refresh_upstream(member, applied.as_deref())
            .await
            .map_err(db_error)?;
        let removed = plan.obsolete.remove(member).unwrap_or_default();
        if !removed.is_empty() {
            let (config, _) = plan.router_config(&router)?;
            send_config(state, id, &router_name, Some(config)).await?;
        }
        clusters::finish_lan_refresh(member)
            .await
            .map_err(db_error)?;
        Ok(json!({
            "cluster_id": id,
            "router": router_name,
            "probed": probed,
            "hub": hub,
            "dns": null,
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
///    current sources, and of every private name on its WireGuard address at port 443.
/// 3. Every Route owner admits only the Router's current addresses, and the change ends.
///
/// A failure leaves the change listed for the same request or a Hub restart to retry.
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
        let router = plan.node(router_name)?;
        let owners = owners_but(&plan, &[router_name]);
        let admission = paths::admit_since(state, &owners, pending.recorded_at).await?;
        filters(state, &plan, &[router_name], Term::Transition, |owner| {
            plan.member_sources(owner, router)
        })
        .await?;
        let (config, probes) = plan.router_config(router)?;
        if admission.waited() {
            // An owner has another table since the change was asked for. The Router keeps what works until it gets in there.
            for owner in &owners {
                probe_router(state, router_name, &plan.upstream_probes(router, owner)?).await?;
            }
        }
        send_config(state, id, router_name, Some(config)).await?;
        probe_router(state, router_name, &probes).await?;
        drop(admission);
        filters(state, &plan, &[router_name], Term::Final, |owner| {
            plan.admitted(owner, [router])
        })
        .await?;
        clusters::finish_router_lan_change(id)
            .await
            .map_err(db_error)?;
        Ok(json!({
            "cluster_id": id,
            "router": router_name,
            "probed": probes.len(),
            "dns": null,
            "removed_sources": pending.obsolete,
        }))
    })
    .await
}

/// Finishes every Router LAN change a Hub restart interrupted, holding each Cluster as the `node:update` did. A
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
            let lock = RouteChanges::lock(&state, [change.node.as_str()]).await?;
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
            let refresh = || refresh_router_lan(&state, id, &change.node);
            let refreshed = lock.follow(refresh).await?;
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

/// Gives the owners of private Routes, other than those in `excluded`, the rule that admits `sources` alone.
async fn filters(
    state: &AppState,
    plan: &Plan,
    excluded: &[&str],
    term: Term,
    sources: impl Fn(&str) -> Vec<String>,
) -> Result<(), JobError> {
    let mut result = Ok(());
    for owner in owners_but(plan, excluded) {
        let config = Config {
            member_sources: sources(owner),
            ..Config::default()
        };
        let given = give_rule(state, plan.cluster.id, owner, Some(config), term).await;
        result = result.and(given.map(|_| ()));
    }
    result
}

/// Lets direct visitors in to the members' private sites while clients may still come, or already come, through `routers`. With
/// `closed` that ends at WireGuard for the production sites of every member: nobody knows which of them were closed before
/// ([`open_sites`]).
async fn open_members(
    state: &AppState,
    plan: &Plan,
    excluded: &[&str],
    routers: &[&Node],
    closed: bool,
) -> Result<(), JobError> {
    let mut result = Ok(());
    for owner in owners_but(plan, excluded) {
        let sources = plan.admitted(owner, routers.iter().copied());
        let config = if closed {
            closed_to(plan.cluster.id, owner, &sources).await?
        } else {
            open_sites(plan.cluster.id, owner, &sources).await?
        };
        // Without a Router to come this is what the member has from now on.
        let term = if routers.is_empty() {
            term_of(&config, &sources)
        } else if closed {
            Term::Staged
        } else {
            // The way back to the member's own address can take other forms until the Router is gone.
            if config.is_some() {
                close_site(plan.cluster.id, owner).await?;
            }
            Term::Transition
        };
        let mut config = config.unwrap_or_default();
        if plan.mailpit_holder() == Some(owner) && !routers.is_empty() {
            config = plan.both_paths(owner, &sources, config);
        }
        let given = give_rule(state, plan.cluster.id, owner, Some(config), term).await;
        result = result.and(given.map(|_| ()));
    }
    result
}

fn owners_but<'a>(plan: &'a Plan, excluded: &[&str]) -> Vec<&'a str> {
    let mut owners = plan.owners();
    owners.retain(|owner| plan.nodes.contains_key(*owner) && !excluded.contains(owner));
    owners
}

async fn stage(
    state: &AppState,
    plan: &Plan,
    router: &Node,
    old: Option<&Node>,
) -> Result<(), JobError> {
    // The old Router keeps its sites and can reach the same member upstreams throughout staging.
    let mut excluded = vec![router.name.as_str()];
    if let Some(old) = old {
        excluded.push(&old.name);
    }
    for node in plan
        .nodes
        .keys()
        .filter(|node| *node != &router.name && plan.routes_on(node))
    {
        apply_pki(state, node, action::PKI_RENEW).await?;
    }
    let (mut config, probes) = plan.router_config(router)?;
    if let Some(old) = old {
        filters(state, plan, &excluded, Term::Transition, |owner| {
            plan.admitted(owner, [router, old])
        })
        .await?;
        // Either Router may serve the other's own sites until cached answers expired.
        if plan.mailpit_holder() == Some(&old.name) {
            let serving = old_router_config(plan, old).await?;
            let serving = plan.both_paths(&old.name, &sources([router]), serving);
            send_config(state, plan.cluster.id, &old.name, Some(serving)).await?;
        }
        if plan.mailpit_holder() == Some(&router.name) {
            config = plan.both_paths(&router.name, &sources([old]), config);
        }
    } else {
        open_members(state, plan, &excluded, &[router], true).await?;
    }
    // [`admit_cutover`] checked what this changes for the sites the candidate serves.
    let admission = open_cutover(state, plan, router, &router.name).await?;
    send_config(state, plan.cluster.id, &router.name, Some(config)).await?;
    drop(admission);
    plan.admit_routers(state, &router.name, old.map(|old| old.name.as_str()))
        .await?;
    probe_router(state, &router.name, &probes).await
}

/// The configuration a serving Router holds now, with what its live changes keep.
async fn old_router_config(plan: &Plan, old: &Node) -> Result<Config, JobError> {
    let live = Plan::load_live(plan.cluster.id).await?;
    Ok(live.router_config(old)?.0)
}

async fn probe_router(state: &AppState, router: &str, probes: &[Probe]) -> Result<(), JobError> {
    for chunk in probes.chunks(32) {
        let reply = send_probes(state, router, chunk).await?;
        if chunk.iter().any(|probe| !probe.trust.is_fleet()) {
            require_public_certificates(router, &reply)?;
        }
    }
    Ok(())
}

async fn send_probes(state: &AppState, node: &str, probes: &[Probe]) -> JobResult {
    let probes = json!(Probes {
        probes: probes.to_vec()
    });
    send_action(state, node, action::CLUSTER_ROUTER_PROBE, probes).await
}

/// Asks the Orbit Agent of `node` whether it presents public certificates. An older one without a CA does not get to an answer.
async fn ask_public_certificates(state: &AppState, node: &str) -> Result<(), JobError> {
    let reply = match send_probes(state, node, &[]).await {
        Err(error) if error.code() == "pki.no_caddy" => Value::Null,
        reply => reply?,
    };
    require_public_certificates(node, &reply)
}

/// Whether a `cluster.router_probe` reply is of an Orbit Agent that presents public certificates and proves them. An older one
/// presents its own, and passes a probe of it, whatever it was asked.
fn require_public_certificates(node: &str, reply: &Value) -> Result<(), JobError> {
    let report = serde_json::from_value::<ProbeReport>(reply.clone());
    if report.is_ok_and(|report| report.public_certificates) {
        return Ok(());
    }
    Err(JobError::coded(
        "route.certificate_unsupported",
        format_args!(
            "The Orbit Agent of node {node} cannot present the public certificate of a Route in the Cluster. Update it first."
        ),
    ))
}

async fn restore(
    state: &AppState,
    plan: &Plan,
    candidate: &Node,
    old: Option<&Node>,
) -> Result<(), JobError> {
    let id = plan.cluster.id;
    let config = match old {
        Some(old) if plan.routes_on(&candidate.name) => Some(Config {
            member_sources: plan.admitted(&candidate.name, [old]),
            ..Config::default()
        }),
        _ => closed_sites(id, &candidate.name).await?,
    };
    let closes = closes(config.as_ref());
    // One that still had an earlier configuration goes back below, once its Cluster is on record as before.
    let had_earlier = is_pending(id, &candidate.name).await?;
    let restored = if had_earlier {
        Ok(Value::Null)
    } else {
        if closes {
            close_site(id, &candidate.name).await?;
        }
        send_config(state, id, &candidate.name, config).await
    };
    // A candidate that keeps its proxies still dials the members by them, so they keep admitting it until a retry.
    restored?;
    let members = match old {
        Some(old) => {
            let excluded = [old.name.as_str(), &candidate.name];
            filters(state, plan, &excluded, Term::Final, |owner| {
                plan.admitted(owner, [old])
            })
            .await
        }
        None => open_members(state, plan, &[&candidate.name], &[], true).await,
    };
    members?;
    if !had_earlier {
        rule_taken(id, &candidate.name, closes).await?;
    }
    if let Some(old) = old.filter(|old| plan.mailpit_holder() == Some(&old.name)) {
        let serving = old_router_config(plan, old).await?;
        send_config(state, id, &old.name, Some(serving)).await?;
    }
    let c = &plan.cluster;
    let original = c.router.as_deref();
    record(c, original, original.map(|_| "active"), None, c.state).await?;
    close_lan(state, plan).await;
    if had_earlier && let Err(error) = settle(state, id, &candidate.name).await {
        tracing::warn!(cluster = id, node = %candidate.name, %error,
            "the Cluster Router candidate keeps its proxies until its sites and names can do without them");
    }
    Ok(())
}

/// Takes back what [`Plan::admit_routers`] opened beyond the Cluster as it is recorded now.
async fn close_lan(state: &AppState, plan: &Plan) {
    if let Some(holder) = plan.mailpit_holder() {
        vpn::sync_cluster_lan_firewall_for(state, holder).await;
    }
}

#[cfg(feature = "test-fixtures")]
tokio::task_local! {
    /// Fail a request that enters DNS grace, even though tests use a zero duration.
    pub static NO_DNS_GRACE: ();
}

async fn grace() {
    #[cfg(feature = "test-fixtures")]
    assert!(
        NO_DNS_GRACE.try_with(|_| ()).is_err(),
        "unexpected DNS grace"
    );
    // One deadline for DNS cache expiry, after an acknowledged hub update.
    #[cfg(not(any(test, feature = "test-fixtures")))]
    tokio::time::sleep(Duration::from_secs(
        u64::from(orbit_proto::cluster::DNS_TTL) + 1,
    ))
    .await;
    #[cfg(any(test, feature = "test-fixtures"))]
    tokio::time::sleep(Duration::ZERO).await;
}

/// Opens and checks every dial of the sites that `node` serves, as it is once `router` has the Cluster. It reads the records again each
/// time, so nothing is left out before the cutover and right before the configuration that brings those dials.
async fn open_cutover(
    state: &AppState,
    plan: &Plan,
    router: &Node,
    node: &str,
) -> Result<paths::Admission, JobError> {
    let id = plan.cluster.id;
    let answer = plan.uses_dns().then(|| plan.dns(router)).transpose()?;
    let after = async || {
        let (name, now) = (Some(router.name.as_str()), Utc::now());
        clusters::set_router(id, name, Some("active"), None, State::Active, now).await?;
        clusters::set_routing(id, Mode::Router, name, Some("active"), None, now).await?;
        db::vpn::delete_direct_answer(id).await?;
        match &answer {
            Some(answer) => db::vpn::set_cluster_answer(answer, now).await,
            None => Ok(()),
        }
    };
    Box::pin(paths::open_planned_routes(state, node, None, after)).await
}

/// Before `router` takes the Cluster over from `old`: checks that the sites both serve already work by the configurations they get
/// with that. An `old` one that is away has no working sites to keep, and must not wedge the change. The orders that change them ask
/// again: a firewall can have changed by then.
async fn admit_cutover(
    state: &AppState,
    plan: &Plan,
    router: &Node,
    old: Option<&Node>,
) -> Result<(), JobError> {
    let id = plan.cluster.id;
    drop(open_cutover(state, plan, router, &router.name).await?);
    if let Some(old) = old.filter(|old| state.presence.is_online(&old.name)) {
        drop(open_cutover(state, plan, router, &old.name).await?);
    }
    // The candidate can be a former Router that clients still reach by an earlier answer.
    if is_pending(id, &router.name).await? {
        settle_dns(state).await?;
    }
    Ok(())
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
        if let Some(old) = old.filter(|old| state.presence.is_online(&old.name)) {
            settle(state, c.id, &old.name).await?;
        }
        admit_cutover(state, plan, router, old).await?;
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
        if plan.has_public_certificates() {
            // Its proof is from the attempt before.
            probe_router(state, &router.name, &plan.router_config(router)?.1).await?;
        }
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

/// After a publication that failed, and with the prior answers stored again: has the `dns` holder confirm those and waits until what
/// it may have answered meanwhile expired.
async fn reconfirmed(state: &AppState, plan: &Plan) -> Result<(), JobError> {
    if plan.uses_dns() {
        vpn::publish_cluster_dns(state).await?;
        grace().await;
    }
    Ok(())
}

/// Leaves the `routers` and `members` with the transitional configurations they have, which serve whichever answer is out there. Their recovery has the
/// holder confirm the zone on record before it replaces them.
async fn leave_for_recovery(id: i64, routers: &[&str], members: &[&str]) -> Result<(), JobError> {
    let now = Utc::now();
    for router in routers {
        clusters::router_pending(id, router, now)
            .await
            .map_err(db_error)?;
    }
    for member in members.iter().filter(|member| !routers.contains(member)) {
        clusters::rule_owed(id, member, now)
            .await
            .map_err(db_error)?;
    }
    Ok(())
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
    // The hub may have applied the change it did not confirm, so it has to confirm the prior zone too.
    let published = match answer {
        Ok(()) => reconfirmed(state, plan).await,
        other => other,
    };
    let restored = match published {
        Ok(()) => restore(state, plan, candidate, old).await,
        // Clients may be led to either Router until it does.
        Err(_) => {
            let c = &plan.cluster;
            let original = c.router.as_deref();
            let mut both = vec![candidate.name.as_str()];
            both.extend(old.map(|old| old.name.as_str()));
            let kept = leave_for_recovery(id, &both, &plan.owners()).await;
            let recorded = record(c, original, original.map(|_| "active"), None, c.state).await;
            kept.and(recorded)
        }
    };
    // The first republication still saw an active Cluster, which withholds the inbox's name.
    let published = match published {
        Ok(()) if previous.is_none() && plan.mailpit_holder().is_some() => {
            vpn::publish_cluster_dns(state).await.map(|_| ())
        }
        other => other,
    };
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
    let after = After {
        router: Some(&router.name),
        state: State::Active,
    };
    // A firewall can have changed since the check before the staging. Both Routers then go on until a retry.
    if let Some(old) = old.filter(|old| state.presence.is_online(&old.name)) {
        // Its withdrawal asks again ([`withdraw_router`]).
        drop(open_after(state, c.id, &old.name, after).await?);
    }
    if old.is_some() && plan.mailpit_holder() == Some(&router.name) {
        let (config, _) = plan.router_config(router)?;
        send_config(state, c.id, &router.name, Some(config)).await?;
    }
    let withdrawn = match old {
        Some(old) => {
            let config = plan.routes_on(&old.name).then(|| Config {
                member_sources: plan.admitted(&old.name, [router]),
                ..Config::default()
            });
            withdraw_router(state, c.id, &old.name, config, after).await?
        }
        None => Value::Null,
    };
    // Only now the members let go of the old Router, unless it kept its proxies: its sites dial them until it confirmed otherwise.
    let plan = &plan.with_retained(Some(&router.name)).await?;
    filters(
        state,
        plan,
        &[&router.name, old_name.unwrap_or(&router.name)],
        Term::Final,
        |owner| plan.admitted(owner, [router]),
    )
    .await?;
    // The new Router confirmed its configuration before its probes.
    settled(c.id, &router.name).await?;
    record(c, Some(&router.name), Some("active"), None, State::Active).await?;
    settle_left(state, c.id).await?;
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

/// Withdraws the Cluster's DNS answers and every Router's and member's configuration. The `routers` are withdrawn best-effort. The
/// members must answer, and come last: one that keeps strangers out lets a Router in that kept its proxies.
async fn release(
    state: &AppState,
    plan: &Plan,
    routers: &[&str],
    after: After<'_>,
) -> Result<Vec<Value>, JobError> {
    let c = &plan.cluster;
    if plan.uses_dns() {
        vpn::cluster_dns_withdraw(state, c.id).await?;
        grace().await;
    }
    let mut withdrawn = Vec::new();
    for router in routers {
        withdrawn.push(withdraw_router(state, c.id, router, None, after).await?);
    }
    // A Router that kept its proxies still dials the members by them, for a site of its own.
    let plan = plan.with_retained(None).await?;
    for owner in owners_but(&plan, routers) {
        let sources = plan.admitted(owner, []);
        let config = open_sites(plan.cluster.id, owner, &sources).await?;
        let term = term_of(&config, &sources);
        give_rule(state, c.id, owner, config, term).await?;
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
        let serving: Vec<_> = routers
            .iter()
            .filter_map(|name| plan.nodes.get(*name))
            .collect();
        open_members(state, plan, &routers, &serving, false).await?;
        let after = After {
            router: None,
            state: State::Inactive,
        };
        release(state, plan, &routers, after).await
    })
    .await?;
    record(c, None, None, None, State::Inactive).await?;
    settle_left(state, c.id).await?;
    end_router_lan_change(c.id).await?;
    if plan.mailpit_holder().is_some() {
        // Only now does the holder's own address answer: the withdrawal above still saw an active Cluster.
        vpn::publish_cluster_dns(state).await?;
    }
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
            let opened = open_members(state, plan, &[&router.name], &[router], false).await;
            if let Err(error) = opened {
                let restored = cancel::settling(async {
                    filters(state, plan, &[&router.name], Term::Final, |owner| {
                        plan.admitted(owner, [router])
                    })
                    .await?;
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
        let after = After {
            router: Some(&router.name),
            state: State::Inactive,
        };
        let mut released = cancel::settling(release(state, plan, &[&router.name], after)).await?;
        released.pop().unwrap_or(Value::Null)
    } else {
        // A forced unset: the Router may be gone. A name it still answers for has to leave DNS first.
        if plan.answered {
            vpn::cluster_dns_withdraw(state, c.id).await?;
            grace().await;
        }
        let after = After {
            router: None,
            state: c.state,
        };
        withdraw_router(state, c.id, &router.name, None, after).await?
    };
    let remains = matches!(change, Change::Deactivate).then_some(router.name.as_str());
    let state_after = if remains.is_some() {
        State::Inactive
    } else {
        c.state
    };
    record(c, remains, remains.map(|_| "active"), None, state_after).await?;
    settle_left(state, c.id).await?;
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
    if matches!(change, Change::Set | Change::Activate) && plan.has_public_certificates() {
        // Before anything of the candidate or of a working Router changes. [`stage`] has the candidate prove each certificate
        // before DNS leads to it.
        Box::pin(ask_public_certificates(&state, &node)).await?;
    }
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

/// Finishes what an earlier change left `node` to drop or take, before a send of its sites, whose claim the caller holds. A running
/// change of the Cluster does that itself: its transitional rules serve both paths until cached DNS answers expired.
///
/// A former or outdated Router that has to keep its configuration does, and its sites go on by it. The rule of a detached holder
/// of the fleet Mailpit would refuse the visitors of a new site.
///
/// # Errors
///
/// Why a detached holder of the fleet Mailpit still has its rule.
pub async fn clear_abandoned(state: &AppState, node: &str) -> Result<(), JobError> {
    if clusters::membership_busy(node).await.map_err(db_error)? {
        return Ok(());
    }
    for (id, mail) in records_of(node).await? {
        // Never waits: whoever holds the Cluster may wait for this node's Route sends.
        let held = state.locks.try_claim([cluster_key(id)]).ok();
        let busy = clusters::router_busy(id).await.map_err(db_error)?;
        let finished = match held {
            Some(_held) if !busy => finish_pending(state, id, node, mail).await,
            _ if mail => Err(JobError::coded(
                "cluster.router_busy",
                "The Node's former Cluster is changing.",
            )),
            _ => continue,
        };
        kept_by_router(id, node, mail, finished)?;
    }
    Ok(())
}

/// The Clusters that `node` still owes something, and whether it is the detached holder of the fleet Mailpit there.
async fn records_of(node: &str) -> Result<Vec<(i64, bool)>, JobError> {
    let mut records = Vec::new();
    for id in clusters::departures(node).await.map_err(db_error)? {
        records.push((id, serves_both_paths(id, node).await?));
    }
    for (owing, id) in clusters::owed_rules().await.map_err(db_error)? {
        if owing == node && !records.iter().any(|(known, _)| *known == id) {
            records.push((id, false));
        }
    }
    Ok(records)
}

/// [`clear_abandoned`] for a converge of `node`, which sends more than its sites. It can be what brings the private DNS back, so
/// without an answer from that everything stays as it is.
pub async fn clear_before_converge(state: &AppState, node: &str) -> Result<(), JobError> {
    if records_of(node).await?.is_empty() {
        return Ok(());
    }
    if let Err(error) = vpn::confirm_dns(state).await {
        tracing::warn!(node, %error, "the node keeps an earlier Cluster configuration until private DNS confirms its answers");
        return Ok(());
    }
    paths::unlocked(state, move || async move {
        let _send = claim_site_sends(state, node).await;
        clear_abandoned(state, node).await
    })
    .await
}

/// Leaves a `node` that was a Router with what it kept, and a member with the rule it had: the sites and names that work by it matter
/// more than the withdrawal.
fn kept_by_router(
    id: i64,
    node: &str,
    mail: bool,
    finished: Result<(), JobError>,
) -> Result<(), JobError> {
    match finished {
        Err(error) if !mail => {
            tracing::warn!(cluster = id, node, code = error.code(), %error,
                "the Cluster Router keeps an earlier configuration; its next converge or Route change retries");
            Ok(())
        }
        finished => finished,
    }
}

fn cluster_key(id: i64) -> Key {
    Key::new(ResourceKind::Cluster, id.to_string())
}

/// Waits out a send of `member`'s sites that began before this membership change was recorded: it may be finishing an
/// earlier departure. Later ones see the running change ([`clear_abandoned`]).
async fn settle_site_sends(state: &AppState, member: &str) {
    drop(claim_site_sends(state, member).await);
}

async fn claim_site_sends(state: &AppState, node: &str) -> crate::locks::Claim {
    state
        .locks
        .claim([Key::new(ResourceKind::RouteSend, node)], None)
        .await
        .expect("an untimed send claim waits until free")
}

/// Finishes the one record of `node` and Cluster `id`. The caller holds the Cluster and the Route sends of `node`.
async fn finish_pending(state: &AppState, id: i64, node: &str, mail: bool) -> Result<(), JobError> {
    if !mail {
        return Box::pin(settle_held(state, id, node)).await;
    }
    // The Router brings it visitors for as long as an answer names that.
    settle_dns(state).await?;
    drop_departed(state, id, node).await
}

/// Has the holder of the fleet Mailpit drop the configuration of Cluster `id`, which it is no member of any more, then its firewall
/// the Routers there. DNS leads nobody through those any more. A failure leaves the departure recorded for the node's next
/// converge or Route change, and for a Hub restart.
async fn drop_departed(state: &AppState, id: i64, node: &str) -> Result<(), JobError> {
    let routers = dialling_routers(id, node).await?;
    let config = open_sites(id, node, &routers).await?;
    let term = term_of(&config, &routers);
    give_rule(state, id, node, config, term).await?;
    clusters::finish_departure(id, node)
        .await
        .map_err(db_error)?;
    vpn::sync_cluster_lan_firewall_for(state, node).await;
    Ok(())
}

/// Finishes what an earlier failure or a Hub restart left, holding each node and the Cluster. A restart may have cut a DNS
/// publication or its grace period short, so each is confirmed and waited for again before anything is withdrawn.
pub async fn resume_departures(state: AppState) {
    // The Routers first: a rule can wait for one of them.
    let owed = async {
        let mut nodes = clusters::departing_nodes().await?;
        let rules = clusters::owed_rules().await?;
        nodes.extend(rules);
        Ok::<_, laravel::Error>(nodes)
    };
    let nodes = match owed.await {
        Ok(nodes) => nodes,
        Err(error) => {
            tracing::error!(%error, "could not read unfinished Cluster changes");
            return;
        }
    };
    for (node, id) in nodes {
        match resume_departure(&state, id, &node).await {
            Err(error) if error.code() == paths::NO_OPERATION => {
                resume_in_operation(&state, id, node).await;
            }
            Err(error) => {
                tracing::warn!(cluster = id, %node, %error,
                    "a node kept its earlier Cluster configuration; its next converge or Route change retries");
            }
            Ok(()) => {}
        }
    }
}

/// Goes on with what `node` owes Cluster `id`. What replaces the configuration that `node` has must pass the tables of every node whose
/// switch ended since it owes that: this waited for it, or the Hub before did, or the recovery that goes on as an Operation now.
async fn resume_departure(state: &AppState, id: i64, node: &str) -> Result<(), JobError> {
    let Some(node_id) = db::node_ids::find(node).await.map_err(db_error)? else {
        // Its departure went with it.
        return Ok(());
    };
    let mut awaited = paths::Awaited::default();
    if let Some(since) = clusters::owes_since(id, node).await.map_err(db_error)? {
        awaited.since(since).await.map_err(db_error)?;
    }
    let attempt = move || resume_departure_of(state, id, node, node_id);
    paths::unlocked_since(state, &mut awaited, attempt).await
}

/// [`resume_departure`] of the node with this identity, which can end where a switch to strict access comes first.
async fn resume_departure_of(
    state: &AppState,
    id: i64,
    node: &str,
    node_id: orbit_hub_core::node_id::NodeId,
) -> Result<(), JobError> {
    let untimed = "an untimed claim waits until free";
    let _node = state.locks.claim([Key::node(node_id)], None).await;
    let _node = _node.expect(untimed);
    let _cluster = state.locks.claim([cluster_key(id)], None).await;
    let _cluster = _cluster.expect(untimed);
    // Another change can have finished it since.
    let records = records_of(node).await?;
    let Some((_, mail)) = records.into_iter().find(|(of, _)| *of == id) else {
        return Ok(());
    };
    let _send = claim_site_sends(state, node).await;
    finish_pending(state, id, node, mail).await
}

/// [`resume_departure`] as an Operation: only one asks a node with strict access for a path.
async fn resume_in_operation(state: &AppState, id: i64, node: String) {
    let input = json!({"node": node});
    let started = operations::start(state, &node, CADDY_CONVERGE, input, {
        let node = node.clone();
        |state| async move {
            resume_departure(&state, id, &node).await?;
            Ok(json!({"cluster_id": id, "node": node}))
        }
    });
    if let Err(error) = started.await {
        tracing::error!(cluster = id, %node, %error, "could not start the recovery of a Cluster Router");
    }
}

/// The records of a membership change, apart from its announcement.
struct Membership<'a> {
    id: i64,
    router: &'a str,
    member: &'a str,
    change: MembershipChange,
    dns: Option<&'a ClusterAnswer>,
    /// The leaving member serves both paths until DNS moved.
    keeps_config: bool,
    /// The Router and DNS have yet to follow.
    pending: bool,
    /// The member has yet to confirm the last rule for its private Routes.
    rule_owed: bool,
    /// That rule closes the leaving member, whatever becomes of the reason until it is given.
    closes: bool,
}

impl Membership<'_> {
    async fn write(&self) -> db::Result<()> {
        let (id, member, now) = (self.id, self.member, Utc::now());
        match self.change {
            MembershipChange::Add => {
                clusters::add_member(id, member, now).await?;
                clusters::finish_departure(id, member).await?;
            }
            MembershipChange::Remove => {
                if self.keeps_config {
                    clusters::record_departure(id, member, now).await?;
                }
                clusters::remove_member(id, member, now).await?;
                // A member that leaves takes its unfinished LAN refresh with it.
                clusters::finish_lan_refresh(member).await?;
            }
        }
        if self.pending {
            clusters::router_pending(id, self.router, now).await?;
        } else {
            clusters::router_settled(id, self.router).await?;
        }
        if self.closes {
            clusters::site_closed(id, member, now).await?;
        }
        if self.rule_owed {
            clusters::rule_owed(id, member, now).await?;
        } else {
            clusters::rule_confirmed(id, member).await?;
        }
        match self.dns {
            Some(answer) => db::vpn::set_cluster_answer(answer, now).await,
            None => db::vpn::delete_cluster_answer(id).await.map(|_| ()),
        }
    }
}

async fn record_membership(membership: &Membership<'_>) -> Result<(), JobError> {
    if let Some(answer) = membership.dns {
        vpn::validate_cluster_dns(answer)?;
    }
    // A concurrent VPN refresh must see the membership and its DNS answer in the same snapshot.
    db::transaction(async |_| {
        membership.write().await?;
        let updated = clusters::get(membership.id)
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
    settle_site_sends(&state, &member).await;
    leave_former_clusters(&state, id, &member).await?;
    // What an earlier change owes comes first, as after a restart. Only a Router that cannot do without what it kept goes on to
    // the check below: this join may be what gives it that again.
    match settle(&state, id, &router).await {
        Err(error) if error.code() != paths::NOT_OPEN => return Err(error),
        _ => {}
    }
    let mut candidate = Plan::load_live(id).await?;
    candidate.adopt_mailpit(&state, &router, &[]).await?;
    let (original, _) = candidate.router_config(candidate.node(&router)?)?;
    let node = db::get_node(&member)
        .await
        .map_err(db_error)?
        .ok_or_else(|| JobError::coded("node.not_found", "The joining Node was removed."))?;
    candidate.nodes.insert(member.clone(), node);
    candidate.routes.extend(
        clusters::node_private_routes(&member)
            .await
            .map_err(db_error)?,
    );
    candidate.routes.sort_unstable();
    let has_routes = candidate.routes_on(&member);
    if candidate.uses_dns() {
        vpn::cluster_dns_ready().await?;
    }
    let router_node = candidate.node(&router)?;
    let dns = candidate
        .uses_dns()
        .then(|| candidate.dns(router_node))
        .transpose()?;
    let (config, probes) = candidate.router_config(router_node)?;
    let joined = Membership {
        id,
        router: &router,
        member: &member,
        change: MembershipChange::Add,
        dns: dns.as_ref(),
        keeps_config: false,
        pending: true,
        // Without a private Route it gets no rule now, and still has the one it did not give up before.
        rule_owed: has_routes || owes_rule(id, &member).await?,
        closes: false,
    };
    // The Router's sites get their new dials with its configuration, before the member is one. A Router that missed an
    // earlier change, such as this member's own detachment, goes over to this configuration in one step.
    let open_joined = async || {
        let change = async || joined.write().await;
        Box::pin(paths::open_planned_routes(&state, &router, None, change)).await
    };
    drop(open_joined().await?);
    let outdated = is_pending(id, &router).await?;
    if outdated {
        let current = Plan::load_live(id).await?;
        retire_names(&state, &current, current.node(&router)?).await?;
    }
    if has_routes {
        apply_pki(&state, &member, action::PKI_RENEW).await?;
    }
    let holds_mailpit = candidate.mailpit_holder() == Some(&member);
    let staged = async {
        // The Router's own sites dial the member as soon as it has the proxies, and its clients come with the DNS answer. An
        // earlier change can have closed the member to WireGuard, so it lets the Router in first. Whoever has the member's own
        // address still gets in until that expired.
        let routers = candidate.member_sources(&member, router_node);
        let mut both = if has_routes {
            closed_to(id, &member, &routers).await?
        } else {
            None
        };
        if holds_mailpit {
            both = Some(candidate.both_paths(&member, &routers, both.unwrap_or_default()));
            clusters::record_departure(id, &member, Utc::now())
                .await
                .map_err(db_error)?;
        }
        if both.is_some() {
            give_rule(&state, id, &member, both, Term::Staged).await?;
        }
        if holds_mailpit {
            candidate.admit_routers(&state, &router, None).await?;
        }
        // The sites take their new dials with this. A firewall can have changed since the first check.
        let admission = open_joined().await?;
        clusters::router_pending(id, &router, Utc::now())
            .await
            .map_err(db_error)?;
        send_config(&state, id, &router, Some(config)).await?;
        drop(admission);
        if has_routes {
            probe_router(&state, &router, &probes).await?;
        }
        cancel::wait(std::future::ready(Ok(()))).await
    }
    .await;

    cancel::settling(async {
        let committed = match staged {
            Ok(()) => record_membership(&joined).await,
            Err(error) => Err(error),
        };
        if let Err(error) = committed {
            let recovery = async {
                if outdated {
                    // Its sites may need what it had before, which this configuration still has.
                    return settle(&state, id, &router).await;
                }
                if !is_pending(id, &router).await? {
                    // It was not given another configuration yet.
                    return Ok(());
                }
                send_config(&state, id, &router, Some(original)).await?;
                clusters::router_settled(id, &router)
                    .await
                    .map_err(db_error)
            };
            let error = restored(error, recovery.await.map(|()| Value::Null));
            // The member goes back to the rule it has outside the Cluster, once no proxy of the Router dials it.
            let cleared = if holds_mailpit {
                drop_departed(&state, id, &member).await
            } else {
                close_left(&state, id, &member).await
            };
            return Err(restored(error, cleared.map(|()| Value::Null)));
        }
        if dns.is_some() {
            vpn::publish_cluster_dns(&state).await?;
        }
        if has_routes {
            grace().await;
            send_config(
                &state,
                id,
                &member,
                Some(Config {
                    member_sources: candidate.member_sources(&member, router_node),
                    ..Config::default()
                }),
            )
            .await?;
            rule_taken(id, &member, false).await?;
        }
        if !outdated {
            clusters::router_settled(id, &router)
                .await
                .map_err(db_error)?;
        } else if let Err(error) = settle(&state, id, &router).await {
            // The earlier change stays on record with all that it owes.
            tracing::warn!(cluster = id, node = %router, %error, "the Cluster Router still owes an earlier change");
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

/// Before `member` joins Cluster `id`: has it drop what it still holds of a Cluster it left. What a former Router has to keep of
/// another Cluster stays: this one does not replace it.
async fn leave_former_clusters(state: &AppState, id: i64, member: &str) -> Result<(), JobError> {
    for (former, mail) in records_of(member).await? {
        // The rule it owes this Cluster comes with the change.
        if former == id && !mail && !is_pending(id, member).await? {
            continue;
        }
        paths::unlocked(state, move || async move {
            // The change holds its own Cluster. Another one that is changing keeps its record.
            let held = (former != id).then(|| state.locks.try_claim([cluster_key(former)]));
            if matches!(held, Some(Err(_))) {
                if mail {
                    return Err(JobError::coded(
                        "cluster.router_busy",
                        "The Node's former Cluster is changing.",
                    ));
                }
                return Ok(());
            }
            let _send = claim_site_sends(state, member).await;
            let finished = finish_pending(state, former, member, mail).await;
            kept_by_router(former, member, mail || former == id, finished)
        })
        .await?;
    }
    Ok(())
}

pub async fn node_remove_job(
    state: AppState,
    id: i64,
    router: String,
    member: String,
) -> JobResult {
    settle_site_sends(&state, &member).await;
    settle(&state, id, &router).await?;
    let mut after = Plan::load_live(id).await?;
    after.adopt_mailpit(&state, &router, &[&member]).await?;
    // The Router keeps sending the inbox's visitors to its leaving holder until cached answers expired.
    let holds_mailpit = after.mailpit_holder() == Some(&member);
    let routers = after.member_sources(&member, after.node(&router)?);
    let mut opened = open_sites(id, &member, &routers).await?;
    // An ingress member lets the Router in until that dropped its proxies, and gets its last rule after it.
    let closes = opened.is_some();
    if holds_mailpit {
        opened = Some(after.both_paths(&member, &routers, opened.unwrap_or_default()));
    }
    let used_dns = after.uses_dns();
    let has_routes = after.routes_on(&member);
    let previous_dns = has_routes
        .then(|| after.dns(after.node(&router)?))
        .transpose()?;
    after.nodes.remove(&member);
    after.answered = false;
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
    let left = Membership {
        id,
        router: &router,
        member: &member,
        change: MembershipChange::Remove,
        dns: dns.as_ref(),
        keeps_config: holds_mailpit,
        pending: true,
        rule_owed: closes || !has_routes && owes_rule(id, &member).await?,
        closes,
    };
    // The Router's sites go to the member by its own address afterwards. The way they use now stays open until the end.
    let planned = Box::pin(paths::open_planned_routes(
        &state,
        &router,
        Some(&member),
        async || left.write().await,
    ));
    drop(planned.await?);
    if has_routes {
        // From here on the member's rule, the Router or DNS can be other than the records say.
        clusters::router_pending(id, &router, Utc::now())
            .await
            .map_err(db_error)?;
        give_rule(&state, id, &member, opened, Term::Transition).await?;
    } else {
        cancel::wait(std::future::ready(Ok(()))).await?;
    }

    cancel::settling(async {
        if let Err(error) = record_membership(&left).await {
            if has_routes {
                return Err(restored(
                    error,
                    give_rule(
                        &state,
                        id,
                        &member,
                        Some(Config {
                            member_sources: after.member_sources(&member, router_node),
                            ..Config::default()
                        }),
                        Term::Final,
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
                    match record_membership(&Membership {
                        change: MembershipChange::Add,
                        dns: Some(previous_dns),
                        keeps_config: false,
                        // The Router still has its proxies. The holder may answer by either zone, and the member is open.
                        pending: true,
                        rule_owed: true,
                        closes: false,
                        ..left
                    })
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
        // No client comes through the Router any more. The node lets go of it whatever the Router answers: it is no
        // member now, so no later Cluster change would.
        let cleared = if holds_mailpit {
            drop_departed(&state, id, &member).await
        } else {
            Ok(())
        };
        // A firewall can have changed since the check before the commit. The Router then keeps its proxies for a retry.
        let admission = Box::pin(paths::open_served_routes(&state, &router)).await?;
        send_config(&state, id, &router, Some(config)).await?;
        drop(admission);
        let published_dns = previous_dns.is_some() || (!has_routes && (used_dns || dns.is_some()));
        if !has_routes && (used_dns || dns.is_some()) {
            vpn::publish_cluster_dns(&state).await?;
        }
        clusters::router_settled(id, &router)
            .await
            .map_err(db_error)?;
        let cleared = cleared.and(close_left(&state, id, &member).await);
        vpn::sync_cluster_lan_firewall_for(&state, &member).await;
        if published_dns {
            vpn::sync_cluster_peers_now(&state).await;
        } else {
            // Even without Cluster DNS, membership changes `clustered_nodes` (and `<member>` suffixes) in the zone.
            vpn::publish_now(&state).await;
        }
        cleared?;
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

/// Sends `probes` to `node` and requires its Orbit Agent to report the direct-client capability. An older Orbit Agent
/// omits it: it is refused by capability, never by version.
async fn probe_capable(state: &AppState, node: &str, probes: &[Probe]) -> Result<(), JobError> {
    let batches: Vec<&[Probe]> = if probes.is_empty() {
        vec![&[]]
    } else {
        probes.chunks(32).collect()
    };
    for batch in batches {
        let reply = send_probes(state, node, batch).await?;
        require_capability(node, &reply)?;
        if batch.iter().any(|probe| !probe.trust.is_fleet()) {
            require_public_certificates(node, &reply)?;
        }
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
                "Node {node}'s Orbit Agent cannot enforce a direct-client policy. Update it before selecting direct mode."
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
        member_sources: plan.admitted(node, router),
        direct_clients,
        ..Config::default()
    }))
}

/// Configures every member that serves private names, and then the Router, with [`member_config`]. A Router that is yet to serve gets
/// nothing while an owner did not take its rule: that may not let it in.
async fn configure_owners(
    state: &AppState,
    plan: &Plan,
    router: Option<&Node>,
    direct: Option<&[String]>,
    term: Term,
) -> Result<(), JobError> {
    let id = plan.cluster.id;
    let mut result = Ok(());
    for owner in owners_but(
        plan,
        &router.map_or_else(Vec::new, |router| vec![&*router.name]),
    ) {
        let config = member_config(plan, owner, router, direct)?;
        let given = give_rule(state, id, owner, config, term).await;
        result = result.and(given.map(|_| ()));
    }
    // Its own sites dial the owners by its proxies as soon as it has them.
    if term == Term::Transition {
        result?;
        result = Ok(());
    }
    if let Some(router) = router {
        let config = member_config(plan, &router.name, Some(router), direct)?;
        // A firewall can have changed since the check before the staging.
        let _admission = match term {
            Term::Transition => Some(open_cutover(state, plan, router, &router.name).await?),
            _ => None,
        };
        let given = send_config(state, id, &router.name, config).await;
        result = result.and(given.map(|_| ()));
    }
    result
}

/// Switches the Cluster's routing mode in reversible stages, publishing DNS only for proved names.
pub async fn mode_job(state: AppState, id: i64, target: Target) -> JobResult {
    let plan = Plan::load(id).await?;
    match target {
        Target::Direct => {
            if let Some(router) = plan.cluster.active_router() {
                settle(&state, id, router).await?;
            }
            to_direct(&state, &plan).await
        }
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
    // The Router's order asks again ([`stage_direct`]).
    drop(open_direct(state, plan, router, &answer).await?);
    record_routing(c, Mode::Router, Some(&router.name), Some("staging"), None).await?;
    let clients = [WireGuardNetwork::configured().cidr()];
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
                let dns = restored_dns(state, plan, &previous).await;
                let restored = if dns.is_ok() {
                    restore_router_mode(state, plan, router).await
                } else {
                    // The owners admit the Router and direct clients until the holder said which of them it answers for.
                    let (name, active) = (Some(router.name.as_str()), Some("active"));
                    let kept = leave_for_recovery(c.id, &[&router.name], &plan.owners()).await;
                    kept.and(record_routing(c, Mode::Router, name, active, None).await)
                };
                Err(restored_with(error, dns.and(restored)))
            }
        }
    })
    .await
}

/// Checks that the sites the Cluster's `router` serves work once the members serve their names directly and it has no proxies.
async fn open_direct(
    state: &AppState,
    plan: &Plan,
    router: &Node,
    answer: &DirectAnswer,
) -> Result<paths::Admission, JobError> {
    let id = plan.cluster.id;
    let planned = Box::pin(paths::open_planned_routes(
        state,
        &router.name,
        None,
        async || {
            let now = Utc::now();
            clusters::set_routing(id, Mode::Direct, None, None, None, now).await?;
            db::vpn::delete_cluster_answer(id).await?;
            db::vpn::set_direct_answer(answer, now).await
        },
    ));
    planned.await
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
            give_rule(
                state,
                plan.cluster.id,
                owner,
                member_config(plan, owner, router, Some(&[]))?,
                Term::Transition,
            )
            .await?;
            probe_capable(state, owner, &plan.direct_probes(owner, Access::Denied)?).await?;
        }
    }
    for owner in owners.iter().copied().filter(|o| !is_router(o)) {
        give_rule(
            state,
            plan.cluster.id,
            owner,
            member_config(plan, owner, router, Some(clients))?,
            Term::Transition,
        )
        .await?;
    }
    if let Some(router) = router {
        let config = member_config(plan, &router.name, Some(router), Some(clients))?;
        let answer = plan.direct_answer()?;
        let _admission = open_direct(state, plan, router, &answer).await?;
        if router_required || plan.routes_on(&router.name) {
            send_config(state, plan.cluster.id, &router.name, config).await?;
        } else if let Err(error) = send_config(state, plan.cluster.id, &router.name, config).await {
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
    let clients = [WireGuardNetwork::configured().cidr()];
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

/// [`reconfirmed`] for the `previous` answers of a mode change, which this stores again.
async fn restored_dns(
    state: &AppState,
    plan: &Plan,
    previous: &vpn::StoredAnswers,
) -> Result<(), JobError> {
    if plan.uses_dns() {
        vpn::cluster_dns_restore(state, plan.cluster.id, previous).await?;
        grace().await;
    }
    Ok(())
}

/// Puts back Router-only access and the Router selection after a rejected `router -> direct` cutover.
async fn restore_router_mode(state: &AppState, plan: &Plan, router: &Node) -> Result<(), JobError> {
    let given = configure_owners(state, plan, Some(router), None, Term::Final).await;
    if given.is_err() {
        // The Router's record stands for all of them, so the Cluster does not stay in between.
        clusters::router_pending(plan.cluster.id, &router.name, Utc::now())
            .await
            .map_err(db_error)?;
    }
    record_routing(
        &plan.cluster,
        Mode::Router,
        Some(&router.name),
        Some("active"),
        None,
    )
    .await?;
    given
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
    let clients = [WireGuardNetwork::configured().cidr()];
    let withdrawn = match router {
        // The former Router serves its own names directly: that must apply.
        Some(router) if plan.routes_on(&router.name) => {
            let answer = plan.direct_answer()?;
            let _admission = open_direct(state, plan, router, &answer).await?;
            let config = member_config(plan, &router.name, None, Some(&clients))?;
            send_config(state, c.id, &router.name, config).await?;
            settled(c.id, &router.name).await?;
            json!({"node": router.name})
        }
        Some(router) => {
            let after = After {
                router: None,
                state: c.state,
            };
            withdraw_router(state, c.id, &router.name, None, after).await?
        }
        None => Value::Null,
    };
    // The members let go of a Router only once it confirmed that its own sites do not dial them by its proxies any more.
    let plan = &plan.with_retained(None).await?;
    let members: Vec<_> = plan
        .owners()
        .into_iter()
        .filter(|o| router.is_none_or(|r| r.name != *o))
        .map(str::to_owned)
        .collect();
    for owner in &members {
        give_rule(
            state,
            c.id,
            owner,
            member_config(plan, owner, None, Some(&clients))?,
            Term::Final,
        )
        .await?;
    }
    record_routing(c, Mode::Direct, None, None, None).await?;
    settle_left(state, c.id).await?;
    end_router_lan_change(c.id).await?;
    close_lan(state, plan).await;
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
    settle(state, c.id, &router.name).await?;
    admit_cutover(state, plan, router, None).await?;
    apply_pki(state, &router.name, action::CLUSTER_ROUTER_PREPARE).await?;
    record_routing(c, Mode::Direct, Some(&router.name), Some("staging"), None).await?;
    let clients = [WireGuardNetwork::configured().cidr()];
    let staged = async {
        for node in plan.owners().into_iter().filter(|o| *o != router.name) {
            apply_pki(state, node, action::PKI_RENEW).await?;
        }
        configure_owners(state, plan, Some(router), Some(&clients), Term::Transition).await?;
        plan.admit_routers(state, &router.name, None).await?;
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
                let dns = restored_dns(state, plan, &previous).await;
                let restored = if dns.is_ok() {
                    restore_direct_mode(state, plan, router, &clients).await
                } else {
                    let kept = leave_for_recovery(c.id, &[&router.name], &plan.owners()).await;
                    kept.and(record_routing(c, Mode::Direct, None, None, None).await)
                };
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
    let after = After {
        router: None,
        state: c.state,
    };
    // The candidate's own sites dial the owners by its proxies until it dropped those.
    let config = member_config(plan, &router.name, None, Some(clients))?;
    withdraw_router(state, c.id, &router.name, config, after).await?;
    let plan = &plan.with_retained(None).await?;
    let mut result = Ok(());
    for owner in owners_but(plan, &[&router.name]) {
        let config = member_config(plan, owner, None, Some(clients))?;
        let given = give_rule(state, c.id, owner, config, Term::Final).await;
        result = result.and(given.map(|_| ()));
    }
    // An owner that did not take its rule owes it, and does not hold the Cluster in between.
    record_routing(c, Mode::Direct, None, None, None).await?;
    settle_left(state, c.id).await?;
    close_lan(state, plan).await;
    result
}

async fn finish_router(state: &AppState, plan: &Plan, router: &Node, dns: Value) -> JobResult {
    if plan.uses_dns() {
        grace().await;
    }
    configure_owners(state, plan, Some(router), None, Term::Final).await?;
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
            id: orbit_hub_core::node_id::NodeId::new(),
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
            login_user: None,
            agent: true,
            settings: orbit_proto::RoleSettings {
                caddy_https_port: https,
                ..Default::default()
            },
            offline_since: None,
            tags: Vec::new(),
            firewall: Default::default(),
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
            ids: BTreeMap::new(),
            certificates: BTreeMap::new(),
            obsolete: BTreeMap::new(),
            applied: BTreeMap::new(),
            router_obsolete: Vec::new(),
            mailpit: None,
            retained: Vec::new(),
            answered: false,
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
    fn an_overridden_router_port_still_probes_only_wireguard_on_443() {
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
        assert_eq!(addresses(&probes, "local.prod"), ["10.44.0.10:443"]);
        assert_eq!(
            addresses(&probes, "shop.prod"),
            ["192.168.6.12:443", "10.44.0.10:443"]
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
            ["10.44.0.0/24", "192.168.1.129"]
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
    fn a_router_lan_change_stages_old_and_new_sources_and_keeps_wireguard_dns() {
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
            p.member_sources("a", &router),
            ["10.44.0.10", "192.168.6.10", "192.168.7.10"]
        );
        // The listeners are the current addresses only; upstream probes accept only current sources.
        let (_, probes) = p.router_sites(&router).unwrap();
        assert!(
            probes
                .iter()
                .all(|probe| !probe.address.starts_with("192.168.6.10"))
        );
        assert_eq!(addresses(&probes, "local.prod"), ["10.44.0.10:443"]);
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
        assert_eq!(
            p.dns(&router).unwrap().router_address.to_string(),
            "10.44.0.10"
        );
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
    fn a_router_without_a_wireguard_address_is_refused() {
        let router = node("router", None, Some("192.168.6.10"), None);
        let plan = plan(vec![router.clone()], &[("local.prod", "router")]);
        let Err(error) = plan.router_sites(&router) else {
            panic!("a Router without WireGuard has no client-facing listener");
        };
        assert_eq!(error.code(), "cluster.router_node_invalid");
    }
}
