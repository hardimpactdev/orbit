//! The complete, numbered firewall snapshot of a node ([`orbit_proto::firewall::Snapshot`]): built from the Hub's records,
//! numbered on the `nodes` row and delivered.
//!
//! - One queue per node ([`Queue`]) covers building, numbering, sending and settling, for every sender: a rule change, the
//!   catch-up, the Cluster LAN, and the orders that configure the node ([`beside`]). Only the running rule change adds or
//!   leaves out its own rule. Every other rule is in the snapshot when the last acknowledged one held it (`held`).
//! - The revision rises when the content differs from what the Hub numbered last. A number is never given to other
//!   content, so a late order of a refused change is older than the snapshot that took the change back.
//! - The rule change is saved with its number before anything is sent ([`Change`]). When the answer is lost, or the Hub
//!   restarts, what the node says it applied decides, before the next snapshot is built. Until the node can say so the
//!   change's Operation keeps running ([`settled`]), and it never sends the change again.
//! - A change of the Cluster LAN records marks the snapshots built from them ([`fdb::lan_changed`]). A marked node is not in
//!   sync, and gets what the Hub wants now once the change is committed ([`renumber`]) or with its next report.
//! - The source sets and exposures come from many more records. They are derived again and compared
//!   ([`super::exposures::supervise`]), not marked.
//! - A strict node's report also says which freed WireGuard addresses it no longer admits ([`db::address_waits`]).
//! - A node that stays connected and does not take a revision gets it again ([`outstanding`]).
//! - A new number is given out only right after the node itself said what it holds ([`Queue::prepare`]). Its last report
//!   does not count: it can be older than a revocation this Hub, restored from a backup, knows nothing about. The number is above
//!   every one that the node names, also that of a switch it put back ([`Queue::ask`]).
//! - What a node that can be strict just said that it holds goes to it in no order, neither one of its own nor one that
//!   configures it. So a switch it confirmed is never sent twice.
//! - A node that reports no revision (its agent takes no snapshots, or such an agent changed its rules) is judged by the
//!   rules it says it holds. A missing capability alone says nothing about a change ([`took`]).
//! - A node that holds something this Hub never sent it (a Hub restored from a backup) gets nothing: only a converge an
//!   operator starts goes past it ([`overrule`]).
//! - Every snapshot carries the access that the node confirmed. Only a [`switch`] asks for another one, and nothing else is sent
//!   while one is open. A node that could be strict is asked which access it confirmed before it gets anything, and what it says
//!   counts, not what a backup had.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::{IpAddr, Ipv4Addr};
use std::num::NonZeroU16;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use orbit_proto::firewall::exposure::{ADMIN_SET, Access, Source, Zone};
use orbit_proto::firewall::{
    Applied, Apply, ClusterLanAllow, ClusterLanProtocol, Digest, FirewallRule, Report, Snapshot,
    Transport, TransportPorts, Verdict,
};
use orbit_proto::role_settings::{DEFAULT_CADDY_HTTP_PORT, DEFAULT_CADDY_HTTPS_PORT};
use orbit_proto::rpc::{self, FirewallList};
use orbit_proto::{
    FIREWALL_GRANTS_CAPABILITY, FIREWALL_SNAPSHOT_CAPABILITY, FIREWALL_STRICT_CAPABILITY, action,
};
use serde::Deserialize as _;
use serde_json::json;
use tokio::sync::watch;
use uuid::Uuid;

use super::admission::Table;
use super::exposures::{Derived, Fleet, Records};
use crate::AppState;
use crate::db::{
    self,
    clusters::Cluster,
    firewall::{self as fdb, Change, Ended, Outcome, Recorded},
};
use crate::locks::{Claim, Key, ResourceKind};
use crate::operations::{
    self, JobError, JobResult, OrderReceiptOutcome, call, cancel, db_err, require_online,
};
use crate::presence::Connection;

pub mod switch;

/// The node holds a snapshot this Hub never sent it, or rules it has no record of.
pub const REVISION_CONFLICT: &str = "firewall.revision_conflict";
/// The node has yet to apply the snapshot the Hub wants.
pub const REVISION_MISMATCH: &str = "firewall.revision_mismatch";
/// The node's agent takes no snapshots.
pub const UNSUPPORTED: &str = "firewall.snapshot_unsupported";

/// The last delivery the Hub tried per node: over which connection of its agent, and which revision. A report makes the
/// Hub try each pair once. The connection is the one that reaches the node, over which a new order goes: each new one is
/// another try. A node that stays connected and did not take a revision is tried again after a growing wait
/// ([`outstanding`]): the revision can be the one that takes access away.
#[derive(Clone)]
pub struct Attempts {
    tried: Arc<Mutex<HashMap<String, Attempt>>>,
    /// What each node answered that it applied, until its next report says so itself.
    took: Arc<Mutex<HashMap<String, Applied>>>,
    /// Counts the settled rule changes and switches; a job whose answer was lost watches it.
    settled: Arc<watch::Sender<u64>>,
    /// How long a node that did not take a revision is left alone the first time.
    pub(super) first_wait: Duration,
}

/// The wait after the first try, unless a test says otherwise.
const FIRST_WAIT: Duration = if cfg!(any(test, feature = "test-fixtures")) {
    Duration::ZERO
} else {
    Duration::from_secs(10)
};

/// How long to leave a node alone after `tries` deliveries of one revision that it did not take: `first`, then twice as long each
/// time, up to five minutes.
fn wait(first: Duration, tries: u32) -> Duration {
    let longer = 2u32.pow(tries.saturating_sub(1).min(5));
    (first * longer).min(Duration::from_mins(5))
}

#[derive(Clone)]
struct Attempt {
    connection: Option<Connection>,
    revision: u64,
    at: Instant,
    /// How often this revision went out over this connection.
    tries: u32,
}

impl Default for Attempts {
    fn default() -> Self {
        Self {
            tried: Arc::default(),
            took: Arc::default(),
            settled: Arc::new(watch::Sender::new(0)),
            first_wait: FIRST_WAIT,
        }
    }
}

impl Attempts {
    fn made(&self, state: &AppState, node: &str, revision: u64) -> bool {
        let connection = state.presence.connection(node);
        self.last(node)
            .is_some_and(|last| (last.connection, last.revision) == (connection, revision))
    }

