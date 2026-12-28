//! The complete, numbered firewall snapshot of a node ([`orbit_proto::firewall::Snapshot`]): built from the Hub's records,
//! numbered on the `nodes` row and delivered.
//!
//! - One queue per node ([`Queue`]) covers building, numbering, sending and settling, for every sender: a rule change, the
//!   catch-up, the Cluster LAN, and the orders that configure the node ([`beside`]). Only the running rule change adds or
//!   leaves out its own rule. Every other rule is in the snapshot when the last acknowledged one held it (`held`).
//! - The revision rises when the content differs from what the Hub numbered last. A number is never given to other
//!   content, so a late order of a refused change is older than the snapshot that took the change back.
//! - The rule change is saved with its number before anything is sent ([`Change`]). When the answer is lost, or the Hub
//!   restarts, what the node says it applied decides, before the next snapshot is built.
//! - A node that holds something this Hub never sent it (a Hub restored from a backup) gets nothing: only a converge an
//!   operator starts goes past it ([`overrule`]).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::Ipv4Addr;
use std::num::NonZeroU16;
use std::sync::{Arc, Mutex};

use orbit_proto::firewall::{
    Applied, Apply, ClusterLanAllow, ClusterLanProtocol, FirewallRule, Report, Snapshot, Transport,
    Verdict,
};
use orbit_proto::role_settings::{DEFAULT_CADDY_HTTP_PORT, DEFAULT_CADDY_HTTPS_PORT};
use orbit_proto::rpc::{self, FirewallList};
use orbit_proto::{FIREWALL_SNAPSHOT_CAPABILITY, action};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::db::{
    self,
    clusters::Cluster,
    firewall::{self as fdb, Change, Settled},
};
use crate::locks::{Claim, Key, ResourceKind};
use crate::operations::{
    self, JobError, JobResult, OrderReceiptOutcome, call, cancel, db_err, require_online,
};
use crate::presence::ConnId;

/// The node holds a snapshot this Hub never sent it, or rules it has no record of.
pub const REVISION_CONFLICT: &str = "firewall.revision_conflict";
/// The node has yet to apply the snapshot the Hub wants.
pub const REVISION_MISMATCH: &str = "firewall.revision_mismatch";
/// The node's agent takes no snapshots.
pub const UNSUPPORTED: &str = "firewall.snapshot_unsupported";

/// The last delivery the Hub tried per node: over which connection of its agent, and which revision. The catch-up tries
/// each pair once.
#[derive(Clone, Default)]
pub struct Attempts(Arc<Mutex<HashMap<String, Attempt>>>);

type Attempt = (Option<ConnId>, u64);

impl Attempts {
    fn made(&self, state: &AppState, node: &str, revision: u64) -> bool {
        self.0.lock().expect("firewall attempts").get(node)
            == Some(&(state.presence.connection(node), revision))
    }

    fn mark(&self, state: &AppState, node: &str, revision: u64) {
        let attempt = (state.presence.connection(node), revision);
        self.0
            .lock()
            .expect("firewall attempts")
            .insert(node.to_owned(), attempt);
    }
}

/// Whether the Hub sends `node` snapshots: a Linux node whose agent said it takes them.
pub fn takes(state: &AppState, node: &db::Node) -> bool {
    node.agent
        && node.platform == "linux"
        && state
            .node_states
            .known_roles(&node.name)
            .supports(FIREWALL_SNAPSHOT_CAPABILITY)
}

/// Whether the agent of `node` is known to take no snapshots, so that no rule change can reach it. An agent that never
/// reported says nothing yet.
pub fn refuses(state: &AppState, node: &db::Node) -> bool {
    node.agent
        && !takes(state, node)
        && (state.presence.is_online(&node.name)
            || state.node_states.reported(&node.name).is_some())
}

/// What a rule change did.
#[derive(Debug, Clone, PartialEq)]
pub enum Changed {
    /// The node applied it.
    Applied {
        /// Its answer; `{}` when only its report said so.
        answer: Value,
        /// Whether it held the rule before.
        held: bool,
        /// The revision it is on now.
        revision: u64,
    },
    /// The node's own policy already opens what the allow asks for, so there is no rule.
    Protected,
}

