//! Switches one node between legacy and strict access.
//!
//! - Whoever asks for a switch gets a queued Operation ([`start`]), or hears at once why the node cannot be switched ([`ready`]). Its job
//!   waits for its turn and looks again, because both can have changed by then.
//! - The row of a node has the access that the node confirmed. What somebody asks for instead is a [`Switch`]: it is saved with
//!   its number in the transaction that starts its Operation ([`begin`]), and the row changes only once the node says that it
//!   confirmed it.
//! - The order goes out once. Whatever becomes of its answer, or of this Hub, the switch is settled from a `firewall.list` that
//!   the node answers afterwards ([`standing`]). It counts only when the node was at rest, and only what it says about this very
//!   order and snapshot.
//! - A report that leaves something out or contradicts itself settles nothing. The switch stays open, and no other snapshot goes
//!   to the node meanwhile ([`UNSETTLED`]). The next report is another try. When the Operation was cancelled meanwhile, a new
//!   switch can take the place of the open one ([`gives_way`]). Both happen in one write, or the open one stays as it is. When the
//!   node holds the open one's snapshot, that write records it too, so a switch always begins from what the row has.
//! - An order that never began changed nothing: the Hub did not send it, the node refused it before it did anything, or its
//!   journal fenced it ([`fence`]).
//! - A switch that was taken back keeps its number, and nobody confirms its snapshot any more.
//! - A retirement of `ufw` ([`retire`]) is such a switch too: of who decides on the node, not of its access. It has the same number,
//!   the same one order and the same place on the row, and a rule of its own for what ends it.
//! - One to strict access is announced before it waits for its turn ([`crate::locks::paths`]). From then until it is settled no
//!   Operation starts to use a path to the node ([`resolved`]), and its snapshot has the paths of those that did before.

use std::borrow::Cow;

use orbit_proto::firewall::PolicyMode;
use orbit_proto::firewall::switch::{Failure, NOT_STARTED, Phase, Progress};
use orbit_proto::rpc::{CancelOrder, CancelOrderReply};
use orbit_proto::{ActionResult, FIREWALL_ACCESS_CAPABILITY};

use super::*;
use crate::converge::{Wanted, firewall_drift, snapshot_drift};
use crate::db::firewall::{Given, Switch, Switched};
use crate::db::websockets::{UnresolvedListener, unresolved_listeners};
use crate::db::{Operation, Status};
use crate::node_id::NodeId;
use crate::operations::{interrupt, kinds};

pub mod retire;

/// The node has yet to say what became of a switch, so nothing else is sent to it.
pub const UNSETTLED: &str = "firewall.switch_unsettled";
/// The node's agent does not say which access it confirmed, so it cannot be switched.
pub const UNSUPPORTED: &str = "firewall.access_unsupported";
/// `ufw` decides on this node, so strict access would have no effect.
pub const UFW_ACTIVE: &str = "firewall.ufw_active";
/// The node's rules are not all as an operator asked for them.
pub const RULES_UNFINISHED: &str = "firewall.rules_unfinished";
/// Nobody can tell which websocket listener an Instance uses, and it can be one of this node.
pub const LISTENER_UNRESOLVED: &str = "firewall.listener_unresolved";
/// The node did not say whether its table is the confirmed one.
const TABLE_UNKNOWN: &str = "firewall.table_unknown";
/// The node's table is not the confirmed one.
const TABLE_DRIFTED: &str = "firewall.table_drifted";
/// The node could not have a changed table confirmed, or has yet to.
const UNCONFIRMED: &str = "firewall.unconfirmed";
/// The node is not connected.
const OFFLINE: &str = "node.offline";
/// Another firewall Operation of the node is open.
const TARGET_BUSY: &str = "operation.target_busy";
/// Nothing tells which access the node confirmed.
pub const UNKNOWN: &str = "firewall.access_unknown";
/// Another change of the node's firewall runs.
const BUSY: &str = "firewall.busy";

/// Where an open switch is, by a report that the node answered after its order went out.
#[derive(Debug, PartialEq, Eq)]
enum Standing {
    /// The node confirmed it.
    Confirmed,
    /// The node has what it had before, for this reason.
    Reverted(Failure),
    /// Nobody can tell yet, for this reason. With `unheard` the node knows nothing of the order, and has what it had before.
    Open {
        why: Cow<'static, str>,
        unheard: bool,
    },
}