    fn last(&self, node: &str) -> Option<Attempt> {
        let tried = self.tried.lock().expect("firewall attempts");
        tried.get(node).cloned()
    }

    fn mark(&self, state: &AppState, node: &str, revision: u64) {
        let tries = if self.made(state, node, revision) {
            self.last(node).map_or(0, |last| last.tries)
        } else {
            0
        };
        let attempt = Attempt {
            connection: state.presence.connection(node),
            revision,
            at: Instant::now(),
            tries: tries.saturating_add(1),
        };
        let mut tried = self.tried.lock().expect("firewall attempts");
        tried.insert(node.to_owned(), attempt);
    }

    /// Keeps under `new` what is known of the node that was called `old`.
    pub(crate) fn rename(&self, old: &str, new: &str) {
        fn move_key<T>(map: &mut HashMap<String, T>, old: &str, new: &str) {
            map.remove(new);
            if let Some(value) = map.remove(old) {
                map.insert(new.to_owned(), value);
            }
        }
        move_key(&mut self.tried.lock().expect("firewall attempts"), old, new);
        move_key(&mut self.took.lock().expect("firewall answers"), old, new);
    }

    /// Keeps what `node` answered that it applied; None once its report counts.
    fn take(&self, node: &str, applied: Option<Applied>) {
        let mut took = self.took.lock().expect("firewall answers");
        match applied {
            Some(applied) => took.insert(node.to_owned(), applied),
            None => took.remove(node),
        };
    }

    /// Wakes the jobs that wait for a change to be settled.
    fn wake(&self) {
        self.settled
            .send_modify(|count| *count = count.wrapping_add(1));
    }