/// Carries out the recorded rule change of a running Operation and records how the rule ends.
///
/// # Errors
///
/// The `firewall_rule.*` code of a refusal or a failed delivery; the rule is then `failed`.
pub async fn change(state: &AppState, node: &str, change: &Change) -> Result<Changed, JobError> {
    let queue = Queue::enter(state, node).await?;
    let ready = async {
        require_online(state, node)
            .await
            .map_err(|e| JobError::coded("node.offline", e))?;
        if !takes(state, &queue.record().await?) {
            return Err(unsupported(node));
        }
        queue
            .prepare(Some(change), false, None)
            .await?
            .ok_or_else(|| conflict(node))
    };
    let snapshot = match ready.await {
        Ok(snapshot) => snapshot,
        Err(error) => {
            let error = super::rule_failure(error);
            fdb::fail(change.rule, error.code()).await.map_err(db_err)?;
            return Err(error);
        }
    };
    let held = fdb::get(node, change.rule)
        .await
        .map_err(db_err)?
        .is_some_and(|rule| rule.held == Some(true));
    let wanted = snapshot.applied();
    let sent = queue
        .send(Apply {
            snapshot,
            adds: (!change.removes).then_some(change.rule.unsigned_abs()),
        })
        .await;
    // The node may hold the change now, so a cancel no longer keeps its outcome from being recorded.
    Box::pin(cancel::settling(queue.conclude(change, held, wanted, sent))).await
}

/// Brings `node` to the snapshot the Hub wants, for a sender that changes no rule. Answers what it skipped, or the
/// agent's answer.
///
/// # Errors
///
/// The agent's refusal, or why the node could not be asked.
pub async fn deliver(state: &AppState, node: &str) -> JobResult {
    let queue = Queue::enter(state, node).await?;
    if !takes(state, &queue.record().await?) {
        return Ok(json!({"skipped": UNSUPPORTED}));
    }
    queue.deliver(None).await
}

/// [`deliver`], with the Cluster of `node` as `planned` in place of its record: opens the node to a Router before the
/// change that depends on it is recorded.
///
/// # Errors
///
/// As [`deliver`], and when the node holds something this Hub never sent it.
pub async fn admit(state: &AppState, node: &str, planned: db::clusters::Cluster) -> JobResult {
    let queue = Queue::enter(state, node).await?;
    if !takes(state, &queue.record().await?) {
        return Ok(json!({"skipped": UNSUPPORTED}));
    }
    let answer = queue.deliver(Some(planned)).await?;
    if answer["skipped"] == REVISION_CONFLICT {
        return Err(conflict(node));
    }
    Ok(answer)
}

/// The snapshot an order that configures `node` carries, with the queue its sender holds until the order ended. None for
/// an agent that takes none, and while the node holds something this Hub never sent it.
///
/// # Errors
///
/// When an earlier change cannot be settled, or the records do not read.
pub async fn beside<'a>(
    state: &'a AppState,
    node: &'a str,
    kind: &str,
) -> Result<Option<(Queue<'a>, Snapshot)>, JobError> {
    if !super::configures(kind) {
        return Ok(None);
    }
    let supported = db::get_node(node)
        .await
        .map_err(db_err)?
        .is_some_and(|record| takes(state, &record));
    if !supported {
        return Ok(None);
    }
    let queue = Queue::enter(state, node).await?;
    let Some(snapshot) = queue.prepare(None, false, None).await? else {
        return Ok(None);
    };
    state.firewall_attempts.mark(state, node, snapshot.revision);
    Ok(Some((queue, snapshot)))
}

/// A converge an operator started: when `node` holds something this Hub never sent it, the Hub's own records get a
/// higher revision, which the converge then delivers.
///
/// # Errors
///
/// As [`beside`].
pub async fn overrule(state: &AppState, node: &str) -> Result<(), JobError> {
    let queue = Queue::enter(state, node).await?;
    if takes(state, &queue.record().await?) {
        queue.prepare(None, true, None).await?;
    }
    Ok(())
}

/// The revision and digest `node` should report now, without giving out a new number. None while the Hub has yet to
/// number what it wants.
///
/// # Errors
///
/// When the records do not read.
pub async fn wanted(state: &AppState, node: &db::Node) -> Result<Option<Applied>, JobError> {
    let rules = fdb::list(Some(&node.name)).await.map_err(db_err)?;
    if node.firewall.change.is_some() || rules.iter().any(|rule| rule.held.is_none()) {
        return Ok(None);
    }
    let content = content(state, &node.name, &rules, None, None).await?;
    Ok(node
        .firewall
        .wanted
        .filter(|wanted| wanted.digest == content.digest()))
}