/// Reads `report` for `switch`. It ends one only when the node says so of this very order and snapshot, nothing in the report
/// speaks against it, and the node holds what fits: which snapshot it holds alone proves nothing. An agent that `tells` its
/// access also keeps what became of the order.
fn standing(switch: &Switch, report: &Report, tells: bool) -> Standing {
    if switch.retires.is_some() {
        return retire::standing(switch, report);
    }
    let open = |why: &'static str| Standing::Open {
        why: why.into(),
        unheard: false,
    };
    if !report.is_stable() {
        return open("another change of its firewall is under way");
    }
    let holds = |applied, access| report.applied == Some(applied) && report.access == Some(access);
    let Some(told) = about(switch, report) else {
        // An order that never went out can have changed nothing. An agent that says nothing of its access is known by the number,
        // which this Hub gave out for the former one.
        let is_former = holds(switch.former, switch.former_access)
            || !tells && report.applied == Some(switch.former);
        if switch.sent || !is_former {
            return Standing::Open {
                why: "it says nothing about the order".into(),
                unheard: switch.sent && is_former,
            };
        }
        return Standing::Reverted(never_ran(switch));
    };
    if told.candidate != switch.candidate.applied || told.access != switch.access {
        return open("it names another snapshot for the order");
    }
    match (told.phase, &told.failure) {
        (Phase::Confirmed, None) if holds(switch.candidate.applied, switch.access) => {
            Standing::Confirmed
        }
        (Phase::Reverted, Some(failure)) if holds(switch.former, switch.former_access) => {
            Standing::Reverted(failure.clone())
        }
        (Phase::Confirmed, Some(_)) => open("it says that it kept the switch, and why it did not"),
        (Phase::Reverted, None) => open("it does not say why it went back"),
        (Phase::Confirmed | Phase::Reverted, _) => {
            open("what it holds contradicts how it says the switch ended")
        }
        (Phase::Pending | Phase::Unknown, _) => open("it has yet to end the switch"),
    }
}

/// Why the order of `switch` never ran, once nothing says that it did.
fn never_ran(switch: &Switch) -> Failure {
    let refused = switch.refused.clone();
    refused.unwrap_or_else(|| Failure {
        code: interrupt::CODE.into(),
        reason: format!(
            "{}: the switch ended before its order went out",
            interrupt::CODE
        ),
    })
}

/// What `report` says of the order of `switch`.
fn about<'a>(switch: &Switch, report: &'a Report) -> Option<&'a Progress> {
    let told = report.switch.as_ref();
    told.filter(|told| told.order == switch.order)
}

/// Whether another switch can take the place of the `open` one, whose Operation is over: the node is at rest, says which access it
/// has, holds one of the two snapshots, and knows nothing of the order. The next number then comes after both of them, and what the
/// node holds is what the other one begins from ([`fdb::reserve_switch`]). What it does know of the order is still to settle that
/// one.
///
/// A retirement never gives way: it decides whether `ufw` protects the node.
fn gives_way(open: &Switch, report: &Report) -> bool {
    if open.retires.is_some() {
        return false;
    }
    let holds = [
        (open.former, open.former_access),
        (open.candidate.applied, open.access),
    ];
    report.is_stable()
        && about(open, report).is_none()
        && report
            .applied
            .zip(report.access)
            .is_some_and(|held| holds.contains(&held))
}

/// `failure` for the records: another build of the agent may have left something in it.
fn redacted(failure: Failure) -> Failure {
    Failure {
        reason: orbit_redact::redact_credentials(&failure.reason),
        ..failure
    }
}

fn failure(error: &JobError) -> Failure {
    Failure {
        code: error.code().to_owned(),
        reason: error.message().to_owned(),
    }
}

/// Why the node refused the order of `receipt` before it began; none when it did.
fn never_began(receipt: &ActionResult) -> Option<Failure> {
    (!receipt.ok && receipt.output[NOT_STARTED] == true).then(|| {
        let error = receipt.clone().into_result().expect_err("a failed receipt");
        failure(&error)
    })
}

fn unsettled(node: &str, why: &str) -> JobError {
    JobError::coded(
        UNSETTLED,
        format_args!("node {node} has yet to say what became of the switch of its firewall: {why}"),
    )
}

/// Whether a switch of `node` to strict access is on record that the node has yet to settle, whatever became of its Operation.
pub(in crate::firewall) fn is_open_to_strict(node: &db::Node) -> bool {
    let open = node.firewall.switch.as_ref();
    open.is_some_and(|open| open.access == Access::Strict)
}

/// Waits until no switch to strict access of any of `nodes` that comes before `operation` is announced or open, however long a node is
/// away. Whoever waits must hold nothing that such a switch waits for in turn ([`crate::locks::Locks::obstructs`]).
///
/// # Errors
///
/// A cancel while it waits, or when the records do not read.
pub(in crate::firewall) async fn resolved(
    state: &AppState,
    operation: Option<Uuid>,
    nodes: &BTreeSet<NodeId>,
) -> Result<(), JobError> {
    if let Some(operation) = operation.filter(|id| state.locks.obstructs(*id)) {
        tracing::error!(%operation, "an Operation waits for a switch to strict access and holds what that can wait for");
        debug_assert!(false, "a wait for a switch that can wait for the waiter");
    }
    let mut settled = state.firewall_attempts.settled.subscribe();
    cancel::wait(async {
        let mut releases = state.locks.releases(None);
        loop {
            settled.borrow_and_update();
            // It is on record before it stops being announced, so in this order none is missed.
            let announced = nodes
                .iter()
                .any(|node| state.locks.is_behind_switch(operation, *node));
            let is_open = |node: &db::Node| nodes.contains(&node.id) && is_open_to_strict(node);
            let known = db::list_nodes(None, usize::MAX >> 1).await;
            if !announced && !known.map_err(db_err)?.iter().any(is_open) {
                return Ok(());
            }
            tokio::select! {
                _ = settled.changed() => {}
                _ = releases.next() => {}
            }
        }
    })
    .await
}