    fn took(&self, node: &str) -> Option<Applied> {
        self.took
            .lock()
            .expect("firewall answers")
            .get(node)
            .copied()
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

/// How a sent change ended for the job that sent it.
enum Answer {
    Ended(Ended),
    /// The node does not hold the change, for this reason.
    Refused(JobError),
    /// The answer is lost, and the node could not be asked either.
    Unknown(JobError),
}

/// Carries out the recorded rule change of a running Operation and records how the rule ends. When the answer is lost and
/// the node cannot be asked, it waits for the node's next report.
///
/// # Errors
///
/// The `firewall_rule.*` code of a refusal or a failed delivery; the rule is then `failed`.
pub async fn change(state: &AppState, node: &str, change: &Change) -> Result<Ended, JobError> {
    // Nothing is sent before the change is saved, so any failure up to there, a cancel in the queue included, ends the
    // rule here: an added one stays out, a removed one stays in.
    let ready = async {
        let queue = Queue::enter(state, node).await?;
        require_online(state, node)
            .await
            .map_err(|e| JobError::coded("node.offline", e))?;
        let record = queue.record().await?;
        if !takes(state, &record) {
            return Err(unsupported(node));
        }
        let prepared = queue.prepare(Some(change), false, None).await?;
        let snapshot = prepared.ok_or_else(|| conflict(node))?.snapshot;
        let saved = queue.record().await?.firewall.change;
        let saved = saved.ok_or("the firewall change was not saved")?;
        Ok((queue, snapshot, saved))
    };
    let (queue, snapshot, saved) = match ready.await {
        Ok(ready) => ready,
        Err(error) => return Err(failed(change, super::rule_failure(error)).await?),
    };
    let wanted = snapshot.applied();
    let sent = queue
        .send(Apply {
            snapshot,
            adds: (!saved.removes).then_some(saved.rule.unsigned_abs()),
            switch: None,
        })
        .await;
    // The node may hold the change now, so a cancel no longer keeps its outcome from being recorded.
    let answer = Box::pin(cancel::settling(queue.conclude(&saved, wanted, sent))).await?;
    drop(queue);
    match answer {
        Answer::Ended(ended) => Ok(ended),
        Answer::Refused(error) => Err(error),
        Answer::Unknown(lost) => match settled(state, node, &saved).await {
            Ok(Ended::Refused(code)) if code == conflict_code(node) => {
                Err(super::rule_failure(conflict(node)))
            }
            Ok(Ended::Refused(_)) => Err(failed(&saved, lost).await?),
            Ok(ended) => Ok(ended),
            Err(error) => Err(failed(&saved, error).await?),
        },
    }
}

/// Marks the rule of `change` failed with the code of `error`, and answers that error.
async fn failed(change: &Change, error: JobError) -> Result<JobError, JobError> {
    fdb::fail(change.rule, error.code()).await.map_err(db_err)?;
    Ok(error)
}

/// How the change of an Operation a Hub restart cut off ended. A sent one is settled from what the node applied, now or,
/// when the node cannot be asked, from its next report. The change is not sent again.
///
/// # Errors
///
/// A cancel while it waits, or when the records do not read.
pub async fn recover(state: &AppState, node: &str, change: &Change) -> Result<Ended, JobError> {
    if let Some(ended) = fdb::ended(change.operation).await.map_err(db_err)? {
        return Ok(ended);
    }
    let try_now = async || {
        if let Err(error) = deliver(state, node).await {
            tracing::warn!(%node, code = error.code(), %error, "could not ask the node about an interrupted firewall change");
        }
    };
    let saved = db::get_node(node)
        .await
        .map_err(db_err)?
        .and_then(|record| record.firewall.change)
        .filter(|saved| saved.operation == change.operation);
    if let Some(saved) = saved {
        try_now().await;
        return settled(state, node, &saved).await;
    }
    // This Hub sent nothing. An earlier release sends one rule without a number: the node's own list knows about it.
    let held = async || {
        let rule = fdb::get(node, change.rule).await.map_err(db_err)?;
        Ok::<_, JobError>(rule.and_then(|rule| rule.held))
    };
    let interrupted = Ended::Refused(operations::interrupt::CODE.into());
    if held().await?.is_some() {
        return Ok(interrupted);
    }
    try_now().await;
    if held().await? != Some(!change.removes) {
        return Ok(interrupted);
    }
    let report = call(state, node, &FirewallList {})
        .await
        .map_err(JobError::from)?;
    if change.removes {
        fdb::delete(change.rule).await.map_err(db_err)?;
    } else {
        let active = fdb::status::ACTIVE;
        fdb::set_status(change.rule, active, None, chrono::Utc::now())
            .await
            .map_err(db_err)?;
    }
    Ok(Ended::Applied(Outcome {
        held: change.removes,
        table: report.table,
        rules: report.rules.len(),
        revision: report.applied.map_or(0, |applied| applied.revision),
    }))
}

/// Waits until a sender settled the saved `change` from what the node says it applied, however long the node is away.
async fn settled(state: &AppState, node: &str, change: &Change) -> Result<Ended, JobError> {
    let operation = change.operation;
    let ended = || Box::pin(async move { Ok(fdb::ended(operation).await.map_err(db_err)?) }) as _;
    until(state, node, ended).await
}

/// Waits until `ended` answers, and asks it again whenever a sender settled something or the presence of a node changed.
async fn until<'a, T>(
    state: &AppState,
    node: &str,
    ended: impl Fn() -> BoxFuture<'a, Result<Option<T>, JobError>>,
) -> Result<T, JobError> {
    let mut settled = state.firewall_attempts.settled.subscribe();
    let mut presence = state.presence.changes();
    cancel::wait(async {
        loop {
            settled.borrow_and_update();
            presence.borrow_and_update();
            if let Some(ended) = ended().await? {
                return Ok(ended);
            }
            if db::get_node(node).await.map_err(db_err)?.is_none() {
                return Err(JobError::coded(
                    "node.not_found",
                    format_args!("node {node} was removed"),
                ));
            }
            tokio::select! {
                _ = settled.changed() => {}
                _ = presence.changed() => {}
            }
        }
    })
    .await
}

/// Numbers and sends what the Hub wants now to each of `nodes` that is still marked ([`fdb::lan_changed`]).
pub(crate) async fn renumber(nodes: Vec<String>) {
    // Without a running Hub (a restore or a migration) the first report after its start does it.
    let Ok(state) = laravel::container::resolve::<AppState>().await else {
        return;
    };
    for node in nodes {
        let state = AppState::clone(&state);
        laravel::task::spawn(async move {
            if let Err(error) = renumber_one(&state, &node).await {
                tracing::warn!(%node, code = error.code(), %error, "the node's changed firewall waits for its next report");
            }
        });
    }
}

async fn renumber_one(state: &AppState, node: &str) -> Result<(), JobError> {
    if !state.presence.is_online(node) {
        return Ok(());
    }
    let queue = Queue::enter(state, node).await?;
    let record = queue.record().await?;
    // Another sender, such as one that admits a Router before the Cluster names it, may have been first.
    if !record.firewall.stale || !takes(state, &record) {
        return Ok(());
    }
    queue.catch_up().await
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

/// Whether `node` needs a delivery by `records`: its agent takes exposures and has others, or it did not take a revision, of
/// which every agent that takes snapshots is told again. A node that a change of the LAN records marked is not: that change sends
/// by the records it left ([`renumber`]), or the next report does.
pub(super) fn due(state: &AppState, node: &db::Node, records: &Records) -> bool {
    let known = state.node_states.known_roles(&node.name);
    let exposes = known.supports(FIREWALL_STRICT_CAPABILITY);
    takes(state, node)
        && !node.firewall.stale
        && (exposes && outdated(node, records) || outstanding(state, node))
}

/// [`deliver`] by `records`, which one turn read for all nodes, unless another sender is at work on `node`, or was since they were
/// read: what it numbered can be from later records, and these must not come after it. The next turn looks again.
pub(super) async fn deliver_when_free(
    state: &AppState,
    node: &str,
    records: &Records,
) -> Result<(), JobError> {
    let Ok(claim) = state.locks.try_claim([Queue::key(node)]) else {
        return Ok(());
    };
    let queue = Queue {
        state,
        node,
        records: Some(records),
        _claim: claim,
    };
    let record = queue.record().await?;
    let same = records
        .node(node)
        .is_some_and(|read| read.firewall == record.firewall);
    if same
        && due(state, &record, records)
        && let Some(prepared) = queue.prepare(None, false, None).await?
    {
        queue.send_unless_held(prepared).await?;
    }
    Ok(())
}

/// Whether the source sets and exposures that `records` give `node` differ from those the Hub numbered last, or which of them
/// Operations hold. A node that waits for a rule change or a switch, or holds something this Hub never sent it, is its sender's or
/// an operator's to bring on.
pub(super) fn outdated(node: &db::Node, records: &Records) -> bool {
    let numbered = &node.firewall;
    let recorded = numbered.recorded.and_then(|recorded| recorded.strict);
    numbered.change.is_none()
        && numbered.switch.is_none()
        && !numbered.conflict
        && (numbered.exposures != strict_digest(node, records, &records.derive(node))
            || recorded != strict_digest(node, records, &records.derive_recorded(node)))
}

/// The digest of what only a strict node uses, when the Hub `derived` this for `node`.
fn strict_digest(node: &db::Node, records: &Records, derived: &Derived) -> Option<Digest> {
    let mut wanted = Snapshot::new(0, Vec::new(), records.transport(), Vec::new());
    fill(&mut wanted, node, derived);
    wanted.strict_digest()
}

/// Decides about the numbers that nodes got after the backup this database was restored from, before anything else changes the
/// records. Paths that Operations opened or closed since, or that a settled listener let go, are no other policy, so the Hub takes such
/// a number for its own and goes on from there. (A listener in doubt that the backup does not know was left out by the restore.) It does when its records give the very policy that the node got, without those paths: the operator
/// rules, the transport ports, the Cluster LAN, what a strict node uses and the addresses its peers dial. Any other node is
/// ahead of this Hub, as one that somebody else numbered.
///
/// The records decide, not what the backup says about its own last number. That one can be from before a grant that the node
/// never heard of and that was revoked since. And a node that was away can be marked by a change that did not touch it.
///
/// # Errors
///
/// When the records do not read or write.
pub(crate) async fn take_up_restored(state: &AppState) -> db::Result<()> {
    let nodes = db::list_nodes(None, usize::MAX >> 1).await?;
    if nodes.iter().all(|node| node.firewall.ahead.is_none()) {
        return Ok(());
    }
    let records = match Records::load(state, None).await {
        Ok(records) => Some(records),
        Err(error) => {
            tracing::warn!(code = error.code(), %error, "nodes that got a firewall revision after the backup wait for an operator");
            None
        }
    };
    for node in &nodes {
        let numbered = &node.firewall;
        let Some(ahead) = &numbered.ahead else {
            continue;
        };
        let rules = fdb::list(Some(&node.name)).await?;
        let settled = !numbered.conflict
            && numbered.change.is_none()
            && numbered.switch.is_none()
            && rules.iter().all(|rule| rule.held.is_some());
        let same = records.as_ref().filter(|_| settled).is_some_and(|records| {
            let Ok(rules) = held_rules(&rules, None) else {
                return false;
            };
            let kind = Kind {
                strict: ahead.recorded.strict.is_some(),
                grants: ahead.peer_addresses.is_some(),
            };
            let ports = state.firewall_ports.transport();
            let (now, recorded) = build(
                &node.name,
                rules,
                ports,
                &records.fleet,
                Some(records),
                kind,
            );
            let addresses = ahead.peer_addresses.as_ref();
            recorded == ahead.recorded && addresses.is_none_or(|a| *a == now.peer_addresses)
        });
        if same {
            let beside = fdb::Beside {
                peer_addresses: ahead.peer_addresses.as_ref(),
                exposures: ahead.exposures,
                sources: ahead.sources.clone(),
                recorded: Some(ahead.recorded),
            };
            fdb::number(&node.name, ahead.applied, beside, None).await?;
        } else {
            fdb::forget_ahead(&node.name).await?;
        }
    }
    Ok(())
}

/// What `node` holds, when it settled on the revision that `records` give: it said that it applied the snapshot the Hub numbered
/// last, and nothing would change that one. The node can be away. None when it may have yet to hear of something.
///
/// # Errors
///
/// When the records do not read.
pub(super) async fn held_by(
    state: &AppState,
    node: &db::Node,
    records: &Records,
) -> Result<Option<Table>, JobError> {
    let numbered = &node.firewall;
    let reported = state.node_states.latest(&node.name);
    let reported = reported.and_then(|report| report.firewall);
    let applied = reported.as_ref().and_then(|firewall| firewall.applied);
    let took = state.firewall_attempts.took(&node.name);
    let holds = numbered.wanted.is_some() && [applied, took].contains(&numbered.wanted);
    if !holds
        || numbered.stale
        || numbered.conflict
        || numbered.change.is_some()
        || numbered.switch.is_some()
    {
        return Ok(None);
    }
    let rules = fdb::list(Some(&node.name)).await.map_err(db_err)?;
    let (snapshot, _) = content(state, &node.name, &rules, None, None, Some(records)).await?;
    let table = Table {
        snapshot,
        ssh_ports: reported.and_then(|firewall| firewall.ssh_ports),
    };
    Ok(numbered.names(&table.snapshot).then_some(table))
}

/// The operator rules that `node` keeps, as the last snapshot it acknowledged held them. None while it holds something this Hub never
/// sent it. Asks nobody, so the node can be away.
///
/// # Errors
///
/// When the records do not read.
pub(super) async fn kept_rules(node: &db::Node) -> Result<Option<Vec<FirewallRule>>, JobError> {
    if node.firewall.conflict {
        return Ok(None);
    }
    let rules = fdb::list(Some(&node.name)).await.map_err(db_err)?;
    held_rules(&rules, None).map(Some)
}

/// Whether `node` was sent what the Hub wants and, by its own word, does not hold it, and it is time to send that again.
/// What a node holds that this Hub never sent it, a rule change and a switch stay with their own senders.
pub(super) fn outstanding(state: &AppState, node: &db::Node) -> bool {
    let numbered = &node.firewall;
    let attempts = &state.firewall_attempts;
    let Some(wanted) = numbered.wanted else {
        return false;
    };
    let reported = state.node_states.latest(&node.name);
    let reported = reported.and_then(|report| report.firewall?.applied);
    let holds = reported == Some(wanted) || attempts.took(&node.name) == Some(wanted);
    let due = attempts.last(&node.name).is_some_and(|last| {
        last.revision == wanted.revision
            && last.at.elapsed() >= wait(attempts.first_wait, last.tries)
    });
    let own = numbered.change.is_none() && numbered.switch.is_none();
    own && !numbered.conflict && !holds && due
}

/// [`deliver`], and answers the table only once `node` itself said that it applied the snapshot, which is what the Hub wants now.
///
/// # Errors
///
/// Why the node does not hold it, or could not be asked.
pub(super) async fn confirm(state: &AppState, node: &str) -> Result<Table, JobError> {
    let queue = Queue::enter(state, node).await?;
    require_online(state, node).await?;
    let known = state.node_states.known_roles(node);
    if !takes(state, &queue.record().await?) || !known.supports(FIREWALL_STRICT_CAPABILITY) {
        return Err(unsupported(node));
    }
    let prepared = queue.prepare(None, false, None).await?;
    let Prepared { snapshot, held } = prepared.ok_or_else(|| conflict(node))?;
    let wanted = Some(snapshot.applied());
    if held != wanted {
        let apply = Apply {
            snapshot: snapshot.clone(),
            adds: None,
            switch: None,
        };
        queue.send_alone(apply).await?;
    }
    let report = queue.ask().await?;
    if report.applied != wanted {
        return Err(JobError::coded(
            REVISION_MISMATCH,
            format_args!("node {node} did not apply the firewall revision the Hub sent it"),
        ));
    }
    // Its own word also says which freed addresses it no longer admits.
    db::address_waits::confirmed(node, snapshot.applied())
        .await
        .map_err(db_err)?;
    Ok(Table {
        snapshot,
        ssh_ports: report.ssh_ports,
    })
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

/// The snapshot an order that configures `node` carries, with the queue its sender holds until the order ended. The queue comes
/// without one when a node that can be strict just said that it holds what the Hub wants. None for an agent that takes none,
/// while the node holds something this Hub never sent it, and while nothing tells which access it confirmed: the order is about
/// something else, and the node keeps its firewall.
///
/// # Errors
///
/// When an earlier change or a switch cannot be settled, or the records do not read.
pub async fn beside<'a>(
    state: &'a AppState,
    node: &'a str,
    kind: &str,
) -> Result<Option<(Queue<'a>, Option<Snapshot>)>, JobError> {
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
    let prepared = match queue.prepare(None, false, None).await {
        Ok(Some(prepared)) => prepared,
        Ok(None) => return Ok(None),
        Err(error) if error.code() == switch::UNKNOWN => return Ok(None),
        Err(error) => return Err(error),
    };
    // Such an agent was just asked. Any other holds no switch, and takes a repeat as it is.
    let known = state.node_states.known_roles(node);
    let exposes = known.supports(FIREWALL_STRICT_CAPABILITY);
    let revision = prepared.snapshot.revision;
    state.firewall_attempts.mark(state, node, revision);
    let is_held = exposes && prepared.held == Some(prepared.snapshot.applied());
    Ok(Some((queue, (!is_held).then_some(prepared.snapshot))))
}

/// A converge an operator started: when `node` holds something this Hub never sent it, the Hub's own records get a
/// higher revision, delivered in this one turn of the queue. A node that names no revision would otherwise contradict the
/// records again before the converge could send them. These records carry the access that the node confirmed, whatever a backup
/// says.
///
/// # Errors
///
/// As [`beside`], and [`switch::UNKNOWN`] when nothing tells which access the node confirmed.
pub async fn overrule(state: &AppState, node: &str) -> Result<(), JobError> {
    let queue = Queue::enter(state, node).await?;
    let record = queue.record().await?;
    if !takes(state, &record) {
        return Ok(());
    }
    let Some(Prepared { snapshot, held }) = queue.prepare(None, true, None).await? else {
        return Ok(());
    };
    if [record.firewall.wanted, held].contains(&Some(snapshot.applied())) {
        return Ok(());
    }
    let apply = Apply {
        snapshot,
        adds: None,
        switch: None,
    };
    queue.send_alone(apply).await.map(drop)
}

/// Whether the last snapshot the Hub numbered for `node` holds what it wants now.
///
/// # Errors
///
/// When the records do not read.
pub async fn current(state: &AppState, node: &db::Node) -> Result<bool, JobError> {
    let rules = fdb::list(Some(&node.name)).await.map_err(db_err)?;
    if node.firewall.change.is_some()
        || node.firewall.switch.is_some()
        || rules.iter().any(|rule| rule.held.is_none())
    {
        return Ok(false);
    }
    let (content, _) = content(state, &node.name, &rules, None, None, None).await?;
    Ok(node.firewall.names(&content))
}

/// Takes one state report of `node`, already recorded: the one trigger that catches a node up. The first report over a
/// connection compares the node with a snapshot built from the records; a later one with the number on `node`.
pub(crate) fn reported(state: &AppState, node: &db::Node) {
    let numbered = &node.firewall;
    state.firewall_attempts.take(&node.name, None);
    if numbered.access == Access::Strict
        && let Some(applied) = state
            .node_states
            .latest(&node.name)
            .and_then(|report| report.firewall?.applied)
    {
        let node = node.name.clone();
        laravel::task::spawn(async move {
            if let Err(error) = db::address_waits::confirmed(&node, applied).await {
                tracing::warn!(%node, %error, "could not record which addresses the node no longer admits");
            }
        });
    }
    // An agent switched to one without snapshots loads the rules this one kept, a change it applied among them.
    let rolled_back = !takes(state, node) && numbered.change.is_some();
    if !(takes(state, node) || rolled_back) || !state.presence.is_online(&node.name) {
        return;
    }
    let revision = numbered.wanted.map_or(0, |wanted| wanted.revision);
    if numbered.change.is_none()
        && numbered.switch.is_none()
        && !numbered.stale
        && state.firewall_attempts.made(state, &node.name, revision)
    {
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
            records: None,
            _claim: claim,
        };
        let done = if rolled_back {
            queue.give_up().await
        } else {
            queue.catch_up().await
        };
        if let Err(error) = done {
            tracing::warn!(%node, code = error.code(), %error, "could not bring the node's firewall up to date");
        }
    });
}