/// Takes one state report of `node`, already recorded: the one trigger that catches a node up. The first report over a
/// connection compares the node with a snapshot built from the records; a later one with the number on `node`.
pub(crate) fn reported(state: &AppState, node: &db::Node) {
    if !takes(state, node) || !state.presence.is_online(&node.name) {
        return;
    }
    let numbered = &node.firewall;
    let revision = numbered.wanted.map_or(0, |wanted| wanted.revision);
    if numbered.change.is_none() && state.firewall_attempts.made(state, &node.name, revision) {
        return;
    }
    // Another sender is at work. Its order, or the next report, brings the news.
    let Ok(claim) = state.locks.try_claim([Queue::key(&node.name)]) else {
        return;
    };
    let (state, node) = (state.clone(), node.name.clone());
    laravel::task::spawn(async move {
        let queue = Queue {
            state: &state,
            node: &node,
            _claim: claim,
        };
        if let Err(error) = queue.catch_up().await {
            tracing::warn!(%node, code = error.code(), %error, "could not bring the node's firewall up to date");
        }
    });
}

/// One sender's turn on a node's firewall.
pub struct Queue<'a> {
    state: &'a AppState,
    node: &'a str,
    _claim: Claim,
}

impl<'a> Queue<'a> {
    fn key(node: &str) -> Key {
        Key::new(ResourceKind::FirewallSend, node)
    }

    async fn enter(state: &'a AppState, node: &'a str) -> Result<Self, JobError> {
        let claim = cancel::wait(async {
            Ok(state
                .locks
                .claim([Self::key(node)], None)
                .await
                .expect("an untimed firewall claim waits until free"))
        })
        .await?;
        Ok(Self {
            state,
            node,
            _claim: claim,
        })
    }

    async fn record(&self) -> Result<db::Node, JobError> {
        db::get_node(self.node)
            .await
            .map_err(db_err)?
            .ok_or_else(|| {
                JobError::coded(
                    "node.not_found",
                    format_args!("node {} not found", self.node),
                )
            })
    }

    /// The snapshot the node last said it applied.
    fn applied(&self) -> Option<Applied> {
        self.state.node_states.latest(self.node)?.firewall?.applied
    }

    /// Asks the node what it holds now.
    async fn ask(&self) -> Result<Report, JobError> {
        call(self.state, self.node, &FirewallList {})
            .await
            .map_err(JobError::from)
    }

    /// Settles what an earlier sender left open, then builds and numbers the next snapshot, saved with `change` before
    /// anything is sent. None while the node holds something this Hub never sent it, unless an `operator` goes past it.
    async fn prepare(
        &self,
        change: Option<&Change>,
        operator: bool,
        planned: Option<Cluster>,
    ) -> Result<Option<Snapshot>, JobError> {
        let numbered = self.record().await?.firewall;
        let mut rules = fdb::list(Some(self.node)).await.map_err(db_err)?;
        let first = numbered.wanted.is_none() || rules.iter().any(|rule| rule.held.is_none());
        let report = if first || numbered.change.is_some() {
            Some(self.ask().await?)
        } else {
            None
        };
        let applied = report
            .as_ref()
            .map_or_else(|| self.applied(), |report| report.applied);
        // Rules of a node from before snapshots that this Hub has no record of: leaving them out would change access.
        let unknown = applied.is_none()
            && numbered.wanted.is_none()
            && report.as_ref().is_some_and(|report| {
                report
                    .rules
                    .iter()
                    .any(|held| !rules.iter().any(|rule| wire(rule).as_ref() == Ok(held)))
            });
        let conflict = unknown || applied.is_some_and(|held| held.conflicts_with(numbered.wanted));
        if conflict && !operator {
            tracing::warn!(
                node = self.node,
                "the node's firewall is ahead of this Hub's records"
            );
            return Ok(None);
        }
        if let Some(saved) = &numbered.change {
            let settled = if !conflict && applied == numbered.wanted {
                Settled::Applied
            } else {
                Settled::Refused(operations::interrupt::CODE)
            };
            fdb::settle(self.node, saved, settled)
                .await
                .map_err(db_err)?;
        }
        if let Some(report) = report.filter(|_| first) {
            let holds: Vec<i64> = rules
                .iter()
                .filter(|rule| wire(rule).is_ok_and(|rule| report.rules.contains(&rule)))
                .map(|rule| rule.id)
                .collect();
            fdb::settle_unknown(self.node, &holds)
                .await
                .map_err(db_err)?;
        }
        if first || numbered.change.is_some() {
            rules = fdb::list(Some(self.node)).await.map_err(db_err)?;
            crate::extensions::firewall_changed(self.node.to_owned());
        }
        let mut snapshot = content(self.state, self.node, &rules, change, planned).await?;
        let digest = snapshot.digest();
        snapshot.revision = match numbered.wanted {
            Some(wanted) if !conflict && wanted.digest == digest => wanted.revision,
            wanted => {
                let highest = |held: Option<Applied>| held.map_or(0, |held| held.revision);
                highest(wanted).max(highest(applied)) + 1
            }
        };
        let next = snapshot.applied();
        if change.is_some() || numbered.wanted != Some(next) {
            fdb::number(self.node, next, change).await.map_err(db_err)?;
        }
        Ok(Some(snapshot))
    }