/// Whether the agent of `node` says which access it confirmed and what became of a switch.
pub(super) fn tells(state: &AppState, node: &str) -> bool {
    let known = state.node_states.known_roles(node);
    known.supports(FIREWALL_ACCESS_CAPABILITY)
}

/// Why a node cannot be switched. Nothing was changed.
#[derive(Debug)]
pub struct Refusal {
    pub code: &'static str,
    pub why: String,
    /// What the reason names, for a client.
    pub details: Option<serde_json::Value>,
}

impl Refusal {
    fn new(code: &'static str, why: impl std::fmt::Display) -> Self {
        Self {
            code,
            why: why.to_string(),
            details: None,
        }
    }
}

/// Why a switch did not begin.
#[derive(Debug)]
pub enum NotReady {
    Refused(Refusal),
    /// The records do not read.
    Failed(JobError),
}

impl From<Refusal> for NotReady {
    fn from(refusal: Refusal) -> Self {
        Self::Refused(refusal)
    }
}

impl From<JobError> for NotReady {
    fn from(error: JobError) -> Self {
        Self::Failed(error)
    }
}

impl From<NotReady> for JobError {
    fn from(why: NotReady) -> Self {
        match why {
            NotReady::Failed(error) => error,
            NotReady::Refused(Refusal { code, why, details }) => {
                let error = Self::coded(code, why);
                match details {
                    Some(details) => error.with_details(details),
                    None => error,
                }
            }
        }
    }
}

/// When [`ready`] looks at a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum When {
    /// Somebody asks for the switch.
    Asked,
    /// The switch has its turn. What the node holds is asked of itself then, so its last report does not count for that.
    Begins,
}

/// Judges whether `node` can get `access`, by the records and what it reported last. It changes nothing.
///
/// Strict access closes what nothing declares. So it needs a node whose whole firewall is known and settled, which has that table at the
/// next boot too, and a Hub that knows everybody who uses the node. Legacy access is the way back when one of these is wrong, so it needs
/// only an agent that can switch.
///
/// # Errors
///
/// [`NotReady::Refused`] with why not.
async fn ready(
    state: &AppState,
    node: &db::Node,
    access: Access,
    when: When,
) -> Result<(), NotReady> {
    let name = &node.name;
    is_online(state, name).await?;
    let known = state.node_states.known_roles(name);
    let mut needs = vec![FIREWALL_STRICT_CAPABILITY, FIREWALL_ACCESS_CAPABILITY];
    if access == Access::Strict {
        needs.push(FIREWALL_GRANTS_CAPABILITY);
    }
    if !takes(state, node) || !needs.iter().all(|need| known.supports(need)) {
        let why =
            format_args!("the agent of node {name} cannot switch its access; update it first");
        return Err(Refusal::new(UNSUPPORTED, why).into());
    }
    if access == Access::Legacy {
        return Ok(());
    }
    settled_firewall(state, node, when, PolicyMode::Enforce)?;
    finished_rules(name, |_| false).await?;
    let records = Records::load(state, None).await?;
    let derived = records.derive_strict(name).unwrap_or_default();
    match unresolved(name, &derived.unresolved) {
        Some(refusal) => Err(refusal.into()),
        None => Ok(()),
    }
}

async fn is_online(state: &AppState, node: &str) -> Result<(), NotReady> {
    if operations::online(state, node).await? == Some(true) {
        return Ok(());
    }
    Err(Refusal::new(OFFLINE, format_args!("node {node} is offline")).into())
}

/// Refuses while a rule of the node `name` is not active and on it, unless it is `spared`.
async fn finished_rules(name: &str, spared: impl Fn(&fdb::Rule) -> bool) -> Result<(), NotReady> {
    let rules = fdb::list(Some(name))
        .await
        .map_err(db_err)
        .map_err(JobError::from)?;
    let is_unfinished = |rule: &&fdb::Rule| {
        (rule.status != fdb::status::ACTIVE || rule.held != Some(true)) && !spared(rule)
    };
    let unfinished: Vec<i64> = rules.iter().filter(is_unfinished).map(|r| r.id).collect();
    if !unfinished.is_empty() {
        let ids: Vec<String> = unfinished.iter().map(i64::to_string).collect();
        let why = format_args!(
            "rules of node {name} failed or are not finished: {}; create each again or delete it",
            ids.join(", ")
        );
        return Err(Refusal {
            details: Some(json!({"firewall_rules": unfinished})),
            ..Refusal::new(RULES_UNFINISHED, why)
        }
        .into());
    }
    Ok(())
}