/// The number after every one that `node` holds, or that was ever given out or reserved for it.
fn next_revision(numbered: &fdb::Numbered, held: Option<Applied>) -> u64 {
    let given = [numbered.wanted, held].into_iter().flatten();
    let given = given.map(|given| given.revision);
    given.fold(numbered.highest, u64::max) + 1
}

/// What the Hub wants a node to hold, numbered.
struct Prepared {
    snapshot: Snapshot,
    /// What the node holds: by its own answer when it was asked, or else by its last report.
    held: Option<Applied>,
}

/// One sender's turn on a node's firewall.
pub struct Queue<'a> {
    state: &'a AppState,
    node: &'a str,
    /// What the snapshot is built from. None reads the records as they are then.
    records: Option<&'a Records>,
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
            records: None,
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

    /// Asks the node what it holds now. Every number it names is taken from then on, also one that only it remembers.
    async fn ask(&self) -> Result<Report, JobError> {
        let report = call(self.state, self.node, &FirewallList {}).await?;
        let put_back = report.switch.as_ref().map(|switch| switch.candidate);
        let named = [report.applied, put_back].into_iter().flatten();
        if let Some(highest) = named.max_by_key(|named| named.revision) {
            fdb::raise_highest(self.node, highest)
                .await
                .map_err(db_err)?;
        }
        Ok(report)
    }

    /// Settles what an earlier sender left open, then builds and numbers the next snapshot, saved with `change` before
    /// anything is sent. None while the node holds something this Hub never sent it, unless an `operator` goes past it, and when
    /// something changed the node's row since its caller read the [`Self::records`], such as the access that the node confirmed.
    ///
    /// # Errors
    ///
    /// Among others [`switch::UNSETTLED`] while a switch of the access is open, and [`switch::UNKNOWN`] when the snapshot could
    /// take away strict access that nobody told this Hub of.
    async fn prepare(
        &self,
        change: Option<&Change>,
        operator: bool,
        planned: Option<Cluster>,
    ) -> Result<Option<Prepared>, JobError> {
        let mut numbered = self.record().await?.firewall;
        if numbered.ahead.is_some() {
            return Err(JobError::coded(
                REVISION_MISMATCH,
                "the Hub was restored from a backup and has yet to look at the revisions since",
            ));
        }
        let mut settled_by = None;
        if let Some(switch) = numbered.switch.take() {
            let report = self.ask().await?;
            self.settle_switch(&switch, &report).await?;
            crate::extensions::firewall_changed(self.node.to_owned());
            if self.records.is_some() {
                return Ok(None);
            }
            numbered = self.record().await?.firewall;
            settled_by = Some(report);
        }
        let mut rules = fdb::list(Some(self.node)).await.map_err(db_err)?;
        let first = numbered.wanted.is_none() || rules.iter().any(|rule| rule.held.is_none());
        // A conflict stands until an operator converges the node, whatever the node says later.
        if numbered.conflict && !operator && numbered.change.is_none() {
            return Ok(None);
        }
        let reported = self.applied();
        let known = self.state.node_states.known_roles(self.node);
        let can_be_strict = known.supports(FIREWALL_STRICT_CAPABILITY);
        if numbered.access == Access::Strict && !can_be_strict {
            return Err(switch::unrendered(self.node));
        }
        // Neither the records nor a report from before can tell that a node did not become strict, or legacy, since: a Hub
        // restored from a backup may agree with an old report in everything.
        let ask = can_be_strict
            || first
            || operator
            || numbered.change.is_some()
            || reported.is_none_or(|held| held.conflicts_with(numbered.wanted))
            || self
                .differs(&numbered, &rules, change, planned.clone())
                .await?;
        let report = match settled_by {
            Some(report) => Some(report),
            None if ask => Some(self.ask().await?),
            None => None,
        };
        if report.is_some() {
            // It may name a number that is not on record.
            numbered.highest = self.record().await?.firewall.highest;
        }
        let applied = report.as_ref().map_or(reported, |report| report.applied);
        // Without a revision the node's rules must be the ones on record: leaving out or adding one would change access.
        let contradicts = applied.is_none()
            && report.as_ref().is_some_and(|report| {
                contradicts(
                    report,
                    &rules,
                    numbered.change.as_ref().map(|saved| saved.rule),
                )
            });
        let conflict = numbered.conflict
            || contradicts
            || applied.is_some_and(|held| held.conflicts_with(numbered.wanted));
        // The node answered for the saved change too, also when that answer is a conflict.
        if let (Some(saved), Some(wanted), Some(report)) =
            (&numbered.change, numbered.wanted, &report)
        {
            let rule = rules.iter().find(|rule| rule.id == saved.rule);
            let ended = if took(saved, rule, wanted, report) {
                confirmed(saved, wanted, report)
            } else if conflict {
                Ended::Refused(conflict_code(self.node))
            } else {
                Ended::Refused(operations::interrupt::CODE.into())
            };
            self.settle(saved, &ended).await?;
        }
        let access = match &report {
            Some(report) if can_be_strict || report.access.is_some() => {
                self.adopt_access(&numbered, report).await
            }
            _ => Ok(None),
        };
        if conflict && !operator {
            tracing::warn!(
                node = self.node,
                "the node's firewall is ahead of this Hub's records"
            );
            fdb::set_conflict(self.node).await.map_err(db_err)?;
            return Ok(None);
        }
        if let Some(access) = access? {
            if self.records.is_some() {
                return Ok(None);
            }
            numbered.access = access;
        }
        if let Some(report) = report.filter(|_| first) {
            let holds: Vec<i64> = rules
                .iter()
                .filter(|rule| holds(&report, rule))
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
        let change = change.map(|change| Change {
            held: rules
                .iter()
                .any(|rule| rule.id == change.rule && rule.held == Some(true)),
            ..change.clone()
        });
        let change = change.as_ref();
        let (mut snapshot, recorded) = self.content(&rules, change, planned).await?;
        snapshot.revision = match numbered.wanted {
            Some(wanted) if !conflict && numbered.names(&snapshot) => wanted.revision,
            _ => next_revision(&numbered, applied),
        };
        let next = snapshot.applied();
        // An agent that begins to take the addresses is told apart from then on, also while there are none.
        let addresses = self.takes_addresses().then_some(&snapshot.peer_addresses);
        let exposures = snapshot.strict_digest();
        let sources = exposures.map(|_| wireguard_sources(&snapshot));
        if change.is_some()
            || numbered.stale
            || numbered.conflict
            || numbered.wanted != Some(next)
            || numbered.peer_addresses.as_ref() != addresses
            || numbered.exposures != exposures
            || numbered.recorded != Some(recorded)
            || numbered.sources != sources
        {
            let beside = fdb::Beside {
                peer_addresses: addresses,
                exposures,
                recorded: Some(recorded),
                sources,
            };
            if self.records.is_some() {
                // The node was asked meanwhile, and what changed since is not in these records.
                let numbering =
                    fdb::number_unless_changed(self.node, &numbered, next, beside, change);
                if !numbering.await.map_err(db_err)? {
                    return Ok(None);
                }
            } else {
                fdb::number(self.node, next, beside, change)
                    .await
                    .map_err(db_err)?;
            }
        }
        Ok(Some(Prepared {
            snapshot,
            held: applied,
        }))
    }

    /// Whether the node's agent is told the addresses its peers dial.
    fn takes_addresses(&self) -> bool {
        let known = self.state.node_states.known_roles(self.node);
        known.supports(FIREWALL_GRANTS_CAPABILITY)
    }

    async fn content(
        &self,
        rules: &[fdb::Rule],
        change: Option<&Change>,
        planned: Option<Cluster>,
    ) -> Result<(Snapshot, Recorded), JobError> {
        content(self.state, self.node, rules, change, planned, self.records).await
    }

    /// Whether the Hub wants other content than what it numbered last, so that it needs a new number.
    async fn differs(
        &self,
        numbered: &fdb::Numbered,
        rules: &[fdb::Rule],
        change: Option<&Change>,
        planned: Option<Cluster>,
    ) -> Result<bool, JobError> {
        let (content, _) = self.content(rules, change, planned).await?;
        Ok(!numbered.names(&content))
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
        let Some(prepared) = self.prepare(None, false, planned).await? else {
            return Ok(json!({"skipped": REVISION_CONFLICT}));
        };
        self.send_unless_held(prepared).await
    }

    async fn send_unless_held(&self, Prepared { snapshot, held }: Prepared) -> JobResult {
        if held == Some(snapshot.applied()) {
            return Ok(json!({"skipped": "firewall.unchanged"}));
        }
        let apply = Apply {
            snapshot,
            adds: None,
            switch: None,
        };
        self.send_alone(apply).await
    }

    /// Sends a snapshot that carries no rule change. A node that answers with a conflict is asked and marked at once.
    async fn send_alone(&self, apply: Apply) -> JobResult {
        let wanted = apply.snapshot.applied();
        let answer = match self.send(apply).await? {
            OrderReceiptOutcome::Receipt(receipt) => receipt.into_result(),
            OrderReceiptOutcome::FencedPreStart => Err(rpc::cancelled()),
        };
        if let Err(error) = &answer
            && matches!(
                error.code(),
                "firewall.revision_stale" | "firewall.revision_conflict"
            )
            && let Some(held) = self.ask().await?.applied
            && held.conflicts_with(Some(wanted))
        {
            fdb::set_conflict(self.node).await.map_err(db_err)?;
        }
        if answer.is_ok() {
            self.state.firewall_attempts.take(self.node, Some(wanted));
        }
        answer
    }

    /// Settles the saved `change` and wakes the job that waits for it.
    async fn settle(&self, change: &Change, ended: &Ended) -> Result<(), JobError> {
        fdb::settle(self.node, change, ended)
            .await
            .map_err(db_err)?;
        self.state.firewall_attempts.wake();
        Ok(())
    }

    /// Settles the change sent to a node whose agent takes no snapshots any more, from the rules that agent loaded.
    async fn give_up(&self) -> Result<(), JobError> {
        let record = self.record().await?;
        let fdb::Numbered {
            wanted: Some(wanted),
            change: Some(saved),
            ..
        } = &record.firewall
        else {
            return Ok(());
        };
        if takes(self.state, &record) {
            return Ok(());
        }
        let report = self.ask().await?;
        let rule = fdb::get(self.node, saved.rule).await.map_err(db_err)?;
        let ended = if took(saved, rule.as_ref(), *wanted, &report) {
            confirmed(saved, *wanted, &report)
        } else {
            Ended::Refused(
                super::rule_failure(unsupported(self.node))
                    .code()
                    .to_owned(),
            )
        };
        self.settle(saved, &ended).await
    }

    /// Records how a sent rule change ended. Anything but the node's own success is settled from what it says it applied.
    async fn conclude(
        &self,
        change: &Change,
        wanted: Applied,
        sent: Result<OrderReceiptOutcome, JobError>,
    ) -> Result<Answer, JobError> {
        let error = match sent {
            Ok(OrderReceiptOutcome::Receipt(receipt)) => match receipt.into_result() {
                Ok(answer) if answer["protected"] == true => {
                    self.settle(change, &Ended::Protected).await?;
                    self.take_back().await;
                    return Ok(Answer::Ended(Ended::Protected));
                }
                Ok(answer) => {
                    let ended = Ended::Applied(Outcome {
                        held: change.held,
                        table: answer["table"].as_str().unwrap_or_default().to_owned(),
                        rules: answer["rules"]
                            .as_u64()
                            .and_then(|rules| usize::try_from(rules).ok())
                            .unwrap_or_default(),
                        revision: wanted.revision,
                    });
                    self.state.firewall_attempts.take(self.node, Some(wanted));
                    self.settle(change, &ended).await?;
                    return Ok(Answer::Ended(ended));
                }
                Err(error) => error,
            },
            Ok(OrderReceiptOutcome::FencedPreStart) => rpc::cancelled(),
            Err(error) => error,
        };
        let error = super::rule_failure(error);
        let rule = fdb::get(self.node, change.rule).await.map_err(db_err)?;
        match self.ask().await {
            Ok(report) if took(change, rule.as_ref(), wanted, &report) => {
                let ended = confirmed(change, wanted, &report);
                self.settle(change, &ended).await?;
                Ok(Answer::Ended(ended))
            }
            // Someone else numbered this node's firewall. Taking the change back would send this Hub's older records over
            // it, so nothing follows until an operator converges the node.
            Ok(report)
                if report
                    .applied
                    .is_some_and(|held| held.conflicts_with(Some(wanted))) =>
            {
                let error = super::rule_failure(conflict(self.node));
                fdb::set_conflict(self.node).await.map_err(db_err)?;
                self.settle(change, &Ended::Refused(error.code().to_owned()))
                    .await?;
                Ok(Answer::Refused(error))
            }
            Ok(_) => {
                self.settle(change, &Ended::Refused(error.code().to_owned()))
                    .await?;
                self.take_back().await;
                Ok(Answer::Refused(error))
            }
            // The change stays saved, and its rule as it is: the node's next report settles both.
            Err(unread) => {
                tracing::warn!(node = self.node, error = %unread, "a firewall change waits for the node's report");
                Ok(Answer::Unknown(error))
            }
        }
    }

    /// Numbers and sends the snapshot without a change the node refused. Its higher revision also keeps an order of the
    /// change that is still under way from being applied late.
    async fn take_back(&self) {
        let sent = async {
            // The agent can have been switched to one without snapshots since the change was sent.
            if takes(self.state, &self.record().await?) {
                self.deliver(None).await?;
            }
            Ok::<_, JobError>(())
        };
        if let Err(error) = sent.await {
            tracing::warn!(node = self.node, code = error.code(), %error, "the node keeps its former firewall revision until it returns or converges");
        }
    }

    async fn catch_up(&self) -> Result<(), JobError> {
        if db::node_removal::claimed(self.node).await.map_err(db_err)? {
            return Ok(());
        }
        let attempts = &self.state.firewall_attempts;
        let Some(Prepared { snapshot, held }) = self.prepare(None, false, None).await? else {
            let numbered = self.record().await?.firewall.wanted;
            attempts.mark(self.state, self.node, numbered.map_or(0, |w| w.revision));
            return Ok(());
        };
        if held == Some(snapshot.applied()) {
            attempts.mark(self.state, self.node, snapshot.revision);
            return Ok(());
        }
        if attempts.made(self.state, self.node, snapshot.revision) {
            return Ok(());
        }
        let apply = Apply {
            snapshot,
            adds: None,
            switch: None,
        };
        self.send_alone(apply).await.map(drop)
    }
}