    async fn send(&self, apply: Apply) -> Result<OrderReceiptOutcome, JobError> {
        self.state
            .firewall_attempts
            .mark(self.state, self.node, apply.snapshot.revision);
        // A number of its own: a saved change is settled from the node's report, never by sending its order again.
        let id = format!("firewall-{}", Uuid::new_v4());
        operations::send_order_receipt_outcome(
            self.state,
            self.node,
            action::FIREWALL_APPLY,
            json!(apply),
            id,
        )
        .await
    }

    async fn deliver(&self, planned: Option<Cluster>) -> JobResult {
        let Some(snapshot) = self.prepare(None, false, planned).await? else {
            return Ok(json!({"skipped": REVISION_CONFLICT}));
        };
        if self.applied() == Some(snapshot.applied()) {
            return Ok(json!({"skipped": "firewall.unchanged"}));
        }
        let apply = Apply {
            snapshot,
            adds: None,
        };
        match self.send(apply).await? {
            OrderReceiptOutcome::Receipt(receipt) => receipt.into_result(),
            OrderReceiptOutcome::FencedPreStart => Err(rpc::cancelled()),
        }
    }

    /// Records how a sent rule change ended. Anything but the node's own success is settled from what it says it applied.
    async fn conclude(
        &self,
        change: &Change,
        held: bool,
        wanted: Applied,
        sent: Result<OrderReceiptOutcome, JobError>,
    ) -> Result<Changed, JobError> {
        let settle = async |settled: Settled<'_>| {
            fdb::settle(self.node, change, settled)
                .await
                .map_err(|error| JobError::from(db_err(error)))
        };
        let error = match sent {
            Ok(OrderReceiptOutcome::Receipt(receipt)) => match receipt.into_result() {
                Ok(answer) if answer["protected"] == true => {
                    settle(Settled::Protected).await?;
                    self.take_back().await;
                    return Ok(Changed::Protected);
                }
                Ok(answer) => {
                    settle(Settled::Applied).await?;
                    return Ok(Changed::Applied {
                        answer,
                        held,
                        revision: wanted.revision,
                    });
                }
                Err(error) => error,
            },
            Ok(OrderReceiptOutcome::FencedPreStart) => rpc::cancelled(),
            Err(error) => error,
        };
        let error = super::rule_failure(error);
        match self.ask().await {
            Ok(report) if report.applied == Some(wanted) => {
                settle(Settled::Applied).await?;
                Ok(Changed::Applied {
                    answer: json!({}),
                    held,
                    revision: wanted.revision,
                })
            }
            Ok(_) => {
                settle(Settled::Refused(error.code())).await?;
                self.take_back().await;
                Err(error)
            }
            // The change stays saved: the node's next report settles it.
            Err(unread) => {
                tracing::warn!(node = self.node, error = %unread, "a firewall change waits for the node's report");
                fdb::fail(change.rule, error.code()).await.map_err(db_err)?;
                Err(error)
            }
        }
    }

    /// Numbers and sends the snapshot without a change the node refused. Its higher revision also keeps an order of the
    /// change that is still under way from being applied late.
    async fn take_back(&self) {
        if let Err(error) = self.deliver(None).await {
            tracing::warn!(node = self.node, code = error.code(), %error, "the node keeps its former firewall revision until it returns or converges");
        }
    }

    async fn catch_up(&self) -> Result<(), JobError> {
        if db::node_removal::claimed(self.node).await.map_err(db_err)? {
            return Ok(());
        }
        let attempts = &self.state.firewall_attempts;
        let Some(snapshot) = self.prepare(None, false, None).await? else {
            let numbered = self.record().await?.firewall.wanted;
            attempts.mark(self.state, self.node, numbered.map_or(0, |w| w.revision));
            return Ok(());
        };
        if self.applied() == Some(snapshot.applied()) {
            attempts.mark(self.state, self.node, snapshot.revision);
            return Ok(());
        }
        if attempts.made(self.state, self.node, snapshot.revision) {
            return Ok(());
        }
        let apply = Apply {
            snapshot,
            adds: None,
        };
        match self.send(apply).await? {
            OrderReceiptOutcome::Receipt(receipt) => receipt.into_result().map(drop),
            OrderReceiptOutcome::FencedPreStart => Ok(()),
        }
    }
}