/// Refuses a node whose firewall is not known, or not settled, or in another than this `mode`, by its last report.
fn settled_firewall(
    state: &AppState,
    node: &db::Node,
    when: When,
    mode: PolicyMode,
) -> Result<(), Refusal> {
    let name = &node.name;
    let reported = state.node_states.latest(name);
    let Some(firewall) = reported.and_then(|report| report.firewall) else {
        let why = format_args!("node {name} has yet to report its firewall");
        return Err(Refusal::new(UNKNOWN, why));
    };
    if firewall.mode != mode {
        return Err(match mode {
            PolicyMode::Coexist => retire::not_shared(name),
            _ => {
                let why = format_args!(
                    "ufw is active on node {name} and decides there, so strict access would have no effect"
                );
                Refusal::new(UFW_ACTIVE, why)
            }
        });
    }
    if firewall.access.is_none() {
        let why = format_args!("node {name} does not say which access it confirmed");
        return Err(Refusal::new(UNKNOWN, why));
    }
    let numbered = &node.firewall;
    // An open switch says itself what the node may hold. Whether another one can take its place is judged at its turn.
    let judged = when == When::Asked && numbered.switch.is_none();
    let snapshot = if judged {
        let wanted = Wanted {
            applied: numbered.wanted,
            stale: numbered.stale || numbered.change.is_some(),
            conflict: numbered.conflict,
        };
        // It can have answered that it applied what the Hub wants, and not reported since.
        let took = state.firewall_attempts.took(name);
        let took = took.filter(|took| Some(*took) == numbered.wanted);
        snapshot_drift(took.or(firewall.applied), &wanted, true)
    } else {
        None
    };
    let ports = judged.then(|| state.firewall_ports.transport());
    let drift = firewall_drift(&firewall, ports, snapshot);
    let mut codes = drift.codes;
    // The node answers itself whether it holds its confirmed table now. A change that it put back stays until somebody settles that.
    codes.retain(|code| judged || *code != TABLE_DRIFTED);
    if judged && drift.unverifiable && codes.is_empty() {
        codes.push(TABLE_UNKNOWN);
    }
    let Some(code) = codes.first().copied() else {
        return Ok(());
    };
    let why = format_args!(
        "the firewall of node {name} is not settled: {}; node:show and the node's agent say more",
        codes.join(", ")
    );
    Err(Refusal {
        details: Some(json!({"drift": codes})),
        ..Refusal::new(code, why)
    })
}

/// Why `node` cannot get strict access while the listener of any of these `sides` is unresolved.
fn unresolved(node: &str, sides: &[UnresolvedListener]) -> Option<Refusal> {
    if sides.is_empty() {
        return None;
    }
    let named: Vec<String> = sides
        .iter()
        .map(|side| {
            format!(
                "Instance {} ({} side on {})",
                side.instance_id, side.side, side.consumer
            )
        })
        .collect();
    let details: Vec<_> = sides
        .iter()
        .map(|side| {
            json!({
                "instance_id": side.instance_id, "side": side.side, "node": side.consumer,
            })
        })
        .collect();
    let why = format_args!(
        "nobody can tell which websocket listener these use, and it can be one of node {node}: {}; deploy each Instance or change its attachments first",
        named.join(", ")
    );
    Some(Refusal {
        details: Some(json!({"unresolved_listeners": details})),
        ..Refusal::new(LISTENER_UNRESOLVED, why)
    })
}

/// Records the Operation that is to give `node` the `access`, and starts to wait for its turn.
///
/// # Errors
///
/// [`NotReady::Refused`] when the node cannot be switched ([`ready`]), or another firewall Operation of it is open. Nothing is on record
/// then.
pub async fn start(
    state: &AppState,
    node: &db::Node,
    access: Access,
) -> Result<Operation, NotReady> {
    let is_busy = || NotReady::from(Refusal::new(TARGET_BUSY, busy_text(&node.name)));
    // The change that runs explains what else is not settled.
    let runs = fdb::change_running(&node.name).await.map_err(db_err);
    if runs.map_err(JobError::from)? {
        return Err(is_busy());
    }
    ready(state, node, access, When::Asked).await?;
    let recorded = db::transaction(async |_| {
        if fdb::change_running(&node.name).await? {
            return Ok(None);
        }
        let input = json!({"access": access});
        let queued = operations::record_waiting(&node.name, kinds::firewall::ACCESS, input);
        queued.await.map(Some)
    });
    let Some(operation) = recorded.await.map_err(db_err).map_err(JobError::from)? else {
        return Err(is_busy());
    };
    let queued = operation.clone();
    operations::run_claiming(state, operation.clone(), move |state| run(state, queued));
    Ok(operation)
}