/// Whether the node took `change`, which the snapshot `wanted` carried, as its `report` tells: by the snapshot it names, or
/// by the rules it holds when it names none.
fn took(change: &Change, rule: Option<&fdb::Rule>, wanted: Applied, report: &Report) -> bool {
    match report.applied {
        Some(applied) => applied == wanted,
        None => rule.is_some_and(|rule| holds(report, rule)) != change.removes,
    }
}

fn holds(report: &Report, rule: &fdb::Rule) -> bool {
    wire(rule).is_ok_and(|rule| report.rules.contains(&rule))
}

/// Whether the node holds a rule this Hub has no record of, or not exactly the recorded ones it acknowledged. The rule of an
/// `open` change, and rules recorded before snapshots, are what the node's report is still to settle.
fn contradicts(report: &Report, rules: &[fdb::Rule], open: Option<i64>) -> bool {
    let unknown = report
        .rules
        .iter()
        .any(|held| !rules.iter().any(|rule| wire(rule).as_ref() == Ok(held)));
    unknown
        || rules
            .iter()
            .filter(|rule| Some(rule.id) != open)
            .any(|rule| rule.held.is_some_and(|held| held != holds(report, rule)))
}

/// The outcome of `change` on a node that took it with the snapshot `wanted`.
fn confirmed(change: &Change, wanted: Applied, report: &Report) -> Ended {
    Ended::Applied(Outcome {
        held: change.held,
        table: report.table.clone(),
        rules: report.rules.len(),
        revision: wanted.revision,
    })
}