fn conflict(node: &str) -> JobError {
    JobError::coded(
        REVISION_CONFLICT,
        format_args!(
            "node {node} holds a firewall this Hub never sent it; converge the node to replace it with the Hub's rules"
        ),
    )
}

fn unsupported(node: &str) -> JobError {
    JobError::coded(
        UNSUPPORTED,
        format_args!("the agent of node {node} takes no firewall snapshots; update it first"),
    )
}

/// Rule `rule` as the node holds it.
fn wire(rule: &fdb::Rule) -> Result<FirewallRule, JobError> {
    let invalid = || {
        JobError::coded(
            "firewall.input_invalid",
            format_args!("firewall rule {} does not read", rule.id),
        )
    };
    Ok(FirewallRule {
        id: u64::try_from(rule.id).map_err(|_| invalid())?,
        action: match rule.action.as_str() {
            "allow" => Verdict::Allow,
            "deny" => Verdict::Deny,
            _ => return Err(invalid()),
        },
        port: rule.port.clone(),
        protocol: match rule.protocol.as_str() {
            "tcp" => Transport::Tcp,
            "udp" => Transport::Udp,
            "any" => Transport::Any,
            _ => return Err(invalid()),
        },
        source: rule.source.clone(),
    })
}

/// What the Hub decides about `node`, not numbered yet: the rules the last acknowledged snapshot held, with `change`
/// carried out, the transport ports and the node's Cluster LAN peers, with `planned` in place of that Cluster's record.
async fn content(
    state: &AppState,
    node: &str,
    rules: &[fdb::Rule],
    change: Option<&Change>,
    planned: Option<Cluster>,
) -> Result<Snapshot, JobError> {
    let rules = rules
        .iter()
        .filter(|rule| match change {
            Some(change) if change.rule == rule.id => !change.removes,
            _ => rule.held == Some(true),
        })
        .map(wire)
        .collect::<Result<Vec<_>, _>>()?;
    let ports = state.firewall_ports.transport();
    let listen_port = match db::vpn::settings().await.map_err(db_err)? {
        Some(settings) => settings.listen_port,
        None => ports
            .wireguard
            .map_or(super::DEFAULT_WIREGUARD_PORT, NonZeroU16::get),
    };
    let mut nodes = db::list_nodes(None, usize::MAX >> 1)
        .await
        .map_err(db_err)?;
    let removing = db::vpn::removing_nodes().await.map_err(db_err)?;
    // The others no longer admit a node that is leaving; its own firewall stays as it is until it is gone.
    nodes.retain(|n| n.name == node || !removing.contains(&n.name));
    let mut clusters = db::clusters::list().await.map_err(db_err)?;
    if let Some(planned) = planned {
        clusters.retain(|cluster| cluster.id != planned.id);
        clusters.push(planned);
    }
    let departing = db::clusters::departing_nodes().await.map_err(db_err)?;
    let cluster_lan = cluster_lan_allows(&nodes, &clusters, &departing, listen_port)
        .remove(node)
        .unwrap_or_default();
    Ok(Snapshot::new(0, rules, ports, cluster_lan))
}

/// Inbound LAN allow rules for each Cluster member with a private `lan_ip`:
/// - UDP on `listen_port` from every other Cluster member's `lan_ip`;
/// - TCP on the member's effective Caddy HTTP and HTTPS ports from the Cluster Router's `lan_ip`.
///
/// A node in `departing` (with the Cluster) is no member, but the Router may still bring it visitors: it keeps the TCP
/// rules until its departure ends.
pub fn cluster_lan_allows(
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

#[cfg(test)]
mod tests;