/// The job of a queued switch.
async fn run(state: AppState, operation: Operation) -> JobResult {
    let (node, access) = (operation.node.as_str(), asked(&operation)?);
    let begun = Box::pin(begin(&state, operation.id, node, access)).await?;
    let (queue, switch, snapshot) = match begun {
        Begun::Switch(queue, switch, snapshot) => (queue, *switch, *snapshot),
        Begun::HasIt(revision) => return Ok(result(access, revision, false)),
    };
    let ended = queue.carry_out(switch, snapshot).await;
    answer(node, access, ended).await
}

/// The access that `operation` is to give its node.
fn asked(operation: &Operation) -> Result<Access, JobError> {
    let access = Access::deserialize(&operation.input["access"]);
    Ok(access.map_err(|_| "the switch of the firewall's access names none")?)
}

fn result(access: Access, revision: u64, changed: bool) -> serde_json::Value {
    json!({"access": access, "revision": revision, "changed": changed})
}

/// What [`begin`] came to.
enum Begun<'a> {
    /// The switch is on record, and its order can go out in this turn.
    Switch(Queue<'a>, Box<Switch>, Box<Snapshot>),
    /// The node has the access already, with this revision.
    HasIt(u64),
}

/// Waits for the turn of the queued `operation`, and records that `node` is to have `access`.
///
/// Before that the node gets everything else the Hub wants, so the switch changes nothing but the access. The start of the Operation, the
/// switch and its number are one write.
///
/// A switch can still be open whose Operation is over, because somebody cancelled it. It is settled first when the node can say
/// what became of it. Otherwise this one takes its place in the same write, also when it asks for the access that the node has:
/// the node then confirms that one by a number of its own. Until that write the open one stays as it is.
///
/// A switch to strict access first waits for the orders that use a path to the node already. No other one goes out from then on until
/// the switch is settled.
///
/// # Errors
///
/// - What [`ready`] refuses, or `node.not_found`: the node cannot be switched any more.
/// - `operation.target_busy`: a rule change or another switch is open.
/// - [`REVISION_CONFLICT`]: the node holds something this Hub never sent it.
/// - [`UNSETTLED`], [`BUSY`]: another switch is open, and the node says too little for this one to take its place.
/// - Why the node did not take what the Hub wants already. The way back from strict access does without that.
/// - A cancel while it waits.
async fn begin<'a>(
    state: &'a AppState,
    operation: Uuid,
    node: &'a str,
    access: Access,
) -> Result<Begun<'a>, JobError> {
    // Until this returns: by then the switch is on record, or came to nothing.
    let _announced = match db::get_node(node).await.map_err(db_err)? {
        Some(record) if access == Access::Strict => {
            let switch = state.locks.begin_strict_switch(record.id);
            cancel::wait(async {
                switch.first().await;
                Ok(())
            })
            .await?;
            Some(switch)
        }
        _ => None,
    };
    let queue = Queue::enter(state, node).await?;
    let record = queue.record().await?;
    ready(state, &record, access, When::Begins).await?;
    if fdb::change_beside(node, Some(operation))
        .await
        .map_err(db_err)?
    {
        return Err(busy(node));
    }
    let leaves_strict = (record.firewall.access, access) == (Access::Strict, Access::Legacy);
    match queue.deliver(None).await {
        Ok(brought) if brought["skipped"] == REVISION_CONFLICT => return Err(conflict(node)),
        Ok(_) => {}
        // An open switch keeps everything else back. Whether this one can take its place is judged below.
        Err(error) if error.code() == UNSETTLED => {}
        // Legacy access is what helps a node that cannot take its strict table. What it does hold is judged below.
        Err(error) if leaves_strict && error.code() != rpc::CANCELLED => {
            tracing::warn!(%node, code = error.code(), %error, "the node goes back to legacy access without the last strict snapshot");
        }
        Err(error) => return Err(error),
    }
    let report = queue.ask().await?;
    let numbered = queue.record().await?.firewall;
    if !report.is_stable() {
        return Err(JobError::coded(
            BUSY,
            format_args!("another change of the firewall of node {node} is under way"),
        ));
    }
    let replaces = numbered.switch.as_deref();
    let (former, former_access) = match replaces {
        Some(open) if gives_way(open, &report) => (report.applied, report.access),
        Some(_) => {
            return Err(unsettled(
                node,
                "the open one has to end before another begins",
            ));
        }
        None => {
            let held = report.applied;
            // It got it since its last report.
            if held.is_some_and(|held| held.conflicts_with(numbered.wanted)) {
                fdb::set_conflict(node).await.map_err(db_err)?;
                return Err(conflict(node));
            }
            let is_earlier = match held {
                Some(held) if leaves_strict => fdb::issued(node, held).await.map_err(db_err)?,
                _ => false,
            };
            if held != numbered.wanted && !is_earlier {
                return Err(JobError::coded(
                    REVISION_MISMATCH,
                    format_args!("node {node} does not hold the firewall revision the Hub sent it"),
                ));
            }
            if let Some(held) = held
                && report.access == Some(numbered.access)
                && numbered.access == access
            {
                return Ok(Begun::HasIt(held.revision));
            }
            (held, report.access.filter(|held| *held == numbered.access))
        }
    };
    if access == Access::Strict {
        // Its last report can be from before the change that this switch waited for.
        if report.unconfirmed.is_some() {
            return Err(JobError::coded(
                UNCONFIRMED,
                format_args!(
                    "node {node} has a firewall change that the Hub did not confirm; converge the node"
                ),
            ));
        }
        if !report.in_sync {
            return Err(JobError::coded(
                TABLE_DRIFTED,
                format_args!(
                    "the table of node {node} is not the one it confirmed; converge the node"
                ),
            ));
        }
    }
    let (Some(former), Some(former_access)) = (former, former_access) else {
        return Err(unknown(node));
    };
    let Candidate {
        snapshot,
        recorded,
        listens,
    } = queue.candidate(&numbered, access, &BTreeSet::new()).await?;
    let reserved = db::transaction(async |_| {
        let now = db::get_node(node).await?;
        if now.is_none_or(|now| now.firewall != numbered)
            || fdb::change_beside(node, Some(operation)).await?
        {
            return Ok(Err(busy(node)));
        }
        // From this write on the node may close what nothing declares, so nobody may be in doubt by then.
        if access == Access::Strict
            && listens
            && let Some(refusal) = unresolved(node, &unresolved_listeners().await?)
        {
            return Ok(Err(NotReady::from(refusal).into()));
        }
        if !db::claim_operation_in_tx(operation).await? {
            return Ok(Err(rpc::cancelled()));
        }
        let switch = Switch {
            operation,
            order: format!("firewall-switch-{operation}"),
            access,
            candidate: queue.given(&snapshot, recorded),
            former,
            former_access,
            sent: false,
            refused: None,
            retires: None,
        };
        fdb::reserve_switch(node, &switch, replaces).await?;
        Ok(Ok(switch))
    });
    let switch = reserved.await.map_err(db_err)??;
    Ok(Begun::Switch(queue, Box::new(switch), Box::new(snapshot)))
}