/// The code of a rule change a conflict refuses.
fn conflict_code(node: &str) -> String {
    super::rule_failure(conflict(node)).code().to_owned()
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

/// What the agent of a node takes in a snapshot beside what every one does.
#[derive(Debug, Clone, Copy)]
struct Kind {
    /// It can render strict access.
    strict: bool,
    /// It keeps grants.
    grants: bool,
}

/// The rules that the last acknowledged snapshot held, with `change` carried out.
fn held_rules(rules: &[fdb::Rule], change: Option<&Change>) -> Result<Vec<FirewallRule>, JobError> {
    let held = rules.iter().filter(|rule| match change {
        Some(change) if change.rule == rule.id => !change.removes,
        _ => rule.held == Some(true),
    });
    held.map(wire).collect()
}

/// What the Hub decides about `node`, not numbered yet: its [`held_rules`] with `change` carried out, and what the records
/// give it ([`build`]), with `planned` in place of that Cluster's record. `read` is what a caller read already. Beside it, what
/// the records alone give.
async fn content(
    state: &AppState,
    node: &str,
    rules: &[fdb::Rule],
    change: Option<&Change>,
    planned: Option<Cluster>,
    read: Option<&Records>,
) -> Result<(Snapshot, Recorded), JobError> {
    let rules = held_rules(rules, change)?;
    let ports = state.firewall_ports.transport();
    let known = state.node_states.known_roles(node);
    let kind = Kind {
        strict: known.supports(FIREWALL_STRICT_CAPABILITY),
        grants: known.supports(FIREWALL_GRANTS_CAPABILITY),
    };
    if let Some(read) = read {
        return Ok(build(node, rules, ports, &read.fleet, Some(read), kind));
    }
    // The table of an agent that renders no strict access waits for none of the records that give it.
    if kind.strict {
        let records = Records::load(state, planned).await?;
        return Ok(build(
            node,
            rules,
            ports,
            &records.fleet,
            Some(&records),
            kind,
        ));
    }
    let fleet = Fleet::load(planned).await.map_err(db_err)?;
    Ok(build(node, rules, ports, &fleet, None, kind))
}

/// The snapshot of `node` with these `rules`: the transport ports and its Cluster LAN peers. An agent that can render strict
/// access is told which access the node has, its LAN address, and the source sets and exposures that a legacy node ignores. One
/// that keeps grants is told the addresses its peers dial. Any other agent refuses a member it does not know. Beside it, what
/// the records alone give, without the paths that Operations hold.
fn build(
    node: &str,
    rules: Vec<FirewallRule>,
    ports: TransportPorts,
    fleet: &Fleet,
    records: Option<&Records>,
    kind: Kind,
) -> (Snapshot, Recorded) {
    let listen_port = match &fleet.vpn {
        Some(settings) => settings.listen_port,
        None => ports
            .wireguard
            .map_or(super::DEFAULT_WIREGUARD_PORT, NonZeroU16::get),
    };
    // The others no longer admit a node that is leaving; its own firewall stays as it is until it is gone.
    let mut nodes = fleet.nodes.clone();
    nodes.retain(|n| n.name == node || !fleet.removing.contains(&n.name));
    let cluster_lan = cluster_lan_allows(&nodes, &fleet.clusters, &fleet.departing, listen_port)
        .remove(node)
        .unwrap_or_default();
    // An agent from before the message bus refuses a snapshot that names its port, or, switched back to with a stored one,
    // forgets it and reports another digest for the same revision. The port is fixed, so the `bus` node knows it anyway.
    let ports = TransportPorts { bus: None, ..ports };
    let mut snapshot = Snapshot::new(0, rules, ports, cluster_lan);
    let mut recorded = Recorded {
        common: snapshot.digest(),
        strict: None,
    };
    if let Some(records) = records.filter(|_| kind.strict)
        && let Some(record) = records.node(node)
    {
        fill(&mut snapshot, record, &records.derive_recorded(record));
        recorded.strict = snapshot.strict_digest();
        fill(&mut snapshot, record, &records.derive(record));
    }
    if kind.grants {
        snapshot.peer_addresses = crate::bulk::peer_addresses(node, &nodes, &fleet.clusters);
    }
    (snapshot, recorded)
}

/// The addresses that `snapshot` admits on WireGuard. Those of its other sets are LAN addresses.
fn wireguard_sources(snapshot: &Snapshot) -> BTreeSet<IpAddr> {
    let exposures = snapshot.exposures.iter();
    let sets = exposures.filter_map(|exposure| match &exposure.source {
        Source::Set(name) if exposure.zone == Zone::Wireguard => Some(name.as_str()),
        _ => None,
    });
    sets.chain([ADMIN_SET])
        .filter_map(|name| snapshot.source_sets.get(name))
        .flatten()
        .copied()
        .collect()
}

/// Fills in what only a strict node uses: its access, its LAN address, and what the Hub `derived` for it.
fn fill(snapshot: &mut Snapshot, node: &db::Node, derived: &Derived) {
    snapshot.access = Some(node.firewall.access);
    snapshot.lan_address = node.lan_ip.as_deref().and_then(crate::lan::private_host);
    snapshot.source_sets = derived.source_sets();
    snapshot.exposures = derived.exposures();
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