/// The job of a switch that a restart of the Hub cut off. A queued one has done nothing yet, so it waits for its turn again. One that began
/// never sends its order again: what the node says became of it, now or with its next report, settles it.
///
/// # Errors
///
/// Why the node does not have the access that was asked for, or a cancel while this waits.
pub async fn resume(state: AppState, operation: Operation) -> JobResult {
    if operation.status == Status::Queued {
        known_again(&state, &operation.node).await?;
        return run(state, operation).await;
    }
    let (node, access) = (operation.node.as_str(), asked(&operation)?);
    if fdb::switched(operation.id).await.map_err(db_err)?.is_none()
        && let Err(error) = deliver(&state, node).await
    {
        tracing::warn!(%node, code = error.code(), %error, "could not settle an interrupted switch of the firewall's access yet");
    }
    let ended = settled(&state, node, operation.id).await;
    answer(node, access, ended).await
}

/// Waits until `node` reported since this Hub started. Before that nobody knows what its agent can do, which is no reason to end a switch that
/// was admitted. One that is away is [`ready`]'s to refuse.
async fn known_again(state: &AppState, node: &str) -> Result<(), JobError> {
    cancel::wait(async {
        while state.node_states.latest(node).is_none()
            && operations::online(state, node).await? == Some(true)
        {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        Ok(())
    })
    .await
}

/// Waits until a sender settled the switch of `operation` by what the node says, however long the node is away.
async fn settled(state: &AppState, node: &str, operation: Uuid) -> Result<Switched, JobError> {
    let ended = async move || {
        let switched = async || fdb::switched(operation).await.map_err(db_err);
        if let Some(ended) = switched().await? {
            return Ok(Some(ended));
        }
        let open = db::get_node(node).await.map_err(db_err)?;
        let Some(open) = open.map(|record| record.firewall.switch) else {
            // Whoever waits is told that the node is gone.
            return Ok(None);
        };
        if open.is_some_and(|open| open.operation == operation) {
            return Ok(None);
        }
        // It can have ended between the two reads.
        match switched().await? {
            Some(ended) => Ok(Some(ended)),
            None => Err(JobError::coded(
                interrupt::CODE,
                "nothing is on record of this switch of the firewall's access any more",
            )),
        }
    };
    until(state, node, || Box::pin(ended())).await
}

/// The result of an Operation whose switch to `access` ended so. A failed one says which access the node has.
async fn answer(node: &str, access: Access, ended: Result<Switched, JobError>) -> JobResult {
    // Also a switch that came to nothing can have recorded what the node kept of the one before it.
    crate::extensions::firewall_changed(node.to_owned());
    let error = match ended {
        Ok(Switched::Confirmed(revision)) => {
            return Ok(result(access, revision, true));
        }
        Ok(Switched::Reverted(Failure { code, reason })) => {
            JobError::from_parts(reason, Some(code), None)
        }
        Err(error) => error,
    };
    let confirmed = db::get_node(node).await.map_err(db_err)?;
    let confirmed = confirmed.map(|record| record.firewall.access);
    Err(error.with_details(json!({"access": confirmed, "requested": access})))
}

fn busy_text(node: &str) -> String {
    format!("another firewall Operation holds node {node}; retry after it ends")
}

fn busy(node: &str) -> JobError {
    JobError::coded(TARGET_BUSY, busy_text(node))
}

fn unknown(node: &str) -> JobError {
    JobError::coded(
        UNKNOWN,
        format_args!(
            "nothing tells which access node {node} confirmed, so it gets no firewall that could change it; update its agent"
        ),
    )
}

/// Why a strict node gets nothing from an agent that cannot render it: a legacy table would open the node.
pub(super) fn unrendered(node: &str) -> JobError {
    JobError::coded(
        UNKNOWN,
        format_args!(
            "node {node} has strict access and its agent cannot render it; the node keeps its firewall until its agent is updated"
        ),
    )
}

/// The snapshot of a switch that has yet to be recorded.
struct Candidate {
    snapshot: Snapshot,
    recorded: Recorded,
    /// Whether an Instance may use a websocket listener of the node.
    listens: bool,
}

impl Queue<'_> {
    /// The snapshot that differs from what the node holds in the access and in the `waiting` allows alone, with the next number that
    /// nobody ever got.
    async fn candidate(
        &self,
        numbered: &fdb::Numbered,
        access: Access,
        waiting: &BTreeSet<i64>,
    ) -> Result<Candidate, JobError> {
        let mut rules = fdb::list(Some(self.node)).await.map_err(db_err)?;
        for rule in rules.iter_mut().filter(|rule| waiting.contains(&rule.id)) {
            rule.held = Some(true);
        }
        let records = Records::load(self.state, None).await?;
        let records = records.with_access(self.node, access);
        let (mut snapshot, recorded) =
            content(self.state, self.node, &rules, None, None, Some(&records)).await?;
        snapshot.revision = next_revision(numbered, None);
        let record = records.node(self.node);
        Ok(Candidate {
            snapshot,
            recorded,
            listens: record.is_some_and(|node| records.may_listen(node)),
        })
    }

    /// What a [`Switch`] keeps of its `snapshot`.
    fn given(&self, snapshot: &Snapshot, recorded: Recorded) -> Given {
        let addresses = || snapshot.peer_addresses.clone();
        Given {
            applied: snapshot.applied(),
            exposures: snapshot.strict_digest(),
            peer_addresses: self.takes_addresses().then(addresses),
            sources: Some(wireguard_sources(snapshot)),
            recorded,
        }
    }

    /// Sends the order of `switch` and answers how the switch ended.
    async fn carry_out(self, switch: Switch, snapshot: Snapshot) -> Result<Switched, JobError> {
        let (state, node, operation) = (self.state, self.node, switch.operation);
        // Before the order: from here on nobody but the node can say that it never ran.
        let mut switch = fdb::mark_switch(node, switch, None).await.map_err(db_err)?;
        state.firewall_attempts.mark(state, node, snapshot.revision);
        let order = json!(Apply {
            snapshot,
            adds: None,
            switch: Some(switch.order.clone()),
        });
        let kind = action::FIREWALL_APPLY;
        let sent = Box::pin(operations::send_order_receipt_outcome(
            state,
            node,
            kind,
            order,
            switch.order.clone(),
        ));
        let sent = sent.await;
        // The node may have switched by now, so a cancel no longer keeps that from being recorded.
        cancel::settling(async {
            let refused = match &sent {
                Ok(OrderReceiptOutcome::Receipt(receipt)) => never_began(receipt),
                Ok(OrderReceiptOutcome::FencedPreStart) => Some(failure(&rpc::cancelled())),
                Err(_) => None,
            };
            if let Some(refused) = refused {
                switch = self.refuse(switch, refused).await?;
            }
            self.look(&switch).await
        })
        .await?;
        // Whoever has the turn next can settle it.
        drop(self);
        settled(state, node, operation).await
    }

    /// Asks the node what became of `switch`, whose order went out, and settles it when the node can tell. Otherwise its next report
    /// is another try.
    async fn look(&self, switch: &Switch) -> Result<(), JobError> {
        let node = self.node;
        match self.ask().await {
            Ok(report) => match self.settle_switch(switch, &report).await {
                Err(error) if error.code() != UNSETTLED => return Err(error),
                Err(error) => {
                    tracing::warn!(%node, %error, "a switch of the firewall waits for the node's report");
                }
                Ok(()) => {}
            },
            Err(error) => {
                tracing::warn!(%node, %error, "a switch of the firewall waits for the node's report");
            }
        }
        Ok(())
    }

    /// Records that the order of `switch` never began.
    async fn refuse(&self, switch: Switch, refused: Failure) -> Result<Switch, JobError> {
        let marked = fdb::mark_switch(self.node, switch, Some(redacted(refused)));
        Ok(marked.await.map_err(db_err)?)
    }

    /// Settles the open `switch` by a `report` the node just answered.
    ///
    /// # Errors
    ///
    /// [`UNSETTLED`] while it does not tell what became of it.
    pub(super) async fn settle_switch(
        &self,
        switch: &Switch,
        report: &Report,
    ) -> Result<(), JobError> {
        let tells = report.access.is_some() || tells(self.state, self.node);
        let mut switch = switch.clone();
        let mut standing = standing(&switch, report, tells);
        if matches!(standing, Standing::Open { unheard: true, .. }) {
            let kind = switch
                .retires
                .as_ref()
                .map_or(action::FIREWALL_APPLY, |_| action::FIREWALL_UFW_RETIRE);
            let reply = self.fence(&switch, kind).await;
            if reply == Some(CancelOrderReply::Fenced) {
                let refused = Failure {
                    code: interrupt::CODE.into(),
                    reason: format!(
                        "{}: the order of the switch never reached the node",
                        interrupt::CODE
                    ),
                };
                switch = self.refuse(switch, refused).await?;
                standing = self::standing(&switch, report, tells);
            } else if reply == Some(CancelOrderReply::Finished)
                && switch.retires.is_some()
                && let Some(refused) = self.refused_retirement(&switch).await
            {
                switch = self.refuse(switch, refused).await?;
                // The order can have ended after the node answered this report.
                standing = self::standing(&switch, &self.ask().await?, tells);
            }
        }
        match standing {
            Standing::Confirmed => {
                self.keep(&switch).await.map_err(db_err)?;
                let applied = Some(switch.candidate.applied);
                self.state.firewall_attempts.take(self.node, applied);
            }
            Standing::Reverted(failure) => {
                fdb::take_back_switch(self.node, &switch, redacted(failure))
                    .await
                    .map_err(db_err)?;
            }
            Standing::Open { why, .. } => return Err(unsettled(self.node, &why)),
        }
        self.state.firewall_attempts.wake();
        Ok(())
    }

    /// Records in one write that the node confirmed `switch`, and what the extensions keep for it with that.
    fn keep<'s>(&'s self, switch: &'s Switch) -> BoxFuture<'s, db::Result<()>> {
        Box::pin(db::transaction(async move |_| {
            let was_open = fdb::confirm_switch(self.node, switch).await?;
            if was_open && switch.retires.is_some() {
                crate::extensions::ufw_retired(self.node).await?;
            }
            Ok(())
        }))
    }

    /// Has the node promise that the order of `switch`, a `kind` of which it knows nothing, never runs. Answers what it said: one that
    /// began, or ended, is not promised.
    async fn fence(&self, switch: &Switch, kind: &str) -> Option<CancelOrderReply> {
        let order = CancelOrder {
            id: switch.order.clone(),
            kind: kind.to_owned(),
        };
        call(self.state, self.node, &order).await.ok()
    }

    /// Takes the access that the node just said it confirmed for its own, before anything is built for it: a Hub restored from
    /// a backup has a former one on record. Answers whether that changed.
    ///
    /// A node that says strict is strict. One that says legacy is believed only when what it holds is newer than anything on
    /// record: the snapshot it holds can also be one from before it became strict, and then it gets the current one again.
    ///
    /// # Errors
    ///
    /// - [`BUSY`]: the node is in the middle of a change.
    /// - [`UNKNOWN`]: it could be strict, and nothing says that it is not. A legacy snapshot could then take its access away.
    pub(super) async fn adopt_access(
        &self,
        numbered: &fdb::Numbered,
        report: &Report,
    ) -> Result<Option<Access>, JobError> {
        let Some(confirmed) = report.access else {
            // Without strict access on record it can only be legacy when this Hub gave out what it holds as that. An agent from
            // before this one that holds none has the table of its first start.
            let first = numbered.wanted.is_none() && report.applied.is_none();
            let is_legacy = !tells(self.state, self.node)
                && report.is_stable()
                && !numbered.conflict
                && match report.applied {
                    Some(applied) => fdb::issued_legacy(self.node, applied)
                        .await
                        .map_err(db_err)?,
                    None => first,
                };
            return if numbered.access == Access::Strict || is_legacy {
                Ok(None)
            } else {
                Err(unknown(self.node))
            };
        };
        if confirmed == numbered.access {
            return Ok(None);
        }
        if !report.is_stable() {
            return Err(JobError::coded(
                BUSY,
                format_args!(
                    "another change of the firewall of node {} is under way",
                    self.node
                ),
            ));
        }
        let is_newer = report
            .applied
            .is_some_and(|held| held.conflicts_with(numbered.wanted));
        if confirmed == Access::Legacy && !is_newer {
            return Ok(None);
        }
        tracing::warn!(node = self.node, access = ?confirmed, "the node confirmed another firewall access than this Hub has on record");
        fdb::confirm_access(self.node, confirmed)
            .await
            .map_err(db_err)?;
        Ok(Some(confirmed))
    }
}

#[cfg(test)]
#[path = "switch_tests.rs"]
mod tests;
